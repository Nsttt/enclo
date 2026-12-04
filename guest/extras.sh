#!/usr/bin/env bash
# The tools of the root image that Wolfi does not package: coding agents,
# Kotlin and nvm. Each is pinned in guest/extras.lock, by its URL and SHA-256.
#
#   guest/extras.sh lock
#   guest/extras.sh stage ARCH CACHE STAGING
#
# `lock` asks each vendor for its latest release and rewrites extras.lock
# with what it found. Run it to update them, read the diff, and commit it.
# Cursor publishes no checksums, so its is the SHA-256 of what was
# downloaded here when the lock was made.
#
# `stage` downloads what the lock pins for ARCH (aarch64 or x86_64) into
# CACHE, checks each file against its SHA-256, and lays the tools out under
# STAGING as they go into the image: in /opt, with commands in
# /usr/local/bin. guest/mkimage.sh adds STAGING to the root filesystem.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
LOCK=$here/extras.lock

die() {
    echo "extras.sh: $*" >&2
    exit 1
}

sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

fetch() {
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 "$@"
}

# One line of the lock: NAME VERSION ARCH URL SHA256. ARCH is `any` for a
# download that is the same on every architecture.
lock_line() {
    local name=$1 version=$2 arch=$3 url=$4 sum=$5
    [[ $sum =~ ^[0-9a-f]{64}$ ]] || die "no SHA-256 for $name $version $arch: got '$sum'"
    echo "$name $version $arch $url $sum"
}

lock_claude() {
    local base=https://downloads.claude.ai/claude-code-releases version manifest arch platform
    version=$(fetch "$base/latest")
    [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "Claude Code's latest version is '$version'"
    manifest=$(fetch "$base/$version/manifest.json")
    for arch in aarch64 x86_64; do
        case $arch in aarch64) platform=linux-arm64 ;; x86_64) platform=linux-x64 ;; esac
        lock_line claude "$version" "$arch" "$base/$version/$platform/claude" \
            "$(jq -r --arg p "$platform" '.platforms[$p].checksum // empty' <<<"$manifest")"
    done
}

# A GitHub release, whose assets carry their digests.
lock_github() {
    local name=$1 repo=$2 pattern=$3 release tag arch asset
    release=$(fetch "https://api.github.com/repos/$repo/releases/latest")
    tag=$(jq -r .tag_name <<<"$release")
    for arch in $4; do
        asset=${pattern//@TAG@/$tag}
        asset=${asset//@VERSION@/${tag#v}}
        case $arch in
            aarch64) asset=${asset//@ARCH@/arm64} ;;
            x86_64) asset=${asset//@ARCH@/x64} ;;
        esac
        lock_line "$name" "${tag#v}" "$arch" \
            "https://github.com/$repo/releases/download/$tag/$asset" \
            "$(jq -r --arg a "$asset" '.assets[] | select(.name == $a) | .digest // empty' \
                <<<"$release" | sed 's/^sha256://')"
    done
}

lock_cursor() {
    local version url arch dir
    # The installer names the current version in its download URL.
    version=$(fetch https://cursor.com/install |
        sed -n 's|.*downloads.cursor.com/lab/\([^/]*\)/.*|\1|p' | head -1)
    [ -n "$version" ] || die "could not find the Cursor agent's version in its installer"
    dir=$(mktemp -d)
    for arch in aarch64 x86_64; do
        case $arch in aarch64) url=arm64 ;; x86_64) url=x64 ;; esac
        url=https://downloads.cursor.com/lab/$version/linux/$url/agent-cli-package.tar.gz
        fetch -o "$dir/cursor.tar.gz" "$url"
        lock_line cursor-agent "$version" "$arch" "$url" "$(sha256 "$dir/cursor.tar.gz")"
    done
    rm -rf "$dir"
}

# nvm, from its release's source archive. GitHub publishes no checksum of
# that, so its is the SHA-256 of what was downloaded here.
lock_nvm() {
    local tag url dir
    tag=$(fetch https://api.github.com/repos/nvm-sh/nvm/releases/latest | jq -r .tag_name)
    [[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "nvm's latest release is '$tag'"
    url=https://github.com/nvm-sh/nvm/archive/refs/tags/$tag.tar.gz
    dir=$(mktemp -d)
    fetch -o "$dir/nvm.tar.gz" "$url"
    lock_line nvm "${tag#v}" any "$url" "$(sha256 "$dir/nvm.tar.gz")"
    rm -rf "$dir"
}

lock() {
    command -v jq >/dev/null || die "jq not found"
    {
        echo "# guest/extras.sh lock wrote this. Do not edit it."
        echo "# NAME VERSION ARCH URL SHA256"
        lock_claude
        lock_github opencode sst/opencode 'opencode-linux-@ARCH@.tar.gz' "aarch64 x86_64"
        lock_cursor
        lock_github kotlin JetBrains/kotlin 'kotlin-compiler-@VERSION@.zip' any
        lock_nvm
    } >"$LOCK.tmp"
    mv "$LOCK.tmp" "$LOCK"
    grep -v '^#' "$LOCK" | awk '{print "==> " $1 " " $2 " " $3}' | sort -u
}

# Puts one downloaded tool in place under STAGING.
install_tool() {
    local name=$1 file=$2 staging=$3 tmp
    mkdir -p "$staging/usr/local/bin" "$staging/opt"
    case $name in
        claude)
            install -m 0755 "$file" "$staging/usr/local/bin/claude"
            ;;
        opencode)
            tmp=$(mktemp -d)
            tar -xzf "$file" -C "$tmp"
            install -m 0755 "$tmp/opencode" "$staging/usr/local/bin/opencode"
            rm -rf "$tmp"
            ;;
        cursor-agent)
            mkdir -p "$staging/opt/cursor-agent"
            tar -xzf "$file" --strip-components=1 -C "$staging/opt/cursor-agent"
            ln -sf /opt/cursor-agent/cursor-agent "$staging/usr/local/bin/cursor-agent"
            ln -sf /opt/cursor-agent/cursor-agent "$staging/usr/local/bin/agent"
            ;;
        kotlin)
            tmp=$(mktemp -d)
            unzip -q "$file" -d "$tmp"
            rm -rf "$staging/opt/kotlinc"
            mv "$tmp/kotlinc" "$staging/opt/kotlinc"
            rm -rf "$tmp"
            for command in kotlin kotlinc; do
                ln -sf "/opt/kotlinc/bin/$command" "$staging/usr/local/bin/$command"
            done
            ;;
        nvm)
            # Its scripts only. The `nvm` command, which sources them, is
            # in guest/rootfs/usr/local/bin.
            rm -rf "$staging/opt/nvm"
            mkdir -p "$staging/opt/nvm"
            tar -xzf "$file" --strip-components=1 -C "$staging/opt/nvm"
            ;;
        *) die "extras.lock names $name, which this script does not know how to install" ;;
    esac
}

stage() {
    local arch=$1 cache=$2 staging=$3 name version pin_arch url sum file
    [ -f "$LOCK" ] || die "$LOCK is missing. Run guest/extras.sh lock"
    mkdir -p "$cache" "$staging"
    while read -r name version pin_arch url sum; do
        [ "$pin_arch" = "$arch" ] || [ "$pin_arch" = any ] || continue
        # Named by checksum, so a cached file is the pinned one.
        file=$cache/$sum
        if [ ! -f "$file" ]; then
            echo "==> $name $version ($pin_arch)"
            fetch -o "$file.tmp" "$url" || die "could not download $url"
            [ "$(sha256 "$file.tmp")" = "$sum" ] ||
                die "$url does not have the SHA-256 extras.lock pins. Run guest/extras.sh lock if it changed on purpose"
            mv "$file.tmp" "$file"
        fi
        install_tool "$name" "$file" "$staging"
    done < <(grep -v '^#' "$LOCK")
}

[ $# -ge 1 ] || die "usage: extras.sh lock | stage ARCH CACHE STAGING"
case $1 in
    lock)
        [ $# -eq 1 ] || die "usage: extras.sh lock"
        lock
        ;;
    stage)
        [ $# -eq 4 ] || die "usage: extras.sh stage ARCH CACHE STAGING"
        stage "$2" "$3" "$4"
        ;;
    *) die "usage: extras.sh lock | stage ARCH CACHE STAGING" ;;
esac
