#!/bin/sh
# Installs the enclo release this script came in:
#
#   tar -xzf enclo-<version>-linux-x86_64.tar.gz
#   ./enclo-<version>-linux-x86_64/install.sh [--prefix DIR]
#
# It copies the release to <prefix>/lib/enclo/<version>/ and links
# <prefix>/bin/enclo to it. The prefix is /usr/local for root and ~/.local
# for anyone else, so no sudo is needed. Nothing else is touched: sandboxes
# live in ~/.enclo, which `enclo` makes on first use, and the release copies
# its runtime there and checks it against its signed manifest then.
#
# Running it again with another version installs that one beside the old,
# and points the link at it. Sandboxes keep running on the copy they
# started from.
#
# To connect Claude Code and Codex afterwards: enclo setup.

set -eu

die() {
    echo "install.sh: $*" >&2
    exit 1
}

here=$(cd "$(dirname "$0")" && pwd)
[ -x "$here/bin/enclo" ] && [ -f "$here/share/enclo/files.sha256" ] ||
    die "run this from an unpacked release: $here has no bin/enclo"

if [ "$(id -u)" -eq 0 ]; then
    prefix=/usr/local
else
    prefix=$HOME/.local
fi
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) [ $# -ge 2 ] || die "--prefix needs a directory"; prefix=$2; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        -h | --help) sed -n '2,/^$/s/^# \{0,1\}//p' "$0"; exit 0 ;;
        *) die "unknown argument $1" ;;
    esac
done
case $prefix in
    /*) ;;
    *) die "the prefix must be an absolute path, got $prefix" ;;
esac

[ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ] ||
    die "this release is for Linux x86-64, and this is $(uname -sm)"
version=$(sed -n 's/^enclo //p' "$here/VERSION" | head -n 1)
[ -n "$version" ] || die "$here/VERSION does not name a version"

dest=$prefix/lib/enclo/$version
if [ "$here" != "$dest" ]; then
    mkdir -p "$prefix/lib/enclo" "$prefix/bin" || die "cannot write to $prefix. Pass --prefix with a directory you own"
    tmp=$prefix/lib/enclo/.$version.$$
    rm -rf "$tmp"
    cp -R "$here" "$tmp"
    rm -rf "$dest"
    mv "$tmp" "$dest"
fi
ln -sfn "$dest/bin/enclo" "$prefix/bin/enclo"
echo "installed enclo $version in $dest"
echo "  $prefix/bin/enclo -> $dest/bin/enclo"

case ":$PATH:" in
    *":$prefix/bin:"*) ;;
    *) echo "Add $prefix/bin to PATH, for example in ~/.profile: export PATH=\"$prefix/bin:\$PATH\"" ;;
esac

# The one thing a sandbox needs from the host that this cannot set up.
if [ ! -e /dev/kvm ]; then
    echo "This machine has no /dev/kvm, so it cannot run a sandbox: enable virtualization in the"
    echo "firmware, or nested virtualization for a VM."
elif [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
    echo "You cannot open /dev/kvm yet. Add yourself to its group and log in again:"
    echo "  sudo usermod -aG $(stat -c %G /dev/kvm) $(id -un)"
fi
echo "Check the install with: enclo doctor"
