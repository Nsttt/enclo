#!/usr/bin/env bash
# Installs the `enclo` command, the shim and the guest images under
# ENCLO_HOME, which defaults to ~/.enclo:
#
#   $ENCLO_HOME/dist/dev/enclo-shim             signed on macOS
#   $ENCLO_HOME/dist/dev/system.erofs
#   $ENCLO_HOME/dist/dev/rootfs.erofs
#   $ENCLO_HOME/dist/dev/sandbox-template.ext4
#   $ENCLO_HOME/dist/current -> dev
#   $ENCLO_HOME/bin/enclo
#
# It copies what is already built and builds nothing itself. `make install`
# builds first and then runs this. Sandboxes under $ENCLO_HOME/sandboxes are
# never touched, so installing again over a home in use is safe.

set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
out=$repo/guest/out
home=${ENCLO_HOME:-$HOME/.enclo}
# A relative ENCLO_HOME means the same directory to this script as it will
# to `enclo` only if both are run from the same place. Pin it down.
case $home in
    /*) ;;
    *) home=$PWD/$home ;;
esac
dist=$home/dist/dev

die() {
    echo "scripts/install.sh: $*" >&2
    exit 1
}

shim=$repo/target/release/enclo-shim
cli=$repo/target/release/enclo
[ -x "$shim" ] || die "$shim is missing, run: make shim"
[ -x "$cli" ] || die "$cli is missing, run: make cli"
for image in system.erofs rootfs.erofs sandbox-template.ext4; do
    [ -f "$out/$image" ] || die "$out/$image is missing, run: make guest"
done

# The home becomes the owner's only, below. So it has to be a directory of
# enclo's own: an ENCLO_HOME of ~/.local, say, would be locked up along with
# every other program's files in it. A home that is already there is taken
# only when everything in it is something enclo put there.
case $home in
    / | //) die "ENCLO_HOME is $home, which cannot be enclo's own directory. Set it to one that is, such as ~/.enclo" ;;
esac
if [ -d "$home" ]; then
    foreign=
    for entry in "$home"/* "$home"/.[!.]* "$home"/..?*; do
        [ -e "$entry" ] || [ -L "$entry" ] || continue
        case ${entry##*/} in
            dist | bin | sandboxes | current | current.tmp* | config.json | config.json.tmp* | names.lock | doctor.log | run | log | data | .DS_Store) ;;
            *) foreign="$foreign ${entry##*/}" ;;
        esac
    done
    [ -z "$foreign" ] || die "$home holds things that are not enclo's:$foreign. ENCLO_HOME must be a directory of enclo's own, since it is closed to other users. Set it to an empty or a new one"
elif [ -e "$home" ]; then
    die "$home exists and is not a directory"
fi

# Command output and disks can hold secrets, so the home is the owner's only.
mkdir -p "$home"
chmod 0700 "$home"
mkdir -p "$dist" "$home/bin"

# Every file arrives under a temporary name and is renamed into place. A
# sandbox that is running keeps the old file it has open, and macOS never
# sees a signed binary change under its feet, which it answers by killing
# the next process started from it.
put() {
    local from=$1 to=$2 mode=$3
    rm -f "$to.new"
    cp "$from" "$to.new"
    chmod "$mode" "$to.new"
    mv -f "$to.new" "$to"
}

# The template is 64 GiB of mostly holes, and the root image is about 4 GB.
# Clone them where the filesystem can, and keep the holes where it cannot,
# the way a sandbox's disk is made.
put_sparse() {
    local from=$1 to=$2
    rm -f "$to.new"
    if [ "$(uname -s)" = Darwin ]; then
        cp -c "$from" "$to.new" 2>/dev/null || cp "$from" "$to.new"
    else
        cp --reflink=auto --sparse=always "$from" "$to.new"
    fi
    chmod 0644 "$to.new"
    mv -f "$to.new" "$to"
}

echo "==> $dist"
put "$shim" "$dist/enclo-shim.unsigned" 0755
if [ "$(uname -s)" = Darwin ]; then
    # Copying keeps the signature `make shim` made, but the installed file is
    # the one that has to carry the entitlement, so sign that one.
    "$repo/scripts/sign-macos.sh" "$dist/enclo-shim.unsigned"
fi
mv -f "$dist/enclo-shim.unsigned" "$dist/enclo-shim"
put "$out/system.erofs" "$dist/system.erofs" 0644
# The root image is about 4 GB, so it is cloned too where it can be.
put_sparse "$out/rootfs.erofs" "$dist/rootfs.erofs"
put_sparse "$out/sandbox-template.ext4" "$dist/sandbox-template.ext4"
# -n: replace the link itself, not something inside the directory it names.
ln -sfn dev "$home/dist/current"

echo "==> $home/bin/enclo"
put "$cli" "$home/bin/enclo" 0755

echo "==> installed"
echo
echo "Add enclo to your PATH, for example in your shell's startup file:"
echo
echo "    export PATH=\"$home/bin:\$PATH\""
echo
echo "Then check the install with \`enclo doctor\`, and connect Claude Code and"
echo "Codex with \`enclo setup\`."
