#!/usr/bin/env bash
# Installs libkrun and libkrunfw system-wide on a Linux host.
#
#   scripts/install-libkrun.sh [prefix]
#
# enclo needs libkrun 2 and libkrunfw 6, which no distribution packages yet:
# Fedora and openSUSE package libkrun 1, whose API is a different one. This
# builds libkrun from the commit of its main branch that
# scripts/build-vmm.sh pins, and unpacks the libkrunfw binary its project
# publishes, which saves building a kernel. `make shim` does not need this:
# it uses scripts/build-vmm.sh's copies in guest/out/vmm.
#
# Both end up in <prefix>/lib64, with the header in <prefix>/include. The
# default prefix is /usr/local, which needs root, and root needs cargo on its
# PATH. Any other directory works without root: the build then finds the
# libraries through LIBKRUN_LIB_DIR, which this script prints at the end.
#
# Needs cargo with the <arch>-unknown-linux-musl target, for libkrun's guest
# init, a C compiler with the static C library (libc6-dev on Debian,
# glibc-static on Fedora), libclang, make, curl and tar. Downloads and the
# build tree are kept in guest/out/cache, so a second run is quick.

set -euo pipefail

# The same pins as scripts/build-vmm.sh.
LIBKRUN_COMMIT=737df7fd84b9d1cbdbe1be602969af478e80cc25
LIBKRUN_VERSION=2.0.0
LIBKRUN_SHA256=98d2f56d38d52a77ce08678f0df1a60842a8f6761875468f7f4e676d30e51e1e
LIBKRUNFW_VERSION=6.0.0
LIBKRUNFW_SHA256_x86_64=fdc1ff9ea506d20f1334af4fe64ba20f5a8dedeccbfacaf5fc8b030cb0465fe0
LIBKRUNFW_SHA256_aarch64=11c3501f9d652bd28e71ba3d521005c50fba9dae3b8b3a73c45881b17ca01455

die() {
    echo "install-libkrun: $*" >&2
    exit 1
}

case ${1:-} in
    -h | --help)
        sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
        exit 0
        ;;
esac

[ "$(uname -s)" = Linux ] || die "this is for Linux hosts. On macOS: brew install libkrun libkrunfw"
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) die "unsupported host architecture $(uname -m)" ;;
esac

prefix=${1:-/usr/local}
case $prefix in
    /*) ;;
    *) die "the prefix must be an absolute path, got $prefix" ;;
esac
libdir=$prefix/lib64

repo=$(cd "$(dirname "$0")/.." && pwd)
cache=$repo/guest/out/cache

for tool in cargo cc make curl tar sha256sum; do
    command -v "$tool" >/dev/null || die "$tool not found"
done
if ! mkdir -p "$libdir" 2>/dev/null || ! [ -w "$libdir" ]; then
    die "cannot write to $libdir. Run this as root, or pass a prefix you own"
fi

# Root may be running this from another user's checkout. What it leaves under
# guest/out goes back to the checkout's owner, or the next `make guest` could
# not write there.
staging=
finish() {
    [ -z "$staging" ] || rm -rf "$staging"
    if [ "$(id -u)" -eq 0 ] && [ -d "$repo/guest/out" ]; then
        chown -R "$(stat -c %u:%g "$repo")" "$repo/guest/out"
    fi
}
trap finish EXIT
mkdir -p "$cache"

# Downloads $1 to $2 unless a file with checksum $3 is already there.
fetch() {
    local url=$1 file=$2 expected=$3 actual
    if [ -f "$file" ] && [ "$(sha256sum "$file" | cut -d' ' -f1)" = "$expected" ]; then
        return
    fi
    curl -fsSL -o "$file.tmp" "$url"
    actual=$(sha256sum "$file.tmp" | cut -d' ' -f1)
    [ "$actual" = "$expected" ] || die "$(basename "$file") has sha256 $actual, expected $expected"
    mv "$file.tmp" "$file"
}

echo "==> libkrunfw $LIBKRUNFW_VERSION ($arch, prebuilt)"
fw_tarball=$cache/libkrunfw-$LIBKRUNFW_VERSION-$arch.tgz
fw_sha_var=LIBKRUNFW_SHA256_$arch
fetch "https://github.com/libkrun/libkrunfw/releases/download/v$LIBKRUNFW_VERSION/libkrunfw-$arch.tgz" \
    "$fw_tarball" "${!fw_sha_var}"
# The archive holds lib/<arch>-linux-gnu/libkrunfw.so.<version> and two
# symlinks to it. libkrun asks the loader for the middle name, the soname.
staging=$(mktemp -d)
tar -xzf "$fw_tarball" -C "$staging"
fw_library=$staging/lib/$arch-linux-gnu/libkrunfw.so.$LIBKRUNFW_VERSION
[ -f "$fw_library" ] || die "$(basename "$fw_tarball") does not hold the library where it is expected"
install -m 0755 "$fw_library" "$libdir/"
ln -sf "libkrunfw.so.$LIBKRUNFW_VERSION" "$libdir/libkrunfw.so.${LIBKRUNFW_VERSION%%.*}"
ln -sf "libkrunfw.so.${LIBKRUNFW_VERSION%%.*}" "$libdir/libkrunfw.so"

echo "==> libkrun $LIBKRUN_VERSION at ${LIBKRUN_COMMIT:0:12} (from source)"
source_tarball=$cache/libkrun-$LIBKRUN_COMMIT.tar.gz
fetch "https://github.com/libkrun/libkrun/archive/$LIBKRUN_COMMIT.tar.gz" \
    "$source_tarball" "$LIBKRUN_SHA256"
build=$cache/libkrun-$LIBKRUN_COMMIT
if [ ! -f "$build/Makefile" ]; then
    rm -rf "$build"
    tar -xzf "$source_tarball" -C "$cache"
fi
# BLK and NET turn on the block and network devices. Without them the
# library lacks two of the functions enclo calls. PREFIX is on both lines
# because the build writes it into libkrun.pc.
make -C "$build" BLK=1 NET=1 PREFIX="$prefix"
make -C "$build" BLK=1 NET=1 PREFIX="$prefix" install

echo "==> done"
ls -l "$libdir"/libkrun*
if [ "$prefix" = /usr/local ]; then
    echo "The build finds libkrun in $libdir by itself: make m0"
else
    echo "Tell the build where libkrun is:"
    echo "    LIBKRUN_LIB_DIR=$libdir make m0"
fi
