# Takes off a Mac what `enclo deploy` put there: the versions it installed,
# the link when it points at one of them, and the key. With --purge, the
# home too, but only when deploy is why it is there.
#
# enclo deploy fills in the values below.
set -u
NAME=@NAME@
PURGE=@PURGE@
say() { echo "    $*"; }

root=$HOME/.local/lib/enclo
link=$HOME/.local/bin/enclo

if [ "$PURGE" = yes ]; then
    if [ -e "$root/.deploy-made-home" ] && [ -x "$link" ]; then
        # Stops every sandbox through the daemon, then takes the home.
        report=$root/.uninstall.$$
        if "$link" uninstall --yes > "$report" 2>&1; then failed=no; else failed=yes; fi
        sed 's/^/    /' "$report"
        rm -f "$report"
        if [ "$failed" = yes ]; then
            echo "enclo uninstall failed, and $HOME/.enclo is still there" >&2
            exit 1
        fi
        rm -f "$root/.deploy-made-home"
    elif [ -e "$root/.deploy-made-home" ]; then
        # An earlier --remove took the program that would empty it: what
        # still runs from the home goes first, its sandboxes among them.
        pkill -f "$HOME/.enclo/" 2>/dev/null
        sleep 1
        pkill -9 -f "$HOME/.enclo/" 2>/dev/null
        rm -rf "$HOME/.enclo"
        rm -f "$root/.deploy-made-home"
        say "removed $HOME/.enclo"
    elif [ -e "$HOME/.enclo" ]; then
        say "left $HOME/.enclo, which was there before enclo deploy"
    fi
fi

for marker in "$root"/.deploy-*; do
    [ -e "$marker" ] || continue
    version=${marker##*/.deploy-}
    [ "$version" = made-home ] && continue
    if [ -d "$root/$version" ]; then
        rm -rf "${root:?}/$version"
        say "removed $root/$version"
    fi
    rm -f "$marker"
done

# A link to a version that is gone: back to the newest one left, or away.
if [ -L "$link" ] && [ ! -e "$link" ]; then
    newest=$(ls "$root" 2>/dev/null | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)
    if [ -n "$newest" ] && [ -x "$root/$newest/bin/enclo" ]; then
        ln -sfn "$root/$newest/bin/enclo" "$link"
        say "pointed $link at enclo $newest, which was there before"
    else
        rm -f "$link"
        say "removed $link"
    fi
fi
rmdir "$root" 2>/dev/null || true

keys=$HOME/.ssh/authorized_keys
if [ -f "$keys" ] && grep -q " enclo-deploy:$NAME\$" "$keys"; then
    grep -v " enclo-deploy:$NAME\$" "$keys" > "$keys.enclo"
    chmod 600 "$keys.enclo"
    mv "$keys.enclo" "$keys"
    say "took the key for $NAME out of $keys"
fi
