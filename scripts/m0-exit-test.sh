#!/usr/bin/env bash
# The milestone 0 exit test from docs/design/08-roadmap.md:
#
#   `enclo-shim run ./spec.json` boots Alpine from an EROFS image with a
#   writable overlay, runs `uname -a` through the agent, fetches a public
#   URL, and exits cleanly.
#
# Run `make guest shim` first, or just `make m0`. Needs network access.

set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
out=$repo/guest/out
shim=$repo/target/release/enclo-shim
spec=$repo/examples/m0/spec.json

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

[ -x "$shim" ] || fail "$shim is missing, run: make shim"
for image in system.erofs rootfs.erofs upper-template.ext4; do
    [ -f "$out/$image" ] || fail "$out/$image is missing, run: make guest"
done

e2fsck=
for candidate in /opt/homebrew/opt/e2fsprogs/sbin/e2fsck /usr/local/opt/e2fsprogs/sbin/e2fsck; do
    if [ -x "$candidate" ]; then
        e2fsck=$candidate
        break
    fi
done
if [ -z "$e2fsck" ]; then
    e2fsck=$(PATH="$PATH:/usr/sbin:/sbin" command -v e2fsck) || fail "e2fsck not found, install e2fsprogs"
fi

# Every run starts from a fresh writable disk, cloned from the template the
# way the daemon will do it. Reflink where the filesystem has it, sparse copy
# where it does not.
rm -f "$out/upper.ext4"
if [ "$(uname -s)" = Darwin ]; then
    cp -c "$out/upper-template.ext4" "$out/upper.ext4" 2>/dev/null ||
        cp "$out/upper-template.ext4" "$out/upper.ext4"
else
    cp --reflink=auto --sparse=always "$out/upper-template.ext4" "$out/upper.ext4"
fi

stdout=$(mktemp)
trap 'rm -f "$stdout"' EXIT

echo "==> $shim run $spec"
status=0
"$shim" run "$spec" | tee "$stdout" || status=$?
[ "$status" -eq 0 ] || fail "enclo-shim exited with status $status"

report=$out/run/report.json
[ -f "$report" ] || fail "no report at $report"

echo "==> checks"
check() {
    local what=$1
    shift
    if "$@" >/dev/null 2>&1; then
        echo "  ok    $what"
    else
        fail "$what"
    fi
}
check "uname -a ran in a Linux guest" grep -q '^Linux enclo ' "$stdout"
check "the root is an overlay on the EROFS image" \
    grep -q '^overlay / overlay rw.*lowerdir=/run/enclo/lower' "$stdout"
check "a write to the root is readable back" grep -qx 'written' "$stdout"
check "a public URL was fetched over HTTPS" grep -qi '<title>Example Domain</title>' "$stdout"
check "the report says every command succeeded" grep -q '"result": "ok"' "$report"
check "the agent ran as PID 1" grep -q '"agent_pid": 1' "$report"
# A guest that powered off cleanly leaves a filesystem with nothing to repair.
check "the writable disk is clean after shutdown" "$e2fsck" -fn "$out/upper.ext4"

echo "PASS: milestone 0 exit test"
