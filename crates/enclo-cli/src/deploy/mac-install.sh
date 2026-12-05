# Installs the release `enclo deploy` sent to a Mac, for the user it logged
# in as, the way install.sh does: no sudo, the release under
# ~/.local/lib/enclo/<version>, and ~/.local/bin/enclo linked to it. Then it
# authorizes the key that can only reach the daemon, and runs `enclo
# doctor`.
#
# enclo deploy fills in the values below.
set -eu
TARBALL=@TARBALL@
SHA256=@SHA256@
VERSION=@VERSION@
NAME=@NAME@
PUBKEY=@PUBKEY@
say() { echo "    $*"; }

got=$(shasum -a 256 "$TARBALL" | cut -d' ' -f1)
if [ "$got" != "$SHA256" ]; then
    rm -f "$TARBALL"
    echo "the release arrived as $got, not $SHA256" >&2
    exit 1
fi

prefix=$HOME/.local
root=$prefix/lib/enclo
link=$prefix/bin/enclo
mkdir -p "$root" "$prefix/bin"
# Whether deploy will be why the home is there, for --purge. Said only once
# everything below has worked.
home_was_there=no
[ -e "$HOME/.enclo" ] && home_was_there=yes
# Whether this version is deploy's to remove: not when another installer
# put it here first.
ours=yes
[ -d "$root/$VERSION" ] && [ ! -e "$root/.deploy-$VERSION" ] && ours=no

stage=$root/.$VERSION.$$
rm -rf "$stage"
mkdir -p "$stage"
tar -xzf "$TARBALL" -C "$stage"
rm -f "$TARBALL"
tree=$(echo "$stage"/enclo-*)
[ -x "$tree/bin/enclo" ] || { echo "the release has no bin/enclo" >&2; exit 1; }
if [ -d "$root/$VERSION" ]; then rm -rf "$root/$VERSION.old" && mv "$root/$VERSION" "$root/$VERSION.old"; fi
mv "$tree" "$root/$VERSION"
rm -rf "$stage" "$root/$VERSION.old"
# Which versions deploy put here, for --remove. Beside the releases, not in
# them, whose every file the signed manifest names. A version another
# installer put here first stays its own: --remove leaves it.
if [ "$ours" = yes ]; then
    touch "$root/.deploy-$VERSION"
else
    say "enclo $VERSION was installed here before, so --remove will leave it"
fi
ln -sfn "$root/$VERSION/bin/enclo" "$link"
say "installed enclo $VERSION in $root/$VERSION, as $link"

if [ -n "$PUBKEY" ]; then
    mkdir -p "$HOME/.ssh"
    chmod 700 "$HOME/.ssh"
    keys=$HOME/.ssh/authorized_keys
    touch "$keys"
    grep -v " enclo-deploy:$NAME\$" "$keys" > "$keys.enclo" || true
    # The link, so a later install of another version keeps the key working.
    quoted=$(printf "'%s'" "$(printf '%s' "$link" | sed "s/'/'\\\\''/g")")
    printf 'restrict,command="%s dial-stdio" %s\n' "$quoted" "$PUBKEY" >> "$keys.enclo"
    chmod 600 "$keys.enclo"
    mv "$keys.enclo" "$keys"
    say "authorized a key for $(id -un) that can only reach the daemon"
fi

if ! "$link" doctor > "$root/.doctor.$$" 2>&1; then
    sed 's/^/    /' "$root/.doctor.$$"
    rm -f "$root/.doctor.$$"
    echo "enclo doctor failed on the host" >&2
    exit 1
fi
sed 's/^/    doctor: /' "$root/.doctor.$$"
rm -f "$root/.doctor.$$"
if [ "$home_was_there" = no ] && [ -e "$HOME/.enclo" ]; then
    touch "$root/.deploy-made-home"
fi
