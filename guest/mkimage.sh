#!/usr/bin/env bash
# Builds the two guest images that hold none of enclo's own code: the Alpine
# root image and an empty writable disk.
#
#   guest/mkimage.sh check  MKFS_EROFS
#   guest/mkimage.sh alpine TARBALL
#   guest/mkimage.sh rootfs MKFS_EROFS TARBALL OUT
#   guest/mkimage.sh disk   MKE2FS OUT [SIZE]
#   guest/mkimage.sh all    MKFS_EROFS MKE2FS DIR
#
# `alpine` makes TARBALL the pinned Alpine minirootfs for this machine's
# architecture: it downloads it from Alpine unless the file is already there
# with the right checksum. `rootfs` turns that tarball into the root image.
# `all` does the three steps for an install: it leaves `rootfs.erofs` and
# `sandbox-template.ext4` in DIR and keeps no tarball. It makes only what is
# missing, and a template of another size again.
#
# `guest/build.sh` calls this, and a release carries a copy of it. So an
# install from a release, such as the one Homebrew does, makes these images
# from the same Alpine and with the same options as a build from source,
# and the release itself holds no part of Alpine. The script reads nothing
# else from this repository, and the caller names mkfs.erofs and mke2fs
# because they are not always on PATH.

set -euo pipefail

ALPINE_VERSION=3.24.4
ALPINE_SHA256_aarch64=4b14c18f7e90a063b61462ea1462a5732c154bf6adad594974fe6487cd98a8de
ALPINE_SHA256_x86_64=cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012

# mkfs.erofs defaults to the build host's page size, which is 16K on Apple
# Silicon. The guest kernel uses 4K pages and cannot mount a larger block, so
# the block size is pinned and an image built anywhere boots anywhere.
EROFS_BLOCK_SIZE=4096
# The size of a sandbox's disk. It is sparse, so this is a ceiling, not a
# cost: an empty one takes about 5.5 MB on the host. SANDBOX_BYTES is the
# same number, for checking a template that is already there.
SANDBOX_SIZE=64G
SANDBOX_BYTES=68719476736
# The journal's size in MiB. mke2fs would give a 64 GiB filesystem a 512 MiB
# journal, which the guest fills in on the host as it writes. 64 MiB is
# what mke2fs gives an 8 GiB one.
JOURNAL_MIB=64

die() {
    echo "mkimage.sh: $*" >&2
    exit 1
}

usage() {
    sed -n '5,9p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
}

sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

# The block size option and tar mode both arrived in erofs-utils 1.7, and a
# build without zlib has tar mode but cannot read a .tar.gz.
check_erofs() {
    local mkfs_erofs=$1 help
    [ -x "$mkfs_erofs" ] || die "$mkfs_erofs is not an executable file"
    # Older releases print their help to stderr, and some exit non-zero
    # after it.
    help=$("$mkfs_erofs" --help 2>&1 || true)
    case $help in
        *--tar*) ;;
        *) die "$mkfs_erofs is too old, erofs-utils 1.7 or newer is needed. docs/building.md in the enclo repository says how to build one" ;;
    esac
    # Without zlib the help lists neither spelling of the option.
    case $help in
        *gzip*) ;;
        *) die "$mkfs_erofs was built without zlib and cannot read a .tar.gz. Rebuild erofs-utils with the zlib headers installed" ;;
    esac
}

[ $# -ge 1 ] || usage
action=$1
shift

case $action in
    check)
        [ $# -eq 1 ] || usage
        check_erofs "$1"
        ;;
    alpine)
        [ $# -eq 1 ] || usage
        tarball=$1
        case "$(uname -m)" in
            arm64 | aarch64) arch=aarch64 ;;
            x86_64 | amd64) arch=x86_64 ;;
            *) die "unsupported host architecture $(uname -m)" ;;
        esac
        expected_var=ALPINE_SHA256_$arch
        expected=${!expected_var}
        if [ -f "$tarball" ] && [ "$(sha256 "$tarball")" = "$expected" ]; then
            exit 0
        fi
        command -v curl >/dev/null || die "curl not found"
        name=alpine-minirootfs-$ALPINE_VERSION-$arch.tar.gz
        echo "==> Alpine $ALPINE_VERSION $arch, from dl-cdn.alpinelinux.org"
        rm -f "$tarball.tmp"
        curl -fsSL --retry 3 -o "$tarball.tmp" \
            "https://dl-cdn.alpinelinux.org/alpine/v${ALPINE_VERSION%.*}/releases/$arch/$name" ||
            die "downloading $name from dl-cdn.alpinelinux.org failed"
        actual=$(sha256 "$tarball.tmp")
        if [ "$actual" != "$expected" ]; then
            rm -f "$tarball.tmp"
            die "$name has sha256 $actual, expected $expected"
        fi
        mv "$tarball.tmp" "$tarball"
        ;;
    rootfs)
        [ $# -eq 3 ] || usage
        mkfs_erofs=$1 tarball=$2 out=$3
        check_erofs "$mkfs_erofs"
        [ -f "$tarball" ] || die "$tarball is missing"
        # Tar mode reads the archive directly, so ownership, modes and device
        # nodes come from the tar headers and nothing is unpacked on the
        # host. The guest kernel has LZ4 only, so that is the one compressor
        # we can use. `--gzip` is the spelling every release with tar mode
        # accepts. Newer ones also call it `--ungzip`. The fixed timestamp
        # and UUID make the same tarball give the same image on any host.
        rm -f "$out.tmp"
        "$mkfs_erofs" --quiet -b "$EROFS_BLOCK_SIZE" -zlz4hc --tar=f --gzip -T 0 \
            -U 00000000-0000-0000-0000-000000000002 "$out.tmp" "$tarball"
        mv "$out.tmp" "$out"
        ;;
    disk)
        [ $# -eq 2 ] || [ $# -eq 3 ] || usage
        mke2fs=$1 out=$2 size=${3:-$SANDBOX_SIZE}
        [ -x "$mke2fs" ] || die "$mke2fs is not an executable file"
        rm -f "$out.tmp"
        # root_owner: the filesystem root would otherwise belong to the user
        # running this script. The lazy options keep mkfs from writing the
        # whole inode table.
        "$mke2fs" -q -F -t ext4 -m 0 -L enclo-upper -J size="$JOURNAL_MIB" \
            -E root_owner=0:0,lazy_itable_init=1,lazy_journal_init=1 \
            "$out.tmp" "$size"
        mv "$out.tmp" "$out"
        ;;
    all)
        [ $# -eq 3 ] || usage
        mkfs_erofs=$1 mke2fs=$2 dir=$3
        [ -d "$dir" ] || die "$dir is not a directory"
        # Each image is written under another name and renamed, so one that
        # is there is whole. Homebrew runs this again when it puts an old
        # version back after a failed upgrade, and that must not depend on
        # Alpine's server answering.
        # Only what is missing is made. A template of another size, from an
        # older release, is made again, which needs no network.
        # "$BASH" and not "$0" alone: a script started as `bash mkimage.sh`
        # has a name bash would look up on PATH.
        if [ ! -f "$dir/rootfs.erofs" ]; then
            tarball=$dir/alpine-minirootfs.tar.gz
            "$BASH" "$0" alpine "$tarball"
            "$BASH" "$0" rootfs "$mkfs_erofs" "$tarball" "$dir/rootfs.erofs"
            rm -f "$tarball"
        fi
        template=$dir/sandbox-template.ext4
        length=
        [ -f "$template" ] && length=$(ls -ln "$template" | awk '{print $5}')
        if [ "$length" != "$SANDBOX_BYTES" ]; then
            "$BASH" "$0" disk "$mke2fs" "$template"
        fi
        ;;
    *)
        usage
        ;;
esac
