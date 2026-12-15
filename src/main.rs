/*
 * seseragi
 * main.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use seseragi::config::{AdminListen, Config};
use seseragi::library::{self, Library, Residency};
use seseragi::net::LimitedListener;
use seseragi::server::{AppState, Limits, Options};
use seseragi::{memlimit, pressure, reload, rss};
use tokio::sync::Notify;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "jemalloc", not(feature = "mimalloc")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Open connections on the admin listener (health checks and scrapers).
const ADMIN_CONNECTIONS: usize = 16;

const USAGE: &str = "usage: seseragi [--check] [--memory-limit <size|auto|off>] <config.toml>

  --check                 load and validate every video, print a summary and exit
  --memory-limit <value>  e.g. 800M, 1.5GiB, auto, off; overrides SESERAGI_MEMORY_LIMIT and the config";

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,mp4_atom=error")),
        )
        .init();

    let mut check = false;
    let mut config = None;
    let mut memory_cli = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--check") => check = true,
            Some("--memory-limit") => match args.next().and_then(|v| v.into_string().ok()) {
                Some(v) => memory_cli = Some(v),
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            },
            Some(a) if a.starts_with("--memory-limit=") => {
                memory_cli = Some(a["--memory-limit=".len()..].to_string())
            }
            Some("-h" | "--help") => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            Some("-V" | "--version") => {
                println!("seseragi {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            // An unknown option is not a config path.
            Some(a) if a.starts_with('-') => {
                eprintln!("unknown option {a}\n{USAGE}");
                return ExitCode::from(2);
            }
            _ if config.is_none() => config = Some(PathBuf::from(arg)),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(config) = config else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };

    match run(&config, check, memory_cli) {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(path: &std::path::Path, check: bool, memory_cli: Option<String>) -> anyhow::Result<ExitCode> {
    let (config, plans) = Config::from_file(path)?;
    let memory_env = std::env::var(memlimit::ENV).ok();
    let (setting, layer) =
        memlimit::choose(config.memory_limit, memory_env.as_deref(), memory_cli.as_deref())
            .map_err(anyhow::Error::msg)?;
    let memory = memlimit::resolve(setting, layer, &memlimit::Probe::default());
    tracing::info!(
        mib = memory.bytes.map(|b| b as f64 / 1048576.0),
        source = memory.source,
        "memory limit"
    );
    let limit = memory.bytes;

    if check {
        // Segment bytes are only needed for their hashes here.
        let (library, report) = Library::load(&plans, Residency::Lazy);
        for plan in &plans {
            let Some(v) = library.videos.get(&plan.id) else {
                continue;
            };
            let sizes: Vec<(u32, u32)> = v
                .renditions
                .iter()
                .map(|r| (r.width.into(), r.height.into()))
                .collect();
            let t = seseragi::select::width_thresholds(&sizes);
            println!(
                "{}\tclient-hint width thresholds (device px): {}",
                v.id,
                if t.is_empty() {
                    "none (one width)".to_string()
                } else {
                    t.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")
                }
            );
            for r in &v.renditions {
                println!(
                    "{}/{}\t{}x{}\t{} fps\t{}\t{} segments\tavg {} kbit/s\tpeak {} kbit/s",
                    v.id,
                    r.name,
                    r.width,
                    r.height,
                    r.frame_rate,
                    r.codecs,
                    r.segments.len(),
                    r.average_bandwidth / 1000,
                    r.bandwidth / 1000
                );
            }
        }
        let total: usize = library.videos.values().map(|v| v.segment_bytes()).sum();
        let residency = library::residency_of(total as u64, limit);
        println!(
            "segments total {:.1} MiB: {}",
            total as f64 / 1048576.0,
            match residency {
                Residency::Prebuilt => "all prebuilt in memory",
                Residency::Lazy => "built on request, cached up to memory_limit",
            }
        );
        return Ok(if report.failed.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let started = std::time::Instant::now();
    let (library, _, residency) = Library::load_within(&plans, limit);
    let state = AppState::new(
        library,
        Options {
            client_hints: config.client_hints,
            metrics: config.metrics,
            memory,
            memory_env,
            memory_cli,
            keep_replaced: Duration::from_secs_f64(config.keep_replaced_seconds),
            startup: Some(config.restart_only()),
        },
    );
    state.metrics.library_built(started.elapsed());
    let limits = Limits {
        max_concurrent_requests: config.max_concurrent_requests,
        request_timeout: Duration::from_secs_f64(config.request_timeout_seconds),
    };
    let config_path = path.to_path_buf();

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async move {
        let tcp = tokio::net::TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("cannot listen on {} (listen)", config.listen))?;
        tracing::info!(
            addr = %tcp.local_addr()?,
            videos = state.library().videos.len(),
            ?residency,
            "listening"
        );
        tokio::spawn(monitor(state.clone()));
        let trigger = Arc::new(Notify::new());
        tokio::spawn(reload::run(state.clone(), config_path.clone(), trigger.clone()));
        #[cfg(unix)]
        tokio::spawn(reload::on_sighup(trigger.clone()));
        if config.watch {
            let every = Duration::from_secs_f64(config.watch_interval_seconds);
            tokio::spawn(reload::watch(config_path, every, trigger));
        }
        let idle = Duration::from_secs_f64(config.idle_timeout_seconds);
        let header_timeout = Duration::from_secs_f64(config.header_timeout_seconds);
        let shutdown_timeout = Duration::from_secs_f64(config.shutdown_timeout_seconds);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let until_stopped = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
            let _ = rx.wait_for(|s| *s).await;
        };
        let admin = match config.admin_listen {
            AdminListen::At(addr) => {
                let tcp = tokio::net::TcpListener::bind(addr)
                    .await
                    .with_context(|| format!("cannot listen on {addr} (admin_listen)"))?;
                tracing::info!(addr = %tcp.local_addr()?, metrics = config.metrics, "admin listening (/healthz, /metrics)");
                let listener = LimitedListener::new(tcp, ADMIN_CONNECTIONS, idle);
                let app = seseragi::server::admin_router(state.clone());
                Some(tokio::spawn(seseragi::net::serve(
                    listener,
                    app,
                    header_timeout,
                    shutdown_timeout,
                    until_stopped(stopped.clone()),
                )))
            }
            AdminListen::Off => None,
        };
        let listener = LimitedListener::new(tcp, config.max_connections, idle);
        let app = seseragi::server::router_with_limits(state, limits);
        tokio::spawn(async move {
            shutdown().await;
            let _ = stop.send(true);
        });
        seseragi::net::serve(
            listener,
            app,
            header_timeout,
            shutdown_timeout,
            until_stopped(stopped),
        )
        .await;
        if let Some(admin) = admin {
            let _ = admin.await;
        }
        Ok(ExitCode::SUCCESS)
    })
}

/// Every 5 s: RSS, memory pressure (Linux cgroup v2 only), expiry of replaced versions.
async fn monitor(state: Arc<AppState>) {
    let files = pressure::files(&memlimit::Probe::default());
    match &files {
        Some(f) => tracing::info!(
            psi = f.pressure.exists(),
            events = %f.events.display(),
            "watching memory pressure"
        ),
        None => tracing::debug!("no cgroup memory.pressure or memory.events: pressure handling off"),
    }
    let mut control = pressure::Controller::default();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tick.tick().await;
        let f = files.clone();
        let (reading, rss) =
            tokio::task::spawn_blocking(move || (f.as_ref().and_then(pressure::read), rss::current()))
                .await
                .unwrap_or((None, None));
        let factor = control.step(reading);
        state.check(rss, factor, control.under_pressure);
    }
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
    tracing::info!("shutting down");
}
