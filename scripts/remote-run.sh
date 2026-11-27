#!/usr/bin/env bash
# Runs a command from this checkout on another machine, over SSH.
#
#   scripts/remote-run.sh <ssh-destination> [command...]
#
# The guest has the architecture of the host that boots it, so a second
# architecture needs a second machine. This copies the working tree as it is
# now, uncommitted changes included, runs the command there, and brings the
# run's reports back. The default command is `make m0`.
#
#   scripts/remote-run.sh kvm-box
#   scripts/remote-run.sh kvm-box make test
#   scripts/remote-run.sh kvm-box scripts/m0-bench.py boot --runs 50
#   scripts/remote-run.sh kvm-box env LIBKRUN_LIB_DIR=/opt/krun/lib64 make m0
#
# The destination is anything `ssh` accepts: a name from ~/.ssh/config, or
# user@host. It needs bash, rsync and whatever the command needs, which for
# `make m0` is what the README lists. Nothing is installed for you. The
# command runs in a login shell, and this machine's environment does not
# travel with it, so a variable the build needs goes on the command line as
# in the last example, or in the remote account's profile.
#
# Environment:
#   ENCLO_REMOTE_DIR   where the copy lives on the remote machine, relative to
#                      the remote home directory unless it starts with a
#                      slash. Default: enclo-remote/<name of this directory>
#
# The copy deletes whatever the remote directory holds that this checkout
# does not, so it only goes into a directory that is new, empty, or was
# filled by an earlier run. Build output is spared: `target` and `guest/out`
# stay on the remote machine between runs, and a second run only rebuilds
# what changed. Reports come back to guest/out/remote/<destination>/.

set -euo pipefail

usage() {
    sed -n '2,/^$/s/^# \{0,1\}//p' "$0" >&2
    exit 2
}

fail() {
    echo "remote-run: $*" >&2
    exit 2
}

# Quotes $1 so that any POSIX shell, and zsh, reads it back as one word. The
# remote account's login shell is the first to read what ssh sends.
sh_quote() {
    local q="'\\''"
    printf "'%s'" "${1//\'/$q}"
}

[ $# -ge 1 ] || usage
case $1 in
    -h | --help) usage ;;
    -*) fail "unknown option $1" ;;
esac
dest=$1
shift
[ $# -gt 0 ] || set -- make m0

repo=$(cd "$(dirname "$0")/.." && pwd)
remote_dir=${ENCLO_REMOTE_DIR:-enclo-remote/$(basename "$repo")}
case $remote_dir in
    *[!A-Za-z0-9._/-]* | '' | -*)
        fail "ENCLO_REMOTE_DIR may only hold letters, digits, and . _ / -"
        ;;
esac
case /$remote_dir/ in
    */./* | */../*) fail "ENCLO_REMOTE_DIR may not have . or .. as a component" ;;
esac
[ -n "${remote_dir//\//}" ] || fail "ENCLO_REMOTE_DIR may not be /"

command -v rsync >/dev/null || { echo "remote-run: rsync not found" >&2; exit 1; }

# One connection for the copy, the command and the reports. The socket lives
# in a private directory and goes away with it. /tmp keeps its path short:
# a socket path has room for about a hundred bytes.
control=$(mktemp -d /tmp/enclo-remote.XXXXXX)
excludes=$control/excludes
cleanup() {
    ssh -o ControlPath="$control/ssh" -O exit "$dest" 2>/dev/null || true
    rm -rf "$control"
}
trap cleanup EXIT
ssh_opts=(-o ControlMaster=auto -o ControlPath="$control/ssh" -o ControlPersist=60)

# A file this script leaves in the remote directory. Its presence is what
# says an earlier run filled the directory, so this one may delete from it.
marker=.enclo-remote-run

# What stays behind. rsync never deletes what it was told to exclude, so the
# remote machine keeps its own `target` and `guest/out`, named outright
# because git only lists ignored paths that exist here. The rest is whatever
# else git ignores in this checkout. Names arrive NUL-terminated, because git
# quotes unusual ones otherwise, and rsync's pattern characters are escaped.
{
    echo /.git
    echo "/$marker"
    echo /target
    echo /guest/out
    git -C "$repo" ls-files -z --others --ignored --exclude-standard --directory |
        tr '\0' '\n' | sed -e 's|/$||' -e 's|[][*?\\]|\\&|g' -e 's|^|/|'
} >"$excludes"

echo "==> copying $repo to $dest:$remote_dir"
claim="
mkdir -p '$remote_dir' && cd '$remote_dir' || exit 1
if [ -e $marker ] || [ -z \"\$(ls -A)\" ]; then : >$marker; else exit 3; fi
"
claimed=0
ssh "${ssh_opts[@]}" "$dest" "bash -c $(sh_quote "$claim")" || claimed=$?
case $claimed in
    0) ;;
    3)
        echo "remote-run: $dest:$remote_dir holds files this script did not put there." >&2
        echo "remote-run: the copy would delete them, so nothing was done. Name another directory" >&2
        echo "remote-run: with ENCLO_REMOTE_DIR, or empty that one." >&2
        exit 1
        ;;
    *) exit "$claimed" ;;
esac
rsync -az --delete --exclude-from="$excludes" \
    -e "ssh ${ssh_opts[*]}" "$repo/" "$dest:$remote_dir/"

# A non-interactive SSH shell skips the profile files where rustup and the
# distribution put cargo and the sbin tools on PATH, so ask for a login shell
# and add the usual places for the rest. The empty file marks the start of
# this run, so only reports written after it are brought back.
quoted=$(printf ' %q' "$@")
remote_script="
cd '$remote_dir' || exit 1
[ -f \"\$HOME/.cargo/env\" ] && . \"\$HOME/.cargo/env\"
PATH=\$PATH:/usr/local/sbin:/usr/sbin:/sbin
export PATH
mkdir -p guest/out && : >guest/out/.remote-run-start || exit 1
echo \"==> on \$(hostname): \$(uname -sm), in \$PWD\"
exec$quoted
"

# With a terminal at both ends of this script, give the remote command one
# too. Ctrl-C then reaches it. Without one, sshd only closes its pipes and a
# quiet command runs on.
tty_opt=()
if [ -t 0 ] && [ -t 1 ]; then
    tty_opt=(-tt)
fi

echo "==> running:$quoted"
status=0
ssh ${tty_opt[@]+"${tty_opt[@]}"} "${ssh_opts[@]}" "$dest" \
    "bash -lc $(sh_quote "$remote_script")" || status=$?

# Reports are small text files. Disks, images and caches stay where they are.
safe_dest=$(printf '%s' "$dest" | tr -c 'A-Za-z0-9._@-' '_')
back=$repo/guest/out/remote/$safe_dest
rm -rf "$back"
mkdir -p "$back"
reports='run/report.json run/console.log bench/run/report.json bench/run/console.log bench/spec.json bench/strace-summary.txt'
fetch="
cd '$remote_dir/guest/out' 2>/dev/null || exit 0
found=
for file in $reports; do
    [ -f \"\$file\" ] && ! [ .remote-run-start -nt \"\$file\" ] && found=\"\$found \$file\"
done
[ -n \"\$found\" ] && tar -cf - \$found
"
ssh "${ssh_opts[@]}" "$dest" "bash -c $(sh_quote "$fetch")" | tar -xf - -C "$back" 2>/dev/null || true
if [ -n "$(ls -A "$back" 2>/dev/null)" ]; then
    echo "==> reports copied to ${back#"$repo"/}"
else
    rmdir "$back" 2>/dev/null || true
fi

if [ "$status" -ne 0 ]; then
    echo "remote-run: the command exited with status $status on $dest" >&2
fi
exit "$status"
