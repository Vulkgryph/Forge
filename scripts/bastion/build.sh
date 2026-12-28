#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Build forge-agent for Bastion OS: single-threaded (`bastion` feature, no
# multi-thread runtime), static musl, x86_64, non-PIE (ET_EXEC).
#
#   scripts/bastion/build.sh            # -> target-bastion/x86_64-unknown-linux-musl/release/forge-agent
#
# Needs the `x86_64-unknown-linux-musl` rustup target and an
# `x86_64-linux-musl-gcc` cross toolchain on PATH (ring compiles C).
# The rustflags are passed by environment, not .cargo/config.toml, so no other
# build in the workspace sees them. A separate target dir keeps this away from
# the workspace `target/`.
set -eu
cd "$(dirname "$0")/../.."

CAP=$((16 * 1024 * 1024)) # EXEC_ELF_CAP

export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C relocation-model=static -C target-feature=+crt-static -C link-arg=-no-pie"
export CC_x86_64_unknown_linux_musl=x86_64-linux-musl-gcc
export AR_x86_64_unknown_linux_musl=x86_64-linux-musl-ar

cargo build -p forge-agent --release \
    --target x86_64-unknown-linux-musl \
    --no-default-features --features bastion \
    --target-dir target-bastion

BIN=target-bastion/x86_64-unknown-linux-musl/release/forge-agent

# The single-thread posture is a property of the dependency graph, so check
# the graph rather than trusting the flags above.
if cargo tree -p forge-agent --target x86_64-unknown-linux-musl \
    --no-default-features --features bastion -e features -i tokio \
    | grep -q 'tokio feature "rt-multi-thread"'; then
    echo "FAIL: rt-multi-thread is in the bastion dependency graph" >&2
    exit 1
fi

SIZE=$(wc -c < "$BIN" | tr -d ' ')
echo "$BIN"
echo "size: $SIZE bytes (cap $CAP, $((CAP - SIZE)) to spare)"
[ "$SIZE" -le "$CAP" ] || { echo "FAIL: over EXEC_ELF_CAP" >&2; exit 1; }
