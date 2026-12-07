#!/usr/bin/env bash
#
# The U-Boot bench: pyrographer's serial console against mainline U-Boot, in QEMU.
#
# It fetches U-Boot at a pinned release into a cache directory, builds three
# qemu_arm64 images from the fragments in bench/uboot/, and runs the `ubootbench`
# harness against them. U-Boot is GPL-2.0, so neither its source nor an image
# built from it is kept in this tree: the cache lives outside it, and only the
# fragments, which are this project's own, are committed.
#
# Usage:
#     ./bench/run-uboot-bench.sh                       # fetch, build, run
#     ./bench/run-uboot-bench.sh --fetch-host-tools    # first fetch bison, flex, m4
#
# It needs no privilege. The cache is $PYROGRAPHER_BENCH_CACHE, or
# ~/.cache/pyrographer-bench. Everything the harness prints is teed to
# bench/reports/.
#
# The TFTP passes need a network. Where the host lets an unprivileged user make a
# network namespace, the harness runs inside one (unshare -rn), as root of a
# network nobody else can see, and makes a tap device there for QEMU. Where it does
# not, the script says so and the harness runs the other passes.
#
# **It exits non-zero if any check failed**, and `pipefail` is what carries the
# harness's own status out through the `tee`.

set -u -o pipefail

TAG=v2026.10
COMMIT=5508406582f6f7120dce0c4b3059819a41788db2
REPO="${UBOOT_REPO:-https://git.u-boot-project.org/u-boot/u-boot.git}"

HERE="$(cd "$(dirname "$0")/.." && pwd)"
CACHE="${PYROGRAPHER_BENCH_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/pyrographer-bench}"
SRC="$CACHE/u-boot-$TAG"
TOOLS="$CACHE/hosttools"
CROSS_COMPILE="${CROSS_COMPILE:-aarch64-linux-gnu-}"
STAMP="$(date +%Y-%m-%d-%H%M%S)"
LOG="$HERE/bench/reports/uboot-$STAMP.log"

die() {
    echo "$*" >&2
    exit 1
}

# bison and flex, with the m4 bison runs, unpacked into the cache by
# --fetch-host-tools. A host that has its own never looks here.
use_cached_tools() {
    if [ -x "$TOOLS/usr/bin/bison" ]; then
        export PATH="$TOOLS/usr/bin:$PATH"
        export BISON_PKGDATADIR="$TOOLS/usr/share/bison"
    fi
}

if [ "${1:-}" = "--fetch-host-tools" ]; then
    command -v apt-get >/dev/null && command -v dpkg-deb >/dev/null ||
        die "--fetch-host-tools needs apt-get and dpkg-deb. Install bison and flex another way."
    mkdir -p "$TOOLS/debs" || exit 1
    ( cd "$TOOLS/debs" && apt-get download bison flex m4 ) || die "apt-get download failed"
    for deb in "$TOOLS"/debs/*.deb; do
        dpkg-deb -x "$deb" "$TOOLS" || exit 1
    done
    echo "bison, flex and m4 are in $TOOLS"
elif [ $# -gt 0 ]; then
    die "usage: $0 [--fetch-host-tools]"
fi
use_cached_tools

missing=()
for tool in git make python3 qemu-system-aarch64 "${CROSS_COMPILE}gcc" bison flex script; do
    command -v "$tool" >/dev/null || missing+=("$tool")
done
if [ ${#missing[@]} -gt 0 ]; then
    echo "missing host tools: ${missing[*]}" >&2
    case " ${missing[*]} " in
        *" bison "* | *" flex "*)
            echo "bison and flex can be fetched into the cache without root:" >&2
            echo "    $0 --fetch-host-tools" >&2
            ;;
    esac
    exit 1
fi

if [ ! -d "$SRC/.git" ]; then
    echo "fetching U-Boot $TAG from $REPO"
    git clone --quiet --depth 1 --branch "$TAG" "$REPO" "$SRC" ||
        die "could not fetch U-Boot $TAG"
fi
[ "$(git -C "$SRC" rev-parse HEAD)" = "$COMMIT" ] ||
    die "$SRC is not U-Boot $TAG at $COMMIT. Remove it, and it is fetched again."

# Build one image: qemu_arm64_defconfig, then each fragment in order. Prints the
# image's path.
build() {
    local name="$1"
    shift
    local out="$CACHE/build-$TAG-$name"
    mkdir -p "$out" || return 1
    echo "building the $name image" >&2
    make -C "$SRC" O="$out" CROSS_COMPILE="$CROSS_COMPILE" qemu_arm64_defconfig \
        >"$out/config.log" 2>&1 || return 1
    cat "$@" >>"$out/.config"
    make -C "$SRC" O="$out" CROSS_COMPILE="$CROSS_COMPILE" olddefconfig \
        >>"$out/config.log" 2>&1 || return 1

    # Every line a fragment sets must survive olddefconfig. A symbol a missing
    # dependency dropped would build an image other than the one described.
    local line
    while IFS= read -r line; do
        case "$line" in
            CONFIG_* | "# CONFIG_"*" is not set")
                grep -qxF "$line" "$out/.config" || {
                    echo "$name: '$line' did not survive olddefconfig" >&2
                    return 1
                }
                ;;
        esac
    done < <(cat "$@")

    make -C "$SRC" O="$out" CROSS_COMPILE="$CROSS_COMPILE" -j"$(nproc)" \
        >"$out/build.log" 2>&1 || {
        tail -20 "$out/build.log" >&2
        return 1
    }
    echo "$out/u-boot.bin"
}

BASE="$(build base "$HERE/bench/uboot/base.config")" || die "the base image did not build"
MENU="$(build bootmenu "$HERE/bench/uboot/base.config" "$HERE/bench/uboot/bootmenu.config")" ||
    die "the boot-menu image did not build"
KEYED="$(build keyed "$HERE/bench/uboot/base.config" "$HERE/bench/uboot/keyed.config")" ||
    die "the keyed-autoboot image did not build"

# The TFTP passes run where an unprivileged network namespace can be made.
WRAP=()
NET=()
if command -v ip >/dev/null && unshare -rn true 2>/dev/null; then
    WRAP=(unshare -rn)
    NET=(--net)
else
    echo "this host refuses an unprivileged network namespace, or has no ip command," >&2
    echo "so the TFTP passes will not run" >&2
fi

echo "building pyrographer and the harness"
(
    cd "$HERE" &&
        cargo build --release -p pyrographer --bin pyrographer &&
        cargo build --release -p pyrographer-core --example ubootbench
) || exit 1

{
    echo "# U-Boot bench, $STAMP"
    echo
    echo "host:   $(uname -sr)"
    echo "u-boot: $TAG ($COMMIT), qemu_arm64 with bench/uboot/*.config"
    echo "qemu:   $(qemu-system-aarch64 --version | head -1)"
    echo "rustc:  $(rustc --version)"
    echo
    "${WRAP[@]}" "$HERE/target/release/examples/ubootbench" \
        --cli "$HERE/target/release/pyrographer" --base "$BASE" --menu "$MENU" \
        --keyed "$KEYED" "${NET[@]}"
} 2>&1 | tee "$LOG"
