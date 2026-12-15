/*
 * seseragi
 * rss.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Resident set size of this process, without unsafe code: `/proc/self/status` on Linux,
//! `/bin/ps` elsewhere (macOS). `None` where neither works.

use std::time::Duration;

/// How often to sample RSS during a reload: reading `/proc` is cheap, starting `ps` is not.
pub const SAMPLE_INTERVAL: Duration = if cfg!(target_os = "linux") {
    Duration::from_millis(100)
} else {
    Duration::from_secs(1)
};

pub fn current() -> Option<u64> {
    if let Ok(text) = std::fs::read_to_string("/proc/self/status") {
        return status_kib(&text, "VmRSS:").map(|k| k * 1024);
    }
    // By absolute path: nothing is looked up in PATH.
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    let kib: u64 = String::from_utf8(out.stdout).ok()?.trim().parse().ok()?;
    Some(kib * 1024)
}

/// Peak RSS since start where the OS keeps it (Linux `VmHWM`).
pub fn peak() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    status_kib(&text, "VmHWM:").map(|k| k * 1024)
}

pub fn status_kib(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_rss() {
        assert_eq!(
            super::status_kib("Name: x\nVmRSS:\t  2048 kB\n", "VmRSS:"),
            Some(2048)
        );
        assert_eq!(super::status_kib("Name: x\n", "VmRSS:"), None);
        assert!(super::current().is_some_and(|b| b > 0));
    }
}
