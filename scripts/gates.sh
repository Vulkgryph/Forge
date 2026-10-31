#!/usr/bin/env bash
# Run one of the release gates.
#
#   bash scripts/gates.sh identity --tracked
#   bash scripts/gates.sh advisories
#
# These were Python scripts. Nothing in this repository is Python now, which
# means a gate needs compiling before it can run — so this builds it first.
# `cargo build` is a no-op once it is up to date, so the cost is paid once per
# change to scripts/gates/ and not per invocation.
#
# Built in debug: these are I/O-bound (git plumbing, a network call to the
# advisory database) and a release build would cost more time to produce than
# it saves. Kept out of `default-members` in the workspace manifest, so an
# ordinary `cargo build` never pays for it at all.
set -uo pipefail

repo="$(cd -- "$(dirname -- "$0")/.." && pwd)"
cd "$repo" || exit 1

# Quiet unless it fails, in which case the error is the useful output.
if ! build_log="$(cargo build -q -p forge-gates 2>&1)"; then
    printf '%s\n' "$build_log" >&2
    echo "scripts/gates.sh: the gates binary does not build, so nothing was checked" >&2
    exit 1
fi

exec "$repo/target/debug/forge-gates" "$@"
