#!/usr/bin/env bash
# Builds the two guest images that hold none of enclo's own code: the Wolfi
# root image and an empty writable disk.
#
#   guest/mkimage.sh check  MKFS_EROFS
#   guest/mkimage.sh lock
#   guest/mkimage.sh wolfi  TARBALL
#   guest/mkimage.sh rootfs MKFS_EROFS TARBALL OUT
#   guest/mkimage.sh disk   MKE2FS OUT [SIZE]
#
# The root image is Wolfi, built with apko from the packages wolfi.yaml
# lists, at the versions wolfi.lock pins, with the tools extras.lock pins
# and the files in guest/rootfs on top. `lock` resolves wolfi.yaml again
# and rewrites wolfi.lock: run it after editing wolfi.yaml, or to take
# Wolfi's newer packages. `wolfi` makes TARBALL, an uncompressed root
# filesystem tar for this machine's architecture, unless the one there was
# built from the same recipe. `rootfs` turns that tarball into the root
# image.
#
# `guest/build.sh` calls this. A release carries the images it built, so
# installing one downloads nothing and needs neither apko nor Wolfi's
# server. The caller names mkfs.erofs and mke2fs because they are not
# always on PATH.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
CONFIG=$here/wolfi.yaml
LOCK=$here/wolfi.lock
EXTRAS=$here/extras.lock
OVERLAY=$here/rootfs

# mkfs.erofs defaults to the build host's page size, which is 16K on Apple
# Silicon. The guest kernel uses 4K pages and cannot mount a larger block, so
# the block size is pinned and an image built anywhere boots anywhere.
EROFS_BLOCK_SIZE=4096
# The size of a sandbox's disk. It is sparse, so this is a ceiling, not a
# cost: an empty one takes about 5.5 MB on the host.
SANDBOX_SIZE=64G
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

# The block size option and tar mode arrived in erofs-utils 1.7, and 1.7.1
# writes a root image the guest kernel cannot read all of: see
# scripts/install-erofs-utils.sh. 1.9.4 is the release checked to work.
check_erofs() {
    local mkfs_erofs=$1 version major minor
    [ -x "$mkfs_erofs" ] || die "$mkfs_erofs is not an executable file"
    # "mkfs.erofs (erofs-utils) 1.9.4", and older releases print it to
    # stderr.
    version=$("$mkfs_erofs" -V 2>&1 | sed -n 's/.*erofs-utils) \([0-9][0-9]*\)\.\([0-9][0-9]*\).*/\1 \2/p' | head -n 1)
    read -r major minor <<<"$version" || true
    if [ -z "${major:-}" ] || [ "$major" -lt 1 ] || { [ "$major" -eq 1 ] && [ "$minor" -lt 9 ]; }; then
        die "$mkfs_erofs is erofs-utils ${major:-?}.${minor:-?}, and 1.9 or newer is needed. scripts/install-erofs-utils.sh builds one"
    fi
}

# Reads back an image with the fsck.erofs beside `mkfs.erofs`, so an image
# the guest kernel would refuse fails the build instead.
fsck_erofs() {
    local mkfs_erofs=$1 image=$2 fsck
    fsck=$(dirname "$mkfs_erofs")/fsck.erofs
    [ -x "$fsck" ] || fsck=$(PATH="$PATH:/usr/sbin:/sbin" command -v fsck.erofs) ||
        die "fsck.erofs not found beside $mkfs_erofs"
    "$fsck" "$image" >/dev/null || die "fsck.erofs finds $image broken. Was it built with erofs-utils 1.9 or newer?"
}

need_apko() {
    command -v apko >/dev/null ||
        die "apko not found. On macOS: brew install apko. docs/building.md has Linux"
}

# What a tarball is built from: both locks and every file of the overlay,
# with its mode. A tarball whose recipe matches is not built again.
recipe() {
    cat "$LOCK" "$EXTRAS"
    (cd "$OVERLAY" && find . -type f | LC_ALL=C sort | while read -r file; do
        printf '%s %s %s\n' "$file" "$(sha256 "$file")" "$( [ -x "$file" ] && echo x || echo -)"
    done)
}

# Appends the overlay and the extras to the tar the apko build made. Each
# entry belongs to root, has a fixed time, and comes after what apko wrote,
# so mkfs.erofs keeps it over a file of the same name.
append_overlay() {
    local tarball=$1 arch=$2 cache=$3 staging owner
    staging=$(mktemp -d)
    # A subshell's EXIT trap, so the caller's own stays.
    (
        trap 'rm -rf "$staging"' EXIT
        (cd "$OVERLAY" && tar -cf - .) | (cd "$staging" && tar -xf -)
        # git keeps only whether a file is executable, and sudo refuses a
        # rule anyone but root can write.
        chmod 0440 "$staging"/etc/sudoers.d/*
        "$here/extras.sh" stage "$arch" "$cache" "$staging"
        # Directories here replace the image's own entries for them, such as
        # /etc and /usr/local/bin, so they get the image's mode.
        find "$staging" -type d -exec chmod 0755 {} +
        TZ=UTC find "$staging" -exec touch -h -t 197001010000 {} +
        if tar --version 2>/dev/null | grep -q 'GNU tar'; then
            owner=(--owner=0 --group=0 --numeric-owner)
        else
            owner=(--uid 0 --gid 0 --uname root --gname root)
        fi
        # COPYFILE_DISABLE keeps macOS's tar from adding ._ files.
        # shellcheck disable=SC2046
        COPYFILE_DISABLE=1 tar -rf "$tarball" "${owner[@]}" -C "$staging" \
            $(cd "$staging" && ls -A)
    )
}

# The guest architecture is the host's: Wolfi's name for it.
host_arch() {
    case "$(uname -m)" in
        arm64 | aarch64) echo aarch64 ;;
        x86_64 | amd64) echo x86_64 ;;
        *) die "unsupported host architecture $(uname -m)" ;;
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
    lock)
        [ $# -eq 0 ] || usage
        need_apko
        command -v jq >/dev/null || die "jq not found"
        work=$(mktemp -d)
        trap 'rm -rf "$work"' EXIT
        apko lock "$CONFIG" --output "$work/lock.json" >&2
        {
            echo "# guest/mkimage.sh lock wrote this from guest/wolfi.yaml. Do not edit it."
            echo "# wolfi.yaml $(sha256 "$CONFIG")"
            jq -r '.contents.packages[] | "\(.architecture) \(.name)=\(.version)"' \
                "$work/lock.json" | LC_ALL=C sort
        } >"$LOCK.tmp"
        mv "$LOCK.tmp" "$LOCK"
        echo "==> $(grep -vc '^#' "$LOCK") packages pinned in $LOCK"
        ;;
    wolfi)
        [ $# -eq 1 ] || usage
        tarball=$1
        [ -f "$LOCK" ] || die "$LOCK is missing. Run guest/mkimage.sh lock"
        # A lock made from another wolfi.yaml would leave out what was added
        # to it, or keep what was taken out.
        [ "$(sed -n 's/^# wolfi\.yaml //p' "$LOCK")" = "$(sha256 "$CONFIG")" ] ||
            die "wolfi.yaml changed after wolfi.lock was made. Run guest/mkimage.sh lock"
        [ -f "$EXTRAS" ] || die "$EXTRAS is missing. Run guest/extras.sh lock"
        if [ -f "$tarball" ] && [ "$(recipe)" = "$(cat "$tarball.recipe" 2>/dev/null)" ]; then
            exit 0
        fi
        need_apko
        arch=$(host_arch)
        pins=()
        while read -r pin_arch pin; do
            [ "$pin_arch" = "$arch" ] && pins+=(-p "$pin")
        done < <(grep -v '^#' "$LOCK")
        [ ${#pins[@]} -gt 0 ] || die "$LOCK pins nothing for $arch"
        echo "==> Wolfi $arch, $((${#pins[@]} / 2)) packages from packages.wolfi.dev"
        rm -f "$tarball.tmp" "$tarball.lock" "$tarball.recipe"
        # Each locked package is asked for at its exact version, so the
        # solver can only pick what the lock says. apko checks every
        # package's signature against Wolfi's key. Its output is a plain
        # tar, whatever the name says.
        apko build-minirootfs --log-level error --build-arch "$arch" \
            --build-date 1970-01-01T00:00:00Z "${pins[@]}" "$CONFIG" "$tarball.tmp" ||
            die "apko could not build the Wolfi root filesystem"
        echo "==> the overlay and the tools Wolfi does not package"
        append_overlay "$tarball.tmp" "$arch" "$(dirname "$tarball")/extras"
        mv "$tarball.tmp" "$tarball"
        recipe >"$tarball.recipe"
        ;;
    rootfs)
        [ $# -eq 3 ] || usage
        mkfs_erofs=$1 tarball=$2 out=$3
        check_erofs "$mkfs_erofs"
        [ -f "$tarball" ] || die "$tarball is missing"
        # Tar mode reads the archive directly, so ownership, modes and device
        # nodes come from the tar headers and nothing is unpacked on the
        # host. The guest kernel has LZ4 only, so that is the one compressor
        # we can use. The fixed timestamp and UUID make the same tarball
        # give the same image on any host.
        rm -f "$out.tmp"
        "$mkfs_erofs" --quiet -b "$EROFS_BLOCK_SIZE" -zlz4hc --tar=f -T 0 \
            -U 00000000-0000-0000-0000-000000000002 "$out.tmp" "$tarball"
        fsck_erofs "$mkfs_erofs" "$out.tmp"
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
    *)
        usage
        ;;
esac
