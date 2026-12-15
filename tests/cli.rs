/*
 * seseragi
 * cli.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/04.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! The binary's command line and startup errors.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Runs the binary and returns its output; it must exit by itself.
fn run(args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_seseragi"))
        .args(args)
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("seseragi {args:?} did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn config(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("seseragi-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("seseragi.toml");
    std::fs::write(&path, body).unwrap();
    path
}

#[test]
fn an_unknown_option_prints_usage() {
    for args in [&["--foo"][..], &["--check", "-x", "config.toml"]] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("unknown option") && err.contains("usage:"), "{err}");
        assert!(!text(&out).contains("cannot read"), "{}", text(&out));
    }
}

#[test]
fn a_bind_failure_names_the_address() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap();

    let path = config(
        "listen",
        &format!("listen = \"{addr}\"\nadmin_listen = \"off\"\n"),
    );
    let out = run(&[path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let log = text(&out);
    assert!(
        log.contains(&format!("cannot listen on {addr} (listen)")),
        "{log}"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());

    let path = config(
        "admin",
        &format!("listen = \"127.0.0.1:0\"\nadmin_listen = \"{addr}\"\n"),
    );
    let out = run(&[path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let log = text(&out);
    assert!(
        log.contains(&format!("cannot listen on {addr} (admin_listen)")),
        "{log}"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
