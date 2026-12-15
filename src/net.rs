/*
 * seseragi
 * net.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! A TCP listener with a cap on open connections and an idle timeout per connection, and the
//! HTTP/1.1 server loop over it.
//!
//! Tower layers see requests, not connections, so the cap lives here: `accept` waits for a free
//! slot (further clients wait in the kernel backlog). A connection that neither reads nor writes
//! for the idle timeout is closed. The idle timer restarts on every byte, so it cannot stop a
//! client that trickles a request header a byte at a time; [`serve`] adds an absolute deadline
//! for each request header (hyper's `header_read_timeout`, driven by a Tokio timer).

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};

pub struct LimitedListener {
    inner: TcpListener,
    slots: Arc<Semaphore>,
    idle: Duration,
}

impl LimitedListener {
    pub fn new(inner: TcpListener, max_connections: usize, idle: Duration) -> Self {
        Self {
            inner,
            slots: Arc::new(Semaphore::new(max_connections.max(1))),
            idle,
        }
    }
}

impl axum::serve::Listener for LimitedListener {
    type Io = LimitedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore is never closed");
        let (stream, addr) = axum::serve::Listener::accept(&mut self.inner).await;
        let _ = stream.set_nodelay(true);
        (
            LimitedStream {
                inner: stream,
                _permit: permit,
                idle: self.idle,
                deadline: Box::pin(tokio::time::sleep(self.idle)),
            },
            addr,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

pub struct LimitedStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
    idle: Duration,
    deadline: Pin<Box<Sleep>>,
}

impl LimitedStream {
    fn progressed(&mut self) {
        let next = Instant::now() + self.idle;
        self.deadline.as_mut().reset(next);
    }

    /// While the socket is not ready: has the idle time run out?
    fn timed_out(&mut self, cx: &mut Context<'_>) -> bool {
        self.deadline.as_mut().poll(cx).is_ready()
    }
}

fn idle_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "connection idle")
}

impl AsyncRead for LimitedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(r) => {
                self.progressed();
                Poll::Ready(r)
            }
            Poll::Pending if self.timed_out(cx) => Poll::Ready(Err(idle_error())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for LimitedStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(r) => {
                self.progressed();
                Poll::Ready(r)
            }
            Poll::Pending if self.timed_out(cx) => Poll::Ready(Err(idle_error())),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(r) => {
                self.progressed();
                Poll::Ready(r)
            }
            Poll::Pending if self.timed_out(cx) => Poll::Ready(Err(idle_error())),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Serves `app` over HTTP/1.1 on `listener` until `shutdown` completes, then lets open requests
/// finish for up to `shutdown_timeout` and drops the connections still open after it (the idle
/// timer restarts on every byte, so a slow reader could otherwise keep the process alive).
/// A request header not received in full within `header_timeout` of the server waiting for it
/// closes the connection; this also bounds how long an unused keep-alive connection stays.
pub async fn serve(
    mut listener: LimitedListener,
    app: axum::Router,
    header_timeout: Duration,
    shutdown_timeout: Duration,
    shutdown: impl std::future::Future<Output = ()>,
) {
    use axum::serve::Listener;
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .keep_alive(true);
    let mut conns = tokio::task::JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        let (io, _) = tokio::select! {
            accepted = listener.accept() => accepted,
            // Forget connections that have ended.
            Some(_) = conns.join_next() => continue,
            () = &mut shutdown => break,
        };
        let service = TowerToHyperService::new(app.clone());
        let conn = builder.serve_connection(TokioIo::new(io), service);
        let conn = graceful.watch(conn);
        conns.spawn(async move {
            if let Err(e) = conn.await {
                tracing::debug!("connection closed: {e}");
            }
        });
    }
    drop(listener);
    if tokio::time::timeout(shutdown_timeout, graceful.shutdown())
        .await
        .is_err()
    {
        while conns.try_join_next().is_some() {}
        tracing::warn!(
            connections = conns.len(),
            seconds = shutdown_timeout.as_secs_f64(),
            "shutdown timeout: dropping open connections"
        );
        conns.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::serve::Listener;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn caps_connections_and_closes_idle_ones() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let mut l = LimitedListener::new(tcp, 1, Duration::from_millis(200));

        let _c1 = TcpStream::connect(addr).await.unwrap();
        let (mut s1, _) = l.accept().await;
        let _c2 = TcpStream::connect(addr).await.unwrap();
        // The only slot is taken: the second accept waits.
        let second = tokio::time::timeout(Duration::from_millis(100), l.accept()).await;
        assert!(second.is_err());

        // Nothing arrives on the first connection: it times out and frees the slot.
        let mut buf = [0u8; 1];
        let e = s1.read(&mut buf).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        drop(s1);
        let (mut s2, _) = tokio::time::timeout(Duration::from_secs(2), l.accept())
            .await
            .unwrap();
        s2.write_all(b"x").await.unwrap();
    }

    async fn served(header: Duration, idle: Duration) -> SocketAddr {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let l = LimitedListener::new(tcp, 4, idle);
        tokio::spawn(serve(
            l,
            app,
            header,
            Duration::from_secs(30),
            std::future::pending(),
        ));
        addr
    }

    /// Reads until the server closes the connection; Err if it stays open past `limit`.
    async fn closed_within(c: &mut TcpStream, limit: Duration) -> Result<Vec<u8>, ()> {
        let mut got = Vec::new();
        tokio::time::timeout(limit, async {
            let mut buf = [0u8; 1024];
            loop {
                match c.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
            }
        })
        .await
        .map_err(|_| ())?;
        Ok(got)
    }

    #[tokio::test]
    async fn a_trickling_header_is_cut_off() {
        // The idle timeout alone (1 s) would never fire: a byte arrives every 100 ms.
        let addr = served(Duration::from_millis(400), Duration::from_secs(1)).await;
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        let started = Instant::now();
        let trickle = async {
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if c.write_all(b"X").await.is_err() {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), trickle).await.ok();
        let closed = closed_within(&mut c, Duration::from_millis(500)).await;
        assert!(closed.is_ok(), "still open after {:?}", started.elapsed());
        assert!(started.elapsed() < Duration::from_millis(2500));
    }

    #[tokio::test]
    async fn a_prompt_request_is_answered_and_kept_alive() {
        let addr = served(Duration::from_millis(300), Duration::from_secs(5)).await;
        let mut c = TcpStream::connect(addr).await.unwrap();
        for _ in 0..2 {
            c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
            let mut buf = [0u8; 256];
            let n = c.read(&mut buf).await.unwrap();
            assert!(
                buf[..n].starts_with(b"HTTP/1.1 200"),
                "{:?}",
                String::from_utf8_lossy(&buf[..n])
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // hyper starts the header clock when it waits for the next request, so a keep-alive
        // connection left unused for the header timeout is closed too.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(closed_within(&mut c, Duration::from_millis(500)).await.is_ok());
    }

    /// A client that keeps a connection busy (here: a header trickling in, within both timeouts)
    /// cannot hold up shutdown past the shutdown timeout.
    #[tokio::test]
    async fn shutdown_drops_connections_after_the_timeout() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let l = LimitedListener::new(tcp, 4, Duration::from_secs(30));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            l,
            app,
            Duration::from_secs(30),
            Duration::from_millis(300),
            async {
                let _ = stopped.await;
            },
        ));
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(()).unwrap();
        let started = Instant::now();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), server).await.is_ok(),
            "serve still running long after the shutdown timeout"
        );
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert!(closed_within(&mut c, Duration::from_millis(500)).await.is_ok());
    }

    /// Bodies being sent (and any other traffic) keep the idle timer from firing.
    #[tokio::test]
    async fn activity_keeps_a_connection_open() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let mut l = LimitedListener::new(tcp, 4, Duration::from_millis(300));
        let mut c = TcpStream::connect(addr).await.unwrap();
        let (mut s, _) = l.accept().await;
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            c.write_all(b"y").await.unwrap();
            let mut buf = [0u8; 1];
            s.read_exact(&mut buf).await.unwrap();
        }
    }
}
