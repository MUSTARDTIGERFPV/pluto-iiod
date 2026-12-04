#!/bin/bash
set -o pipefail
source ~/.cargo/env
cd "$(dirname "$0")/../piiod"
cargo build --release --color never 2>&1 | grep -vE "^\s+(Compiling|Locking|Adding|Updating|Downloaded|Downloading)" | head -${LINES_MAX:-80} || true
B=${CARGO_TARGET_DIR:-target}/armv7-unknown-linux-gnueabihf/release/piiod
[ -f $B ] && mkdir -p ../out && cp $B ../out/ && arm-linux-gnueabihf-strip ../out/piiod && ls -la ../out/piiod
