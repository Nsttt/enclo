#!/usr/bin/env bash
# The Seatbelt spike from docs/design/08-roadmap.md: does libkrun boot a guest
# on macOS when the process that runs the VM is held by a sandbox profile
# that denies by default?
#
#   scripts/seatbelt-spike.sh
#
# Run `make guest shim` first. Needs network access for the last step.
#
# It runs the milestone 0 `enclo-shim vm` three ways and prints what happened:
#
#   1. Under the profile with no rule for IP sockets. The guest must boot and
#      run commands. Its one network command must fail, because in milestone 0
#      the VM process still holds the network stack.
#   2. Under the same profile plus IP sockets. The whole run must pass.
#   3. A plain `ls` of the home directory under the first profile. It must be
#      refused.
#
# The profile is applied with `sandbox-exec`, which Apple has deprecated. The
# shipped shim would apply its profile itself, before it loads libkrun. This
# script only answers whether the boot works under such a profile.

set -euo pipefail

[ "$(uname -s)" = Darwin ] || { echo "seatbelt-spike: this is a macOS test" >&2; exit 2; }

repo=$(cd "$(dirname "$0")/.." && pwd -P)
shim=$repo/target/release/enclo-shim
out=$repo/guest/out
[ -x "$shim" ] || { echo "seatbelt-spike: $shim is missing, run: make shim" >&2; exit 1; }
for image in system.erofs rootfs.erofs upper-template.ext4; do
    [ -f "$out/$image" ] || { echo "seatbelt-spike: $out/$image is missing, run: make guest" >&2; exit 1; }
done

# Profiles match real paths, so resolve the temporary directory's symlinks.
work=$(cd "$(mktemp -d)" && pwd -P)
trap 'rm -rf "$work"' EXIT
brew_prefix=$(cd "$(brew --prefix 2>/dev/null || echo /opt/homebrew)" && pwd -P)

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
    { "argv": ["wget", "-q", "-O", "-", "https://example.org/"] }
  ]
}
EOF

# Everything the VM process is allowed. `system.sb` is Apple's own baseline
# for any sandboxed process: the dynamic loader's cache, a few system
# services and read-only system settings. Homebrew's libkrun links graphics
# libraries from other formulae, so the whole prefix is readable here. A
# release that bundles its own libkrun would name one directory.
cat >"$work/vm.sb" <<EOF
(version 1)
(deny default)
(import "system.sb")
(allow process-exec (literal "$shim"))
(allow file-read-metadata)
(allow file-read*
    (literal "$shim")
    (literal "$work/spec.json")
    (literal "$out/system.erofs")
    (literal "$out/rootfs.erofs")
    (subpath "$brew_prefix"))
(allow file-read-data (literal "$work"))
(allow file-read* file-write*
    (literal "$work/upper.ext4")
    (subpath "$work/run"))
(allow network-bind network-inbound network-outbound
    (local unix-socket (subpath "$work/run"))
    (remote unix-socket (subpath "$work/run")))
EOF
{
    cat "$work/vm.sb"
    echo '(allow network-bind network-inbound (local ip))'
    echo '(allow network-outbound (remote ip))'
} >"$work/vm-with-ip.sb"
{
    cat "$work/vm.sb"
    echo '(allow process-exec (literal "/bin/ls"))'
} >"$work/probe.sb"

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

# Boots once under profile $1 and leaves the guest's output in $work/stdout.
boot() {
    rm -rf "$work/run" "$work/upper.ext4"
    mkdir "$work/run"
    cp -c "$out/upper-template.ext4" "$work/upper.ext4" 2>/dev/null ||
        cp "$out/upper-template.ext4" "$work/upper.ext4"
    sandbox-exec -f "$1" "$shim" vm "$work/spec.json" >"$work/stdout" 2>"$work/stderr" || true
    grep -h 'ms to hello' "$work/stderr" | sed 's/^/  /' || true
}

echo "==> macOS $(sw_vers -productVersion), $(uname -m)"

echo "==> 1. deny by default, no IP sockets"
boot "$work/vm.sb"
check "the guest booted and ran a command" grep -q '^Linux enclo ' "$work/stdout"
check "the guest wrote to its disk" grep -qx 'written' "$work/stdout"
check "the guest's network command failed" grep -q 'wget' "$work/stderr"
check "nothing was fetched" sh -c "! grep -qi 'Example Domain' '$work/stdout'"

echo "==> 2. the same profile plus IP sockets"
boot "$work/vm-with-ip.sb"
check "the guest booted and ran a command" grep -q '^Linux enclo ' "$work/stdout"
check "a public URL was fetched" grep -qi '<title>Example Domain</title>' "$work/stdout"
check "the report says every command succeeded" grep -q '"result": "ok"' "$work/run/report.json"

echo "==> 3. the home directory under the first profile"
check "listing $HOME is refused" sh -c "! sandbox-exec -f '$work/probe.sb' /bin/ls '$HOME'"

if [ "$failed" -ne 0 ]; then
    echo "FAIL: Seatbelt spike"
    exit 1
fi
echo "PASS: Seatbelt spike"
