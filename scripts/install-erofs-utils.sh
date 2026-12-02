#!/usr/bin/env bash
# Builds erofs-utils from its pinned source and installs it, for a Linux
# host whose distribution packages an older one.
#
#   scripts/install-erofs-utils.sh [prefix]
#
# guest/build.sh needs 1.9 or newer. Ubuntu 24.04 packages 1.7.1, whose
# mkfs.erofs writes a broken image of the 4 GB root: with -zlz4hc in tar
# mode it marks some files as big pclusters without saying so in the
# superblock, and the guest kernel refuses to read them, /etc/sudoers.d
# among them. fsck.erofs 1.9.4 calls it inconsistent. Older releases lack
# tar mode altogether.
#
# The default prefix is /usr/local, which needs root. Any other directory
# works without it: put its bin on PATH before guest/build.sh runs. Needs a
# C compiler, make, autoconf, automake, libtool, pkg-config, the headers of
# liblz4 and libuuid, and curl. On Debian and Ubuntu:
#
#   sudo apt install gcc make autoconf automake libtool pkg-config liblz4-dev uuid-dev curl
#
# The download and the build tree are kept in guest/out/cache.

set -euo pipefail

EROFS_UTILS_VERSION=1.9.4
EROFS_UTILS_SHA256=7d135aa2550326a5acf20f53c518aea5a8900015ce50700044e40f818c31dd80

die() {
    echo "install-erofs-utils: $*" >&2
    exit 1
}

case ${1:-} in
    -h | --help)
        sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
        exit 0
        ;;
esac

prefix=${1:-/usr/local}
case $prefix in
    /*) ;;
    *) die "the prefix must be an absolute path, got $prefix" ;;
esac

repo=$(cd "$(dirname "$0")/.." && pwd)
cache=$repo/guest/out/cache
mkdir -p "$cache"

for tool in cc make curl tar autoreconf libtoolize pkg-config; do
    command -v "$tool" >/dev/null || die "$tool not found"
done

sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

tarball=$cache/erofs-utils-$EROFS_UTILS_VERSION.tar.gz
if ! [ -f "$tarball" ] || [ "$(sha256 "$tarball")" != "$EROFS_UTILS_SHA256" ]; then
    curl -fsSL -o "$tarball.tmp" \
        "https://git.kernel.org/pub/scm/linux/kernel/git/xiang/erofs-utils.git/snapshot/erofs-utils-$EROFS_UTILS_VERSION.tar.gz"
    actual=$(sha256 "$tarball.tmp")
    [ "$actual" = "$EROFS_UTILS_SHA256" ] ||
        die "erofs-utils-$EROFS_UTILS_VERSION.tar.gz has sha256 $actual, expected $EROFS_UTILS_SHA256"
    mv "$tarball.tmp" "$tarball"
fi

build=$cache/erofs-utils-$EROFS_UTILS_VERSION
rm -rf "$build"
tar -xzf "$tarball" -C "$cache"
echo "==> erofs-utils $EROFS_UTILS_VERSION, from source"
# No FUSE mount, which nothing here uses. LZ4 is the one compressor the
# guest kernel reads.
(cd "$build" && ./autogen.sh >/dev/null && ./configure --quiet --prefix="$prefix" --disable-fuse \
    && make --quiet -j"$(getconf _NPROCESSORS_ONLN)")
mkdir -p "$prefix" 2>/dev/null || true
[ -w "$prefix" ] || die "cannot write to $prefix. Run this as root, or pass a prefix you own"
make -C "$build" --quiet install
# configure turns LZ4 on when it finds the library, and quietly off when it
# does not, which would leave a mkfs.erofs that cannot write the root image.
"$prefix/bin/mkfs.erofs" --help 2>&1 | grep -q lz4hc ||
    die "$prefix/bin/mkfs.erofs was built without LZ4. Install liblz4's headers and run this again"
"$prefix/bin/mkfs.erofs" -V
