#!/usr/bin/env bash
# Smoke test of `enclo-shim serve` on a real VM, before anything else uses
# it.
#
# Builds a sandbox directory by hand, the way the `enclo` command will: a
# copy of the disk template, a lock file and a spec with a serve table.
# Then it starts the supervisor in the background and drives it with
# `enclo-shim ctl`: commands side by side, a background process that
# outlives its command, a timeout, a kill, a 50 MB stream, a freeze, and
# each of the ways a VM ends. After each end it looks at the disk.
#
# Needs `make guest shim` first, which `make e2e` does. Everything is under
# one temporary directory, and every process this script starts has that
# directory in its command line, so the trap can find them all and the last
# check can say that none is left.
#
# Prints one ok or FAIL line per check, and ends with PASS or FAIL.

set -uo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
shim=$repo/target/release/enclo-shim
images=$repo/guest/out
for need in "$shim" "$images/system.erofs" "$images/rootfs.erofs" "$images/sandbox-template.ext4"; do
    if [ ! -e "$need" ]; then
        echo "FAIL: $need is missing. Run \`make guest shim\` first"
        exit 1
    fi
done

tmp=$(mktemp -d /tmp/enclo-smoke.XXXXXX)
sb=$tmp/sb_smoke01
run=$sb/run

cleanup() {
    pkill -KILL -f "$tmp/" 2>/dev/null
    if [ "${ENCLO_E2E_KEEP:-0}" = 1 ]; then
        echo "kept $tmp"
    else
        rm -rf "$tmp"
    fi
}
trap cleanup EXIT

failures=0
ok() {
    echo "  ok    $1"
}
bad() {
    echo "  FAIL  $1"
    if [ $# -gt 1 ]; then
        echo "        $2" | head -5
    fi
    failures=$((failures + 1))
}
check() {
    local what=$1
    shift
    if "$@"; then ok "$what"; else bad "$what"; fi
}
same() {
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "wanted [$3], got [$2]"; fi
}
holds() {
    if printf '%s' "$2" | grep -Eq -- "$3"; then ok "$1"; else bad "$1" "no /$3/ in: $2"; fi
}

e2fsck=
for candidate in /opt/homebrew/opt/e2fsprogs/sbin/e2fsck /usr/local/opt/e2fsprogs/sbin/e2fsck \
    /sbin/e2fsck /usr/sbin/e2fsck; do
    if [ -x "$candidate" ]; then
        e2fsck=$candidate
        break
    fi
done
dumpe2fs=${e2fsck:+${e2fsck%/*}/dumpe2fs}
[ -x "$dumpe2fs" ] || dumpe2fs=
# unmounted <image>: the superblock says the ext4 was unmounted, or made
# read-only, by the guest that had it last. See e2e-cli.sh.
unmounted() {
    local features
    features=$("$dumpe2fs" -h "$1" 2>/dev/null | grep '^Filesystem features:') || return 1
    case $features in
        *needs_recovery*) return 1 ;;
    esac
}
fsck_clean() {
    "$e2fsck" -fn "$1" >/dev/null 2>&1
}
disk_is_clean() {
    if [ -n "$e2fsck" ]; then
        check "$1: e2fsck finds the disk clean" fsck_clean "$sb/disk.ext4"
    fi
    if [ -n "$dumpe2fs" ]; then
        check "$1: and the guest unmounted it" unmounted "$sb/disk.ext4"
    fi
}

now_ms() {
    python3 -I -c 'import time; print(int(time.time() * 1000))'
}
# field <json> <key>...: one value out of a JSON line.
field() {
    python3 -I -c '
import json, sys
value = json.loads(sys.argv[1])
for key in sys.argv[2:]:
    value = value[int(key)] if isinstance(value, list) else value.get(key)
print(json.dumps(value) if isinstance(value, (dict, list)) else ("null" if value is None else value))
' "$@"
}
# Whether the sandbox's lock can be taken, which is whether no process of
# its VM is left.
lock_free() {
    python3 -I -c '
import fcntl, sys
with open(sys.argv[1], "r+") as f:
    fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
' "$sb/lock" 2>/dev/null
}
alive() {
    kill -0 "$1" 2>/dev/null
}
# gone_within <seconds> <pattern>: waits until no process matches.
gone_within() {
    local tenths=0
    while pgrep -f "$2" >/dev/null && [ "$tenths" -lt $(($1 * 10)) ]; do
        sleep 0.1
        tenths=$((tenths + 1))
    done
    took=$((tenths / 10)).$((tenths % 10))
    ! pgrep -f "$2" >/dev/null
}
ctl() {
    "$shim" ctl "$run" "$@"
}

# The permission bits of a file, in octal. On Linux `stat -f` prints the
# file system and succeeds, so it cannot be tried first with `stat -c` as
# the fallback.
mode_of() {
    if [ "$(uname -s)" = Darwin ]; then
        stat -f %Lp "$1"
    else
        stat -c %a "$1"
    fi
}
# spec <idle seconds>: the boot spec, written before each boot as the CLI
# will write it.
spec() {
    mkdir -p "$run" "$sb/execs"
    cat >"$run/spec.json" <<SPEC
{
  "vcpus": 2,
  "memory_mib": ${ENCLO_MEMORY_MIB:-1024},
  "system_image": "$images/system.erofs",
  "root_image": "$images/rootfs.erofs",
  "writable_disk": "$sb/disk.ext4",
  "run_dir": "$run",
  "hostname": "smoke",
  "network": {
    "address": "10.60.0.2", "prefix_len": 24, "gateway": "10.60.0.1",
    "dns_upstream": ["1.1.1.1", "9.9.9.9"]
  },
  "serve": {
    "sandbox": "sb_smoke01",
    "execs_dir": "$sb/execs",
    "lock_file": "$sb/lock",
    "used_file": "$sb/used",
    "idle_timeout_secs": $1
  }
}
SPEC
}
# Starts the supervisor in the background, as the CLI will: its own
# session, stdin from /dev/null, its output appended to shim.log. With
# `locked`, the lock is taken first and handed over with --lock-fd.
boot() {
    if [ "${1:-}" = locked ]; then
        python3 -I -c '
import fcntl, os, subprocess, sys
shim, lock, spec, log = sys.argv[1:]
fd = os.open(lock, os.O_RDWR)
fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
with open(log, "ab") as out:
    child = subprocess.Popen([shim, "serve", "--lock-fd", str(fd), spec], cwd="/",
        stdin=subprocess.DEVNULL, stdout=out, stderr=out, pass_fds=(fd,),
        start_new_session=True)
print(child.pid)
' "$shim" "$sb/lock" "$run/spec.json" "$run/shim.log" >"$tmp/serve.pid"
        server=$(cat "$tmp/serve.pid")
    else
        (cd / && exec "$shim" serve "$run/spec.json" </dev/null >>"$run/shim.log" 2>&1) &
        server=$!
    fi
    local waited=0
    while [ "$waited" -lt 300 ]; do
        if [ "$(field "$(ctl status 2>/dev/null || echo '{}')" state)" = running ]; then
            return 0
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    return 1
}
vm_processes="enclo-shim (serve|vm) .*$run/spec.json"

echo "==> a sandbox made by hand in $sb"
mkdir -p "$sb"
cp -c "$images/sandbox-template.ext4" "$sb/disk.ext4" 2>/dev/null ||
    cp "$images/sandbox-template.ext4" "$sb/disk.ext4"
: >"$sb/lock"
spec 900

echo "==> boot, and commands side by side"
check "the supervisor boots the VM and says it is running" boot locked
status=$(ctl status)
same "status names the sandbox" "$(field "$status" sandbox)" sb_smoke01
holds "and the VM process" "$(field "$status" vm_pid)" '^[0-9]+$'
check "vm.json is there while the VM is up" test -f "$run/vm.json"
check "the lock is held" test "$(lock_free && echo free)" != free
same "ctl.sock is the owner's alone" "$(mode_of "$run/ctl.sock")" 600

out=$(ctl exec --timeout 20 -- sh -c 'nohup sleep 300 >/dev/null 2>&1 & echo started')
event=$(printf '%s\n' "$out" | tail -1)
same "an exec that leaves a background process returns" "$(field "$event" result exit_code)" 0
first=$(field "$(printf '%s\n' "$out" | head -1)" exec)
same "and reports the boot on the first exec of the VM's life" \
    "$(field "$(printf '%s\n' "$out" | head -1)" boot_ms | grep -c '^[0-9.]*$')" 1
same "its output is in its directory" "$(cat "$sb/execs/$first/stdout")" started
out=$(ctl exec -- pgrep -x sleep)
same "a second exec finds the process the first one left" "$(field "$(printf '%s\n' "$out" | tail -1)" result exit_code)" 0

ctl exec --timeout 20 -- sh -c 'sleep 3; echo slow' >"$tmp/slow.out" &
slow=$!
sleep 0.5
before=$(now_ms)
out=$(ctl exec -- echo quick)
after=$(now_ms)
check "a second exec runs while the first one does" alive "$slow"
same "and finishes first, with its own output" "$(cat "$sb/execs/$(field "$(printf '%s\n' "$out" | head -1)" exec)/stdout")" quick
check "within a second: it took $((after - before)) ms" test $((after - before)) -lt 1000
wait "$slow"
holds "the first one finishes too" "$(tail -1 "$tmp/slow.out")" '"exit_code":0'

echo "==> a timeout and a kill end their own command only"
out=$(ctl exec --timeout 2 -- sh -c 'echo before; sleep 60')
n=$(field "$(printf '%s\n' "$out" | head -1)" exec)
same "a 2 s timeout gives 124" "$(field "$(printf '%s\n' "$out" | tail -1)" result exit_code)" 124
holds "and says so in result.json" "$(tr -d ' \n' <"$sb/execs/$n/result.json")" '"exit_code":124.*"ended_by":"timeout"'
same "the VM is still up after it" "$(field "$(ctl status)" state)" running

ctl exec --timeout 60 -- sleep 50 >"$tmp/victim.out" &
victim=$!
ctl exec --timeout 60 -- sh -c 'sleep 2; echo bystander' >"$tmp/bystander.out" &
bystander=$!
sleep 0.5
execs=$(field "$(ctl status)" execs)
target=$(python3 -I -c 'import json,sys; print([e["exec"] for e in json.loads(sys.argv[1]) if e["argv"][0] == "sleep"][0])' "$execs")
out=$(ctl kill "$target")
same "kill ends the command it names" "$(field "$out" ended)" "[$target]"
wait "$victim"
holds "which is recorded as killed" "$(tail -1 "$tmp/victim.out")" '"ended_by":"kill"'
wait "$bystander"
holds "and the other command runs to its end" "$(tail -1 "$tmp/bystander.out")" '"exit_code":0'

echo "==> 50 MB through a stream"
head -c 50000000 /dev/urandom >"$tmp/stream.in"
stream_start=$(now_ms)
ctl stream --timeout 120 -- cat <"$tmp/stream.in" >"$tmp/stream.out" 2>"$tmp/stream.err" &
streaming=$!
sleep 0.3
before=$(now_ms)
ctl exec -- echo meanwhile >/dev/null
after=$(now_ms)
check "an exec answers within a second while the stream runs: $((after - before)) ms" \
    test $((after - before)) -lt 1000
wait "$streaming"
streamed=$?
same "the stream ends with its command's status, after $(($(now_ms) - stream_start)) ms" "$streamed" 0
same "and every byte came back as it went in" \
    "$(shasum -a 256 <"$tmp/stream.out" | cut -c1-64)" "$(shasum -a 256 <"$tmp/stream.in" | cut -c1-64)"

# The client shuts its sending side after the end of stdin and goes on
# reading. The command still has work to do after its last byte of input.
printf 'last words\n' | ctl stream --timeout 30 -- sh -c 'cat; sleep 1; echo done' \
    >"$tmp/half.out" 2>"$tmp/half.err"
halfway=$?
same "a stream whose client shut its sending side runs to its end" "$halfway" 0
same "and every line after the input still comes back" "$(cat "$tmp/half.out")" "last words
done"
holds "with no kill in its record" "$(tail -1 "$tmp/half.err")" '"ended_by":null'

echo "==> a tree through the tar helpers"
# Made by the host's own tar and read back by it, so the helpers speak
# tar and not only each other.
mkdir -p "$tmp/tree/sub/empty"
printf 'one\n' >"$tmp/tree/a"
head -c 300000 /dev/urandom >"$tmp/tree/sub/b"
chmod 755 "$tmp/tree/a"
COPYFILE_DISABLE=1 tar -cf "$tmp/tree.tar" -C "$tmp/tree" a sub
ctl stream --helper tar-in --timeout 60 -- /home/user/tree <"$tmp/tree.tar" >/dev/null 2>"$tmp/tarin.err"
same "tar-in takes the host's archive" "$?" 0
ctl stream --helper tar-out --timeout 60 -- /home/user/tree </dev/null >"$tmp/tree.out.tar" 2>"$tmp/tarout.err"
same "tar-out sends it back" "$?" 0
mkdir -p "$tmp/tree.back"
tar -xf "$tmp/tree.out.tar" -C "$tmp/tree.back"
same "and the host's tar reads the same tree out of it" \
    "$(diff -r "$tmp/tree" "$tmp/tree.back" >/dev/null && echo same)" same
same "with its modes" "$(mode_of "$tmp/tree.back/a")" 755
ctl stream --helper tar-out --timeout 60 -- /home/user/nothing-here </dev/null >/dev/null 2>"$tmp/tarout.err"
same "tar-out of a path that is not there exits 66" "$?" 66

echo "==> a request's timeout is checked"
for timeout in 0 86401 18446744073709551615; do
    out=$(ctl exec --timeout "$timeout" -- true)
    same "an exec with a timeout of $timeout s is refused as invalid" "$(field "$out" code)" invalid_argument
    out=$(ctl stream --timeout "$timeout" -- true </dev/null 2>&1)
    same "and so is a stream" "$(field "$out" code)" invalid_argument
done
same "the VM is still up after them" "$(field "$(ctl status)" state)" running

echo "==> a freeze stalls writes and lets them go on"
ctl exec --detach --timeout 60 -- sh -c \
    'i=0; while :; do i=$((i + 1)); echo $i >> /home/user/ticks; echo $i; sleep 0.1; done' >"$tmp/writer.out"
writer=$(field "$(cat "$tmp/writer.out")" exec)
sleep 1
mkfifo "$tmp/hold"
ctl freeze 20000 <"$tmp/hold" >"$tmp/freeze.out" &
freezer=$!
exec 3>"$tmp/hold"
waited=0
until grep -q '"ok":true' "$tmp/freeze.out" 2>/dev/null || [ "$waited" -ge 100 ]; do
    sleep 0.1
    waited=$((waited + 1))
done
holds "the freeze is taken" "$(cat "$tmp/freeze.out")" '"ok":true'
same "and status says frozen" "$(field "$(ctl status)" frozen)" True
sleep 0.5
frozen_at=$(wc -l <"$sb/execs/$writer/stdout")
sleep 2
same "a command that writes to the disk makes no progress while it is frozen" \
    "$(wc -l <"$sb/execs/$writer/stdout")" "$frozen_at"
exec 3>&-
wait "$freezer"
holds "closing the freeze thaws, and the freeze held" "$(tail -1 "$tmp/freeze.out")" '"held":true'
sleep 1
check "and the writes go on" test "$(wc -l <"$sb/execs/$writer/stdout")" -gt "$frozen_at"
ctl kill "$writer" >/dev/null

echo "==> shutdown"
out=$(ctl shutdown --grace 5000)
same "shutdown is clean" "$(field "$out" clean)" True
same "and not forced" "$(field "$out" forced)" False
check "the supervisor exits" gone_within 15 "$vm_processes"
last=$(tr -d ' \n' <"$run/last.json")
holds "last.json says it was stopped, cleanly" "$last" '"reason":"stop","clean":true,"forced":false'
check "the lock is free" lock_free
check "the files of a running VM are gone" test ! -e "$run/ctl.sock" -a ! -e "$run/vm.json" -a ! -e "$run/agent.sock"
disk_is_clean "after shutdown"

echo "==> SIGTERM to the supervisor"
check "it boots again" boot
n=$(field "$(ctl exec -- sh -c 'pgrep -x sleep || echo none' | head -1)" exec)
same "the background process of the last boot is gone with it" "$(cat "$sb/execs/$n/stdout")" none
kill -TERM "$server"
check "SIGTERM ends it" gone_within 15 "$vm_processes"
holds "last.json says why, and that it was clean" "$(tr -d ' \n' <"$run/last.json")" '"reason":"signal","clean":true'
check "the lock is free" lock_free
disk_is_clean "after SIGTERM"

echo "==> SIGKILL to the supervisor"
check "it boots again" boot
ctl exec --detach --timeout 300 -- sleep 200 >"$tmp/orphan.out"
orphan=$(field "$(cat "$tmp/orphan.out")" exec)
sleep 0.3
kill -KILL "$server"
wait "$server" 2>/dev/null
gone_within 35 "$vm_processes"
same "no process is left within 35 s: it took ${took}s" "$?" 0
check "the lock is free" lock_free
disk_is_clean "after SIGKILL"

echo "==> the idle timeout"
spec 3
check "it boots again" boot
holds "the command the killed supervisor left is recorded as lost" \
    "$(tr -d '\n' <"$sb/execs/$orphan/result.json")" 'its process was killed or the machine restarted'
same "and exec numbers go on from the highest" "$(field "$(ctl exec --detach -- true)" exec)" $((orphan + 1))
check "with nothing running it stops by itself" gone_within 15 "$vm_processes"
holds "last.json says it was idle" "$(tr -d ' \n' <"$run/last.json")" '"reason":"idle","clean":true'
disk_is_clean "after the idle timeout"

echo "==> the sandbox directory is deleted under the VM"
spec 900
check "it boots again" boot
rm -rf "$sb"
gone_within 10 "$tmp/sb_smoke01/"
same "the VM is gone within 10 s of its directory: it took ${took}s" "$?" 0
check "and nothing brought the directory back" test ! -e "$sb"

echo "==> nothing is left"
sleep 0.5
left=$(pgrep -fl "$tmp/")
same "no process names the temporary directory" "$left" ""

if [ "$failures" -eq 0 ]; then
    echo PASS
else
    echo "FAIL: $failures checks failed. Keep the files with ENCLO_E2E_KEEP=1"
    exit 1
fi
