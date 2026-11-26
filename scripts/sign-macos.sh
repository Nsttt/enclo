#!/usr/bin/env bash
# Signs a binary so macOS lets it use Hypervisor.framework. An ad-hoc
# signature is enough, as long as it carries the hypervisor entitlement.
# Linking replaces the signature, so this runs after every build.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
[ $# -ge 1 ] || { echo "usage: $0 <binary>..." >&2; exit 2; }
for binary in "$@"; do
    codesign --force --sign - \
        --entitlements "$repo/packaging/macos/hypervisor.entitlements" "$binary"
done
