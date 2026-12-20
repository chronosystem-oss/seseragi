#!/bin/sh
#
# seseragi
# check.sh
#
# Created by Kimiharu Miyakoshi on 2026/12/15.
# Copyright © 2003-2026 Chronosystem Co., Ltd.
# SPDX-License-Identifier: MIT OR Apache-2.0
#

# The full local gate, run before push (lefthook pre-push).
set -eu

cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$*"; }

step "signature headers"
# The checker is a byte-identical copy shared across repositories and keeps the header of its origin
git ls-files | grep -vx 'scripts/check_source_signatures.py' |
  xargs python3 scripts/check_source_signatures.py --product seseragi --license 'MIT OR Apache-2.0'

step "publish check (secrets, private paths and words, AI attribution)"
scripts/check_publish.sh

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
