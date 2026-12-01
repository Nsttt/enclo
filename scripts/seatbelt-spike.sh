#!/usr/bin/env bash
# The Seatbelt spike from docs/design/08-roadmap.md: does a guest boot and
# work when the VM process holds itself to a profile that denies by
# default, and what does that profile refuse along the way?
#
#   scripts/seatbelt-spike.sh [shim]
#
# Run `make guest shim` first, or name a shim, such as the one in a release
# tree. Needs network access for the fetch.
#
# The shim applies its profile itself, from inside the VM process, before
# libkrun creates the VM: crates/enclo-shim/src/seatbelt.rs, with the profile
# in vm.sb beside it. The supervisor, which holds the network stack, stays
# outside it. This script:
#
#   1. Boots once and runs commands that use the disk, the network through
#      the supervisor, and a few hundred megabytes of writes. They must all
#      succeed, and the run directory must say the profile applied and
#      which libkrun and libkrunfw were loaded.
#   2. Prints every denial the system logged for the shim during the boot.
#      A denial is not a failure: it is something the profile refused, and
#      the guest worked without it. The list is what the security document
#      records.
#   3. Runs the shim's own test of the profile, which checks from a confined
#      process that the home directory, files outside the sandbox's, IP
#      connections, Unix sockets elsewhere and new processes are refused.
#      Skipped with a shim from somewhere else, since it needs the source.
#
# It does not try a guest escape, and it ran on one macOS version per run.

set -euo pipefail

[ "$(uname -s)" = Darwin ] || { echo "seatbelt-spike: this is a macOS test" >&2; exit 2; }

repo=$(cd "$(dirname "$0")/.." && pwd -P)
shim=${1:-$repo/target/release/enclo-shim}
out=$repo/guest/out
[ -x "$shim" ] || { echo "seatbelt-spike: $shim is missing, run: make shim" >&2; exit 1; }
for image in system.erofs rootfs.erofs upper-template.ext4; do
    [ -f "$out/$image" ] || { echo "seatbelt-spike: $out/$image is missing, run: make guest" >&2; exit 1; }
done

work=$(cd "$(mktemp -d)" && pwd -P)
logger_pid=
cleanup() {
    [ -z "$logger_pid" ] || kill "$logger_pid" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

cat >"$work/spec.json" <<EOF
{
  "vcpus": 2,
  "memory_mib": 1024,
  "system_image": "$out/system.erofs",
  "root_image": "$out/rootfs.erofs",
  "writable_disk": "$work/upper.ext4",
  "run_dir": "$work/run",
  "network": {
    "address": "10.60.0.2", "prefix_len": 24, "gateway": "10.60.0.1",
    "dns_upstream": ["1.1.1.1", "9.9.9.9"]
  },
  "exec": [
    { "argv": ["uname", "-a"] },
    { "argv": ["sh", "-c", "echo written > /root/probe && cat /root/probe"] },
    { "argv": ["wget", "-q", "-O", "-", "https://example.org/"] },
    { "argv": ["sh", "-c", "dd if=/dev/urandom of=/root/big bs=1M count=256 2>/dev/null && sync && sha256sum /root/big >/dev/null && rm /root/big && echo heavy-ok"] }
  ]
}
EOF

failed=0
check() {
    local what=$1
    shift
    if "$@" >/dev/null 2>&1; then
        echo "  ok    $what"
    else
        echo "  FAIL  $what"
        failed=1
    fi
}

echo "==> macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion)), $(uname -m)"
echo "==> shim $shim"

# The kernel logs denials under the sender `Sandbox`, with the process's
# name in the message, and a line when a process applies a profile, which
# shows the capture worked. It does not log every denial: in a probe, a
# refused bind and a refused fork were logged and a refused TCP connect and
# UDP send were not. /usr/bin/log, because zsh has a `log` of its own.
/usr/bin/log stream --style compact --level debug \
    --predicate 'sender == "Sandbox" AND eventMessage CONTAINS "enclo-shim"' \
    >"$work/denials.log" 2>&1 &
logger_pid=$!
sleep 1

echo "==> 1. boot under the shim's own profile"
mkdir "$work/run"
cp -c "$out/upper-template.ext4" "$work/upper.ext4" 2>/dev/null ||
    cp "$out/upper-template.ext4" "$work/upper.ext4"
"$shim" run "$work/spec.json" >"$work/stdout" 2>"$work/stderr" || true
grep -h 'ms to hello' "$work/stderr" | sed 's/^/  /' || true
check "the profile applied" grep -q '"confinement":"seatbelt"' "$work/run/confinement.json"
check "the guest booted and ran a command" grep -q '^Linux enclo ' "$work/stdout"
check "the guest wrote to its disk" grep -qx 'written' "$work/stdout"
check "a public URL was fetched through the supervisor's stack" \
    grep -qi '<title>Example Domain</title>' "$work/stdout"
check "256 MB were written, synced and read back" grep -qx 'heavy-ok' "$work/stdout"
check "the report says every command succeeded" grep -q '"result": "ok"' "$work/run/report.json"
check "and that the guest shut down cleanly" grep -q '"shutdown": "clean"' "$work/run/report.json"
if [ -f "$work/run/confinement.json" ]; then
    echo "  libraries: $(cat "$work/run/confinement.json")"
fi
if [ "$failed" -ne 0 ]; then
    sed 's/^/  stderr: /' "$work/stderr" | tail -n 20
fi

sleep 2
kill "$logger_pid" 2>/dev/null || true
wait "$logger_pid" 2>/dev/null || true
logger_pid=

echo "==> 2. denials logged for enclo-shim"
applied=$(grep -c 'Sandbox apply: enclo-shim' "$work/denials.log" || true)
if [ "$applied" -eq 0 ]; then
    echo "  FAIL  the system log showed no profile being applied, so it was not captured"
    failed=1
else
    echo "  the log shows the profile applied $applied time(s)"
fi
# One line per distinct operation and path, without the process ID.
denials=$(grep -o 'deny([0-9]*) .*' "$work/denials.log" | sed 's/^deny([0-9]*) //' | sort | uniq -c | sort -rn || true)
if [ -n "$denials" ]; then
    echo "$denials" | sed 's/^/  /'
else
    echo "  none"
fi

echo "==> 3. what the profile refuses"
if [ "$shim" = "$repo/target/release/enclo-shim" ]; then
    check "the shim's own test of the profile" \
        cargo test --manifest-path "$repo/Cargo.toml" -p enclo-shim seatbelt
else
    echo "  skipped: the shim is not this checkout's"
fi

if [ "$failed" -ne 0 ]; then
    echo "FAIL: Seatbelt spike"
    exit 1
fi
echo "PASS: Seatbelt spike"
