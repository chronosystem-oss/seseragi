# Changelog

## Unreleased

- Remove the GitHub Actions workflow; the gate is local only (`scripts/check.sh`, run by lefthook before push).
- The signature check skips the shared checker script, which keeps the header of its origin.
- Raise the minimum supported Rust version (MSRV) from 1.95 to 1.100 and pin the toolchain to 1.100.1 with `rust-toolchain.toml`.
- Update all dependencies to their latest releases, including `tikv-jemallocator` 0.6 to 0.8 (optional `jemalloc` feature).
