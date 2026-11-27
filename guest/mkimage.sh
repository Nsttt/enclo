#!/usr/bin/env bash
# Builds the two guest images that hold none of enclo's own code: the Alpine
# root image and an empty writable disk.
#
#   guest/mkimage.sh check  MKFS_EROFS
#   guest/mkimage.sh rootfs MKFS_EROFS ALPINE_TARBALL OUT
#   guest/mkimage.sh disk   MKE2FS OUT [SIZE]
#
# `guest/build.sh` calls this, and a release carries a copy of it. So an
# install from a release, such as the Homebrew formula, makes these images
# with the same options as a build from source does, and the release itself
# holds no part of Alpine. The script reads nothing else from this
# repository, and the caller names the tools because they are not always on
# PATH.

set -euo pipefail

# mkfs.erofs defaults to the build host's page size, which is 16K on Apple
# Silicon. The guest kernel uses 4K pages and cannot mount a larger block, so
# the block size is pinned and an image built anywhere boots anywhere.
EROFS_BLOCK_SIZE=4096
# The size of a sandbox's disk. It is sparse, so this is a ceiling, not a
# cost: an empty one takes a few megabytes on the host.
SANDBOX_SIZE=8G

die() {
    echo "mkimage.sh: $*" >&2
    exit 1
}

usage() {
    sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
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
        "$mke2fs" -q -F -t ext4 -m 0 -L enclo-upper \
            -E root_owner=0:0,lazy_itable_init=1,lazy_journal_init=1 \
            "$out.tmp" "$size"
        mv "$out.tmp" "$out"
        ;;
    *)
        usage
        ;;
esac
