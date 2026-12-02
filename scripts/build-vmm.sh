#!/usr/bin/env bash
# Builds the project's own copies of the VMM (libkrun) and the guest kernel
# library (libkrunfw), the two libraries a release bundles:
#
#   scripts/build-vmm.sh [outdir]
#
# They land in <outdir>/lib, by default guest/out/vmm/<os>-<arch>/lib, made
# to be found beside the shim and nowhere else:
#
#   macOS   lib/libkrun.2.dylib     install name @rpath/libkrun.2.dylib
#           lib/libkrunfw.6.dylib   install name @rpath/libkrunfw.6.dylib
#   Linux   lib/libkrun.so.2        SONAME libkrun.so.2
#           lib/libkrunfw.so.6      SONAME libkrunfw.so.6
#
# with libkrun.dylib or libkrun.so beside them for the linker. A shim
# linked against them looks for both in its own rpath, which the release
# sets to the tree's lib directory. Neither library holds a path of the
# machine that built it.
#
# The sources are pinned: libkrun 2 from a commit of its main branch, which
# has no release yet, built here with the block and network devices, and
# libkrunfw 6's. On macOS that is the
# prebuilt kernel bundle the libkrunfw project publishes for macOS
# builders, kernel.c, compiled here into the dylib, so no Linux kernel is
# built. On Linux it is the project's prebuilt shared library. The kernel's
# own source is the libkrun/linux tag below, and a release names it.
#
# libkrun embeds a small Linux init, which on macOS is cross-compiled with
# Apple's clang, a Debian sysroot that libkrun's Makefile downloads, and an
# ld.lld that this script makes from the rust-lld every Rust toolchain
# ships. bindgen needs libclang, which the Command Line Tools have. The
# init is Rust, built for <arch>-unknown-linux-musl, so that target has to
# be installed: rustup target add aarch64-unknown-linux-musl. So the macOS
# build needs Rust with that target, the Command Line Tools, curl and xz,
# and nothing from Homebrew. The Linux build needs what
# scripts/install-libkrun.sh needs. enclo boots the guest kernel straight
# into its own agent and does not use that init, but libkrun carries it.
#
# Downloads and builds are kept in guest/out/cache, so a second run with
# the same versions does nothing but check them.

set -euo pipefail

# libkrun's main branch is version 2.0.0 and has no tag. This is its commit
# of 2026-11-30.
LIBKRUN_COMMIT=737df7fd84b9d1cbdbe1be602969af478e80cc25
LIBKRUN_VERSION=2.0.0
LIBKRUN_SHA256=98d2f56d38d52a77ce08678f0df1a60842a8f6761875468f7f4e676d30e51e1e
LIBKRUNFW_VERSION=6.0.0
# The prebuilt kernel bundle for macOS builders, and the prebuilt libraries
# for Linux.
LIBKRUNFW_PREBUILT_SHA256_aarch64=e78a6bbc217260d58ff21999c885db9a988c1d5c050206a80f662652857d14fe
LIBKRUNFW_SHA256_x86_64=fdc1ff9ea506d20f1334af4fe64ba20f5a8dedeccbfacaf5fc8b030cb0465fe0
LIBKRUNFW_SHA256_aarch64=11c3501f9d652bd28e71ba3d521005c50fba9dae3b8b3a73c45881b17ca01455
# libkrunfw's source, for the licences the Linux libraries come without.
LIBKRUNFW_SOURCE_SHA256=1844142c8f79beac0dd47ae700b8a3d756d4d5d2338f9f53967c419d1e7ff4c7
# The kernel the guest kernel library was built from, Linux 7.3.6: its
# source is what a binary release of it has to be accompanied by.
# libkrunfw 6.0.0 builds the head of libkrun/linux's libkrunfw-linux-7.3.x
# branch, which was this commit when it was released.
KERNEL_SOURCE=https://github.com/libkrun/linux/archive/68236f25ff94d308744506a41071f9e5bea49e88.tar.gz

die() {
    echo "build-vmm: $*" >&2
    exit 1
}

case ${1:-} in
    -h | --help)
        sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
        exit 0
        ;;
esac

# libkrun's Makefile runs cargo and then copies the library from its own
# target/release. A CARGO_TARGET_DIR from the caller, such as the one
# scripts/release.sh sets for enclo's build, sends cargo's output elsewhere
# and the copy fails. Only a build tree that was already complete hid that.
unset CARGO_TARGET_DIR

os=$(uname -s)
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) die "unsupported host architecture $(uname -m)" ;;
esac
case $os in
    Darwin) [ "$arch" = aarch64 ] || die "macOS builds are Apple Silicon only" ;;
    Linux) ;;
    *) die "unsupported host $os" ;;
esac

repo=$(cd "$(dirname "$0")/.." && pwd)
cache=$repo/guest/out/cache
out=${1:-$repo/guest/out/vmm/$(echo "$os" | tr '[:upper:]' '[:lower:]')-$arch}
case $out in
    /*) ;;
    *) out=$PWD/$out ;;
esac
mkdir -p "$cache" "$out/lib"

sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}
fetch() {
    local url=$1 file=$2 expected=$3 actual
    if [ -f "$file" ] && [ "$(sha256 "$file")" = "$expected" ]; then
        return
    fi
    curl -fsSL -o "$file.tmp" "$url"
    actual=$(sha256 "$file.tmp")
    [ "$actual" = "$expected" ] || die "$(basename "$file") has sha256 $actual, expected $expected"
    mv "$file.tmp" "$file"
}

echo "==> libkrun $LIBKRUN_VERSION at ${LIBKRUN_COMMIT:0:12}, from source"
source_tarball=$cache/libkrun-$LIBKRUN_COMMIT.tar.gz
fetch "https://github.com/libkrun/libkrun/archive/$LIBKRUN_COMMIT.tar.gz" \
    "$source_tarball" "$LIBKRUN_SHA256"
build=$cache/libkrun-$LIBKRUN_COMMIT
if [ ! -f "$build/Makefile" ]; then
    rm -rf "$build"
    tar -xzf "$source_tarball" -C "$cache"
fi

# Rust keeps the paths of source files for its panic messages, which would
# put this machine's home directory into the libraries. libkrun's guest
# init builds the standard library from source, so rustup's directory is
# one of them.
remap="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry/src=/cargo --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/git/checkouts=/cargo-git --remap-path-prefix=${RUSTUP_HOME:-$HOME/.rustup}=/rustup --remap-path-prefix=$build=/libkrun"

if [ "$os" = Darwin ]; then
    for tool in cargo curl xzcat clang xcrun; do
        command -v "$tool" >/dev/null || die "$tool not found"
    done
    # libkrun's Makefile links the guest init with `-fuse-ld=lld`, which
    # Apple's clang finds as ld.lld on PATH. rust-lld is that linker.
    # Some toolchains build rust-lld against a shared libLLVM it only finds
    # under its own name, so each candidate is tried as ld.lld before use.
    tools=$cache/vmm-tools
    mkdir -p "$tools"
    rm -f "$tools/ld.lld"
    for candidate in "$(rustc --print sysroot)" "${RUSTUP_HOME:-$HOME/.rustup}"/toolchains/*; do
        for lld in "$candidate"/lib/rustlib/*/bin/rust-lld; do
            [ -x "$lld" ] || continue
            ln -sf "$lld" "$tools/ld.lld"
            if "$tools/ld.lld" --version >/dev/null 2>&1; then
                break 2
            fi
            rm -f "$tools/ld.lld"
        done
    done
    [ -e "$tools/ld.lld" ] ||
        die "no rust-lld that runs as ld.lld. Install a Rust toolchain from rustup, or put an ld.lld on PATH"
    clt_lib=$(cd "$(dirname "$(xcrun --find clang)")/../lib" && pwd)
    [ -f "$clt_lib/libclang.dylib" ] ||
        die "no libclang.dylib in $clt_lib. Install the Command Line Tools: xcode-select --install"
    # bindgen's build scripts load libclang by @rpath. The rpath goes on
    # the build scripts and also lands on libkrun, which is taken off below.
    PATH=$tools:$PATH LIBCLANG_PATH=$clt_lib \
        RUSTFLAGS="-C link-arg=-Wl,-rpath,$clt_lib $remap" \
        make -C "$build" BLK=1 NET=1
    built=$build/target/release/libkrun.$LIBKRUN_VERSION.dylib
    [ -f "$built" ] || die "the build did not make $built"
    install -m 0755 "$built" "$out/lib/libkrun.2.dylib"
    install_name_tool -id @rpath/libkrun.2.dylib "$out/lib/libkrun.2.dylib"
    install_name_tool -delete_rpath "$clt_lib" "$out/lib/libkrun.2.dylib" 2>/dev/null || true
    ln -sf libkrun.2.dylib "$out/lib/libkrun.dylib"

    echo "==> libkrunfw $LIBKRUNFW_VERSION, from the prebuilt kernel bundle"
    bundle=$cache/libkrunfw-prebuilt-$LIBKRUNFW_VERSION-$arch.tgz
    fetch "https://github.com/libkrun/libkrunfw/releases/download/v$LIBKRUNFW_VERSION/libkrunfw-prebuilt-$arch.tgz" \
        "$bundle" "$LIBKRUNFW_PREBUILT_SHA256_aarch64"
    fw=$cache/libkrunfw-prebuilt-$LIBKRUNFW_VERSION
    rm -rf "$fw"
    mkdir -p "$fw"
    tar -xzf "$bundle" -C "$fw"
    # The same command libkrunfw's Makefile runs, with the install name the
    # release needs. The linker notes that it lowers the kernel's 64 KiB
    # alignment to a page, which libkrun does not depend on.
    (cd "$fw/libkrunfw" &&
        cc -fPIC -DABI_VERSION=6 -shared -install_name @rpath/libkrunfw.6.dylib \
            -o "$out/lib/libkrunfw.6.dylib" kernel.c 2>&1 |
        grep -v 'reducing alignment of section __DATA,__data' || true)
    [ -f "$out/lib/libkrunfw.6.dylib" ] || die "libkrunfw did not build"
    cp "$fw/libkrunfw/LICENSE-LGPL-2.1-only" "$fw/libkrunfw/LICENSE-GPL-2.0-only" "$out/"

    # install_name_tool leaves the linker's ad-hoc signature broken, and
    # an arm64 Mac does not load a library whose signature does not verify.
    codesign --force --sign - "$out/lib/libkrun.2.dylib" "$out/lib/libkrunfw.6.dylib"

    # Nothing of this machine may be left in either library.
    for lib in libkrun.2.dylib libkrunfw.6.dylib; do
        if LC_ALL=C grep -a -q -F -e "$HOME" -e "$repo" "$out/lib/$lib"; then
            die "$lib still holds a path under $HOME"
        fi
        if otool -l "$out/lib/$lib" | grep -A2 LC_RPATH | grep -q path; then
            die "$lib still carries an rpath: $(otool -l "$out/lib/$lib" | grep -A2 LC_RPATH | grep path)"
        fi
        if otool -L "$out/lib/$lib" | tail -n +2 | grep -v -E '^\s+(/usr/lib/|/System/Library/|@rpath/)' | grep -q .; then
            die "$lib links something outside the system and its own tree: $(otool -L "$out/lib/$lib")"
        fi
    done
else
    for tool in cargo cc make curl tar patchelf; do
        command -v "$tool" >/dev/null || die "$tool not found"
    done
    RUSTFLAGS="$remap" make -C "$build" BLK=1 NET=1
    built=$(find "$build/target/release" -maxdepth 1 -name 'libkrun.so.*.*.*' | head -n 1)
    [ -n "$built" ] || die "the build did not make libkrun.so"
    install -m 0755 "$built" "$out/lib/libkrun.so.2"
    patchelf --set-soname libkrun.so.2 "$out/lib/libkrun.so.2"
    patchelf --remove-rpath "$out/lib/libkrun.so.2"
    ln -sf libkrun.so.2 "$out/lib/libkrun.so"

    echo "==> libkrunfw $LIBKRUNFW_VERSION ($arch, prebuilt)"
    fw_tarball=$cache/libkrunfw-$LIBKRUNFW_VERSION-$arch.tgz
    fw_sha_var=LIBKRUNFW_SHA256_$arch
    fetch "https://github.com/libkrun/libkrunfw/releases/download/v$LIBKRUNFW_VERSION/libkrunfw-$arch.tgz" \
        "$fw_tarball" "${!fw_sha_var}"
    fw=$cache/libkrunfw-$LIBKRUNFW_VERSION-$arch
    rm -rf "$fw"
    mkdir -p "$fw"
    tar -xzf "$fw_tarball" -C "$fw"
    fw_library=$fw/lib/$arch-linux-gnu/libkrunfw.so.$LIBKRUNFW_VERSION
    [ -f "$fw_library" ] || die "$(basename "$fw_tarball") does not hold the library where it is expected"
    install -m 0755 "$fw_library" "$out/lib/libkrunfw.so.6"
    # The prebuilt library comes without its licences. They are in the
    # source of the same tag.
    fw_source=$cache/libkrunfw-$LIBKRUNFW_VERSION-source.tar.gz
    fetch "https://github.com/libkrun/libkrunfw/archive/refs/tags/v$LIBKRUNFW_VERSION.tar.gz" \
        "$fw_source" "$LIBKRUNFW_SOURCE_SHA256"
    for licence in LICENSE-LGPL-2.1-only LICENSE-GPL-2.0-only; do
        tar -xzOf "$fw_source" "libkrunfw-$LIBKRUNFW_VERSION/$licence" >"$out/$licence"
    done
fi

printf 'libkrun %s (%s)\nlibkrunfw %s\nkernel source %s\n' \
    "$LIBKRUN_VERSION" "$LIBKRUN_COMMIT" "$LIBKRUNFW_VERSION" "$KERNEL_SOURCE" >"$out/VERSIONS"
echo "==> done: $out/lib"
ls -l "$out/lib"
