#!/usr/bin/env bash
#
# The modem bench: pyrographer's XMODEM and YMODEM senders against lrzsz's rx and
# rb, the receivers a Linux shell has, over a line with latency.
#
# Usage:
#     ./bench/run-modem-bench.sh                  # run
#     ./bench/run-modem-bench.sh --fetch-lrzsz    # first fetch lrzsz into the cache
#
# It needs no privilege. lrzsz is taken from $LRZSZ_DIR when that is set, then from
# the cache, then from PATH. The cache is $PYROGRAPHER_BENCH_CACHE, or
# ~/.cache/pyrographer-bench. lrzsz is GPL-2.0, so it is run and never kept in this
# tree. Everything the harness prints is teed to bench/reports/.
#
# **It exits non-zero if any check failed**, and `pipefail` is what carries the
# harness's own status out through the `tee`.

set -u -o pipefail

HERE="$(cd "$(dirname "$0")/.." && pwd)"
CACHE="${PYROGRAPHER_BENCH_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/pyrographer-bench}"
TOOLS="$CACHE/lrzsz"
STAMP="$(date +%Y-%m-%d-%H%M%S)"
LOG="$HERE/bench/reports/modem-$STAMP.log"

die() {
    echo "$*" >&2
    exit 1
}

if [ "${1:-}" = "--fetch-lrzsz" ]; then
    command -v apt-get >/dev/null && command -v dpkg-deb >/dev/null ||
        die "--fetch-lrzsz needs apt-get and dpkg-deb. Install lrzsz another way."
    mkdir -p "$TOOLS/debs" || exit 1
    ( cd "$TOOLS/debs" && apt-get download lrzsz ) || die "apt-get download failed"
    for deb in "$TOOLS"/debs/*.deb; do
        dpkg-deb -x "$deb" "$TOOLS" || exit 1
    done
    echo "lrzsz is in $TOOLS"
elif [ $# -gt 0 ]; then
    die "usage: $0 [--fetch-lrzsz]"
fi

# The directory rx and rb are in.
find_lrzsz() {
    local dir
    for dir in "${LRZSZ_DIR:-}" "$TOOLS/usr/bin"; do
        if [ -n "$dir" ] && [ -x "$dir/rx" ] && [ -x "$dir/rb" ]; then
            echo "$dir"
            return 0
        fi
    done
    if command -v rx >/dev/null && command -v rb >/dev/null; then
        dirname "$(command -v rx)"
        return 0
    fi
    return 1
}

LRZSZ="$(find_lrzsz)" || {
    echo "lrzsz's rx and rb were not found. They can be fetched into the cache without root:" >&2
    echo "    $0 --fetch-lrzsz" >&2
    exit 1
}
command -v socat >/dev/null || die "missing host tool: socat"

echo "building the harness"
( cd "$HERE" && cargo build --release -p pyrographer-core --example modembench ) || exit 1

{
    echo "# Modem bench, $STAMP"
    echo
    echo "host:   $(uname -sr)"
    echo "lrzsz:  $("$LRZSZ/rx" --version | head -1)"
    echo "socat:  $(socat -V | sed -n 2p)"
    echo "rustc:  $(rustc --version)"
    echo
    "$HERE/target/release/examples/modembench" --rx "$LRZSZ/rx" --rb "$LRZSZ/rb"
} 2>&1 | tee "$LOG"
