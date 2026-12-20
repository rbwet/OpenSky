#!/bin/bash
# Everything CI would run: lints, then the full test suite (which includes
# hardware encode/decode and real host<->client sessions over loopback).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo clippy --workspace --all-targets -- -D warnings
# Serial: the streaming tests assert on timing and share the hardware codecs.
cargo test --workspace -- --test-threads=1
