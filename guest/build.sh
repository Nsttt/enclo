#!/usr/bin/env bash
# Builds the guest disk images:
#
#   out/system.erofs            the agent, and the mount points its boot needs
#   out/rootfs.erofs            Alpine, straight from the minirootfs tarball
#   out/upper-template.ext4     an empty, pre-formatted writable disk for the
#                               milestone 0 spike
#   out/sandbox-template.ext4   the same, larger, for the sandboxes of the
#                               `enclo` command
#
# Needs cargo, curl, mkfs.erofs (erofs-utils 1.7 or newer) and mke2fs
# (e2fsprogs). Runs
# without root on macOS and Linux. The guest architecture is the host's.

set -euo pipefail

ALPINE_VERSION=3.24.4
ALPINE_SHA256_aarch64=4b14c18f7e90a063b61462ea1462a5732c154bf6adad594974fe6487cd98a8de
ALPINE_SHA256_x86_64=cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012

# Size of the writable disk. It is sparse, so this is a ceiling, not a cost.
UPPER_SIZE=1G
# A sandbox keeps what an agent installs and builds, so it gets more room.
# Still sparse: an empty one takes a few megabytes on the host.
SANDBOX_SIZE=8G

# mkfs.erofs defaults to the build host's page size, which is 16K on Apple
# Silicon. The guest kernel uses 4K pages and cannot mount a larger block, so
# the block size is pinned and an image built anywhere boots anywhere.
EROFS_BLOCK_SIZE=4096

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")
out=$here/out
cache=$out/cache

die() {
    echo "guest/build.sh: $*" >&2
    exit 1
}

case "$(uname -m)" in
    arm64 | aarch64) arch=aarch64 ;;
    x86_64 | amd64) arch=x86_64 ;;
    *) die "unsupported host architecture $(uname -m)" ;;
esac
target=$arch-unknown-linux-musl

# Homebrew keeps e2fsprogs out of PATH, and a different mke2fs may be in it.
mke2fs=
for candidate in /opt/homebrew/opt/e2fsprogs/sbin/mke2fs /usr/local/opt/e2fsprogs/sbin/mke2fs; do
    if [ -x "$candidate" ]; then
        mke2fs=$candidate
        break
    fi
done
if [ -z "$mke2fs" ]; then
    mke2fs=$(PATH="$PATH:/usr/sbin:/sbin" command -v mke2fs) || die "mke2fs not found, install e2fsprogs"
fi
# Some distributions install mkfs.erofs in an sbin directory and keep those
# out of a regular user's PATH.
mkfs_erofs=$(PATH="$PATH:/usr/sbin:/sbin" command -v mkfs.erofs) ||
    die "mkfs.erofs not found, install erofs-utils"
# The block size option and tar mode both arrived in erofs-utils 1.7. Older
# releases print their help to stderr, and some exit non-zero after it.
erofs_help=$("$mkfs_erofs" --help 2>&1 || true)
case $erofs_help in
    *--tar*) ;;
    *) die "$mkfs_erofs is too old, erofs-utils 1.7 or newer is needed. The README says how to build one" ;;
esac
# A mkfs.erofs built without zlib has tar mode and cannot read a .tar.gz. Its
# help then lists neither spelling of the option.
case $erofs_help in
    *gzip*) ;;
    *) die "$mkfs_erofs was built without zlib and cannot read a .tar.gz. Rebuild erofs-utils with the zlib headers installed" ;;
esac
command -v curl >/dev/null || die "curl not found"

sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

mkdir -p "$out" "$cache"

echo "==> agent ($target)"
rustup target list --installed 2>/dev/null | grep -qx "$target" ||
    die "Rust target missing, run: rustup target add $target"
(cd "$repo" && cargo build --release -p enclo-agent --target "$target")
agent=$repo/target/$target/release/enclo-agent

echo "==> system.erofs"
# libkrun's init mounts /dev, /proc and /sys on this image before it runs the
# agent, and the agent mounts a tmpfs on /run. The image is read-only, so all
# four directories have to exist in it.
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
chmod 0755 "$staging"
mkdir -m 0755 "$staging/dev" "$staging/proc" "$staging/sys" "$staging/run"
install -m 0755 "$agent" "$staging/enclo-agent"
# Fixed timestamp, UUID and modes, root ownership whoever runs this, and no
# extended attributes, which is where a host with SELinux would leave its
# labels. The same agent then produces the same image on any host.
"$mkfs_erofs" --quiet -b "$EROFS_BLOCK_SIZE" --all-root -T 0 -x-1 \
    -U 00000000-0000-0000-0000-000000000001 "$out/system.erofs.tmp" "$staging"
mv "$out/system.erofs.tmp" "$out/system.erofs"

echo "==> rootfs.erofs (Alpine $ALPINE_VERSION $arch)"
tarball=alpine-minirootfs-$ALPINE_VERSION-$arch.tar.gz
expected_var=ALPINE_SHA256_$arch
expected=${!expected_var}
if [ ! -f "$cache/$tarball" ] || [ "$(sha256 "$cache/$tarball")" != "$expected" ]; then
    curl -fsSL -o "$cache/$tarball.tmp" \
        "https://dl-cdn.alpinelinux.org/alpine/v${ALPINE_VERSION%.*}/releases/$arch/$tarball"
    actual=$(sha256 "$cache/$tarball.tmp")
    [ "$actual" = "$expected" ] || die "$tarball has sha256 $actual, expected $expected"
    mv "$cache/$tarball.tmp" "$cache/$tarball"
fi
# Tar mode reads the archive directly, so ownership, modes and device nodes
# come from the tar headers and nothing is unpacked on the host. The guest
# kernel has LZ4 only, so that is the one compressor we can use. `--gzip` is
# the spelling every release with tar mode accepts. Newer ones also call it
# `--ungzip`.
"$mkfs_erofs" --quiet -b "$EROFS_BLOCK_SIZE" -zlz4hc --tar=f --gzip -T 0 \
    -U 00000000-0000-0000-0000-000000000002 "$out/rootfs.erofs.tmp" "$cache/$tarball"
mv "$out/rootfs.erofs.tmp" "$out/rootfs.erofs"

# Makes an empty ext4 image of a given size. Both writable disks are built
# with the same options, so a sandbox's disk differs from the spike's only in
# how large it may grow.
make_ext4() {
    local name=$1 size=$2
    echo "==> $name ($size, sparse)"
    rm -f "$out/$name.tmp"
    # root_owner: the filesystem root would otherwise belong to the user
    # running this script. The lazy options keep mkfs from writing the whole
    # inode table.
    "$mke2fs" -q -F -t ext4 -m 0 -L enclo-upper \
        -E root_owner=0:0,lazy_itable_init=1,lazy_journal_init=1 \
        "$out/$name.tmp" "$size"
    mv "$out/$name.tmp" "$out/$name"
}
make_ext4 upper-template.ext4 "$UPPER_SIZE"
make_ext4 sandbox-template.ext4 "$SANDBOX_SIZE"

echo "==> done"
ls -lh "$out/system.erofs" "$out/rootfs.erofs" "$out/upper-template.ext4" \
    "$out/sandbox-template.ext4"
