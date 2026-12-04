// seseragi
// cli.rs
//
// Created by Kimiharu Miyakoshi on 2026/12/04.
// Copyright © 2026 Chronosystem Co., Ltd.
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The binary's command line and startup errors.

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
