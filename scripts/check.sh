#!/bin/sh
# seseragi
# check.sh
#
# Created by Kimiharu Miyakoshi on 2026/12/15.
# Copyright © 2026 Chronosystem Co., Ltd.
# SPDX-License-Identifier: MIT OR Apache-2.0

# The full local gate, run before push (lefthook pre-push).
set -eu

cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$*"; }

step "cargo fmt --check"
cargo fmt --all --check

step "cargo clippy (warnings are errors)"
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --features jemalloc -- -D warnings

step "cargo test"
cargo test --locked

step "cargo deny check"
cargo deny check

printf '\nall checks passed\n'
