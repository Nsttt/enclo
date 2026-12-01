#!/usr/bin/env bash
# Installs apko, which builds the Wolfi root image, on a Linux host.
#
#   scripts/install-apko.sh [prefix]
#
# apko is Chainguard's tool for building images from Wolfi packages, and
# guest/mkimage.sh runs it. Homebrew packages it for macOS. Linux
# distributions do not, so this unpacks the binary apko's project publishes
# for each release, checked against the checksum pinned here.
#
# It ends up in <prefix>/bin. The default prefix is ~/.local, which needs no
# root. Put <prefix>/bin on PATH, as the script says at the end. Needs curl
# and tar. The download is kept in guest/out/cache.

set -euo pipefail

APKO_VERSION=1.5.4
APKO_SHA256_x86_64=d86fd6c93d141da8a0634c8b5b51d117975603d657c18b0393b25827efc55c8c
APKO_SHA256_aarch64=6a08315ea0d4643f3188e23991f720914d0c4a51cdb5b602cd5d80b24204eb9c

die() {
    echo "install-apko: $*" >&2
    exit 1
}

case ${1:-} in
    -h | --help)
        sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
        exit 0
        ;;
esac

[ "$(uname -s)" = Linux ] || die "this is for Linux hosts. On macOS: brew install apko"
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 goarch=amd64 ;;
    aarch64 | arm64) arch=aarch64 goarch=arm64 ;;
    *) die "unsupported host architecture $(uname -m)" ;;
esac

prefix=${1:-$HOME/.local}
case $prefix in
    /*) ;;
    *) die "the prefix must be an absolute path, got $prefix" ;;
esac

repo=$(cd "$(dirname "$0")/.." && pwd)
cache=$repo/guest/out/cache
mkdir -p "$cache" "$prefix/bin"

name=apko_${APKO_VERSION}_linux_$goarch
tarball=$cache/$name.tar.gz
expected_var=APKO_SHA256_$arch
expected=${!expected_var}
if ! [ -f "$tarball" ] || [ "$(sha256sum "$tarball" | cut -d' ' -f1)" != "$expected" ]; then
    echo "==> apko $APKO_VERSION ($arch)"
    curl -fsSL -o "$tarball.tmp" \
        "https://github.com/chainguard-dev/apko/releases/download/v$APKO_VERSION/$name.tar.gz" ||
        die "downloading $name.tar.gz failed"
    actual=$(sha256sum "$tarball.tmp" | cut -d' ' -f1)
    [ "$actual" = "$expected" ] || die "$name.tar.gz has sha256 $actual, expected $expected"
    mv "$tarball.tmp" "$tarball"
fi
tar -xzOf "$tarball" "$name/apko" >"$prefix/bin/apko.tmp"
chmod 0755 "$prefix/bin/apko.tmp"
mv "$prefix/bin/apko.tmp" "$prefix/bin/apko"
"$prefix/bin/apko" version >/dev/null || die "the apko in $prefix/bin does not run"
echo "==> $prefix/bin/apko"
case ":$PATH:" in
    *":$prefix/bin:"*) ;;
    *) echo "Add it to your PATH: export PATH=\"$prefix/bin:\$PATH\"" ;;
esac
