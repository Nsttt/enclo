#!/usr/bin/env bash
# Builds the guest disk images:
#
#   out/system.erofs            the agent, and the mount points its boot needs
#   out/rootfs.erofs            Wolfi, the packages guest/wolfi.yaml lists at
#                               the versions guest/wolfi.lock pins, with the
#                               tools guest/extras.lock pins and the files of
#                               guest/rootfs on top. About 4 GB
#   out/upper-template.ext4     an empty, pre-formatted writable disk for the
#                               milestone 0 spike
#   out/sandbox-template.ext4   the same, larger, for the sandboxes of the
#                               `enclo` command
#
# Needs cargo, apko, curl, unzip, mkfs.erofs (erofs-utils 1.7 or newer) and
# mke2fs (e2fsprogs), and about 13 GB free in guest/out. Runs
# without root on macOS and Linux. The guest architecture is the host's.

set -euo pipefail

# Size of the milestone 0 spike's writable disk. It is sparse, so this is a
# ceiling, not a cost. A sandbox keeps what an agent installs and builds, so
# its disk gets more room: guest/mkimage.sh has that size.
UPPER_SIZE=1G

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
# Too old, or built without zlib: say so now, before the agent is compiled.
"$here/mkimage.sh" check "$mkfs_erofs"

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

echo "==> rootfs.erofs"
# The packages and their versions are pinned in wolfi.lock. The tarball is
# kept, and built again only when the lock changes.
tarball=$cache/wolfi-rootfs-$arch.tar
"$here/mkimage.sh" wolfi "$tarball"
"$here/mkimage.sh" rootfs "$mkfs_erofs" "$tarball" "$out/rootfs.erofs"

# Both writable disks are built with the same options, so a sandbox's disk
# differs from the spike's only in how large it may grow.
echo "==> upper-template.ext4 ($UPPER_SIZE, sparse)"
"$here/mkimage.sh" disk "$mke2fs" "$out/upper-template.ext4" "$UPPER_SIZE"
echo "==> sandbox-template.ext4 (sparse)"
"$here/mkimage.sh" disk "$mke2fs" "$out/sandbox-template.ext4"

echo "==> done"
ls -lh "$out/system.erofs" "$out/rootfs.erofs" "$out/upper-template.ext4" \
    "$out/sandbox-template.ext4"
