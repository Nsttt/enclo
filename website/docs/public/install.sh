#!/bin/sh
# Installs enclo, microVM sandboxes for AI agent harnesses, on macOS and
# Linux:
#
#   curl -fsSL https://enclo.nstlopez.com/install.sh | sh
#
# With options, after `sh -s --`:
#
#   curl -fsSL https://enclo.nstlopez.com/install.sh | sh -s -- --version 0.5.1
#
#   --version VERSION   install this release, not the latest (ENCLO_VERSION)
#   --prefix DIR        install under DIR, not ~/.local, or /usr/local for
#                       root (ENCLO_PREFIX)
#   -h, --help          print this and exit
#
# It works out the platform, downloads that release from GitHub, checks it
# against the release's SHA256SUMS, and installs it the way the release's
# own install.sh does: the release goes to <prefix>/lib/enclo/<version>/
# and <prefix>/bin/enclo links to it. It needs no sudo, and it touches
# nothing else: sandboxes live in ~/.enclo, which enclo makes on first use.
#
# Apple silicon Macs and Linux x86-64 with glibc 2.34 or newer have
# releases. On Windows, the PowerShell installer is the one to use, and this
# script runs it when started from Git Bash, MSYS2 or Cygwin:
#
#   irm https://enclo.nstlopez.com/install.ps1 | iex
#
# Releases from 0.5.1 on carry the SHA256SUMS this checks.

# Everything is in functions, called on the last line, so a download cut
# short runs nothing.

set -eu

SITE=https://enclo.nstlopez.com
# The release host: every release's files are on its GitHub release, and the
# root images the releases pin are downloaded from there too.
RELEASES=https://github.com/Nsttt/homebrew-enclo/releases

say() {
    printf '%s\n' "$*"
}

die() {
    printf 'enclo install: %s\n' "$*" >&2
    exit 1
}

have() {
    command -v "$1" >/dev/null 2>&1
}

usage() {
    cat <<'EOF'
Installs enclo on macOS and Linux:

  curl -fsSL https://enclo.nstlopez.com/install.sh | sh
  curl -fsSL https://enclo.nstlopez.com/install.sh | sh -s -- [options]

  --version VERSION   install this release, not the latest (ENCLO_VERSION)
  --prefix DIR        install under DIR, not ~/.local, or /usr/local for
                      root (ENCLO_PREFIX)
  -h, --help          print this and exit
EOF
}

# Downloads $1 to the file $2.
fetch() {
    if have curl; then
        curl -fsSL --proto '=https' --tlsv1.2 --retry 3 -o "$2" "$1"
    elif have wget; then
        wget -q --https-only -O "$2" "$1"
    else
        die "curl or wget is needed to download enclo"
    fi
}

# The version of the newest release, from where GitHub's "latest" page
# redirects to. No API call, so no rate limit.
latest_version() {
    if have curl; then
        url=$(curl -fsSLI --proto '=https' --tlsv1.2 -o /dev/null -w '%{url_effective}' "$RELEASES/latest") ||
            die "could not reach $RELEASES/latest"
    else
        # wget logs each redirect as "Location: <url> [following]".
        url=$(wget --https-only -S --spider "$RELEASES/latest" 2>&1 |
            sed -n 's/^ *[Ll]ocation: *\([^ ]*\).*/\1/p' | tail -n 1 | tr -d '\r')
    fi
    case $url in
        */tag/v*) printf '%s\n' "${url##*/tag/v}" ;;
        *) die "could not work out the latest release from $RELEASES/latest" ;;
    esac
}

sha256_of() {
    if have sha256sum; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif have shasum; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    elif have openssl; then
        openssl dgst -sha256 "$1" | sed 's/^.*= *//'
    else
        die "sha256sum, shasum or openssl is needed to check the download"
    fi
}

# Prints the release's name for this machine, or says why there is none.
detect_platform() {
    os=$(uname -s)
    arch=$(uname -m)
    case $os in
        Darwin)
            # A shell under Rosetta reports x86_64 on Apple silicon.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
                arch=arm64
            fi
            [ "$arch" = arm64 ] ||
                die "enclo runs on Apple silicon Macs, and this Mac is $arch. Intel Macs are not supported"
            printf '%s\n' darwin-arm64
            ;;
        Linux)
            case $arch in
                x86_64 | amd64) ;;
                aarch64 | arm64)
                    die "Linux arm64 has no release yet. Build enclo from source: $SITE/guide/building" ;;
                *) die "enclo has no release for Linux $arch" ;;
            esac
            check_glibc
            printf '%s\n' linux-x86_64
            ;;
        *) die "enclo has no release for $os. It runs on Apple silicon Macs, Linux x86-64 and Windows x86-64" ;;
    esac
}

# The Linux release is linked against glibc 2.34.
check_glibc() {
    if ldd --version 2>&1 | grep -qi musl; then
        die "this Linux uses musl, and the enclo release needs glibc 2.34 or newer"
    fi
    glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc //p')
    [ -n "$glibc" ] || return 0
    major=${glibc%%.*}
    minor=${glibc#*.}
    minor=${minor%%.*}
    if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 34 ]; }; then
        die "this system has glibc $glibc, and enclo needs 2.34 or newer (Debian 12, Ubuntu 22.04, RHEL 9 and later)"
    fi
}

# Git Bash, MSYS2 and Cygwin are shells on Windows: the Windows release is
# installed by the PowerShell installer, which takes the version as
# ENCLO_VERSION. Its directory is ENCLO_INSTALL_DIR, laid out differently
# from a prefix, so --prefix is refused here rather than ignored.
windows() {
    have powershell.exe || die "on Windows, run in PowerShell: irm $SITE/install.ps1 | iex"
    [ -z "$prefix" ] ||
        die "--prefix is for macOS and Linux. On Windows, set ENCLO_INSTALL_DIR to the directory to install in"
    if [ -n "$version" ]; then
        ENCLO_VERSION=$version
        export ENCLO_VERSION
    fi
    say "This is Windows: running the PowerShell installer."
    exec powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "irm $SITE/install.ps1 | iex"
}

# Copies the unpacked release $1 of version $2 under the prefix $3, as
# packaging/linux/install.sh does on Linux.
install_tree() {
    tree=$1
    version=$2
    prefix=$3
    dest=$prefix/lib/enclo/$version
    mkdir -p "$prefix/lib/enclo" "$prefix/bin" ||
        die "cannot write to $prefix. Pass --prefix with a directory you own"
    stage=$prefix/lib/enclo/.$version.$$
    rm -rf "$stage"
    cp -R "$tree" "$stage"
    rm -rf "$dest"
    mv "$stage" "$dest"
    ln -sfn "$dest/bin/enclo" "$prefix/bin/enclo"
    say "installed enclo $version in $dest"
    say "  $prefix/bin/enclo -> $dest/bin/enclo"
}

main() {
    version=${ENCLO_VERSION:-}
    prefix=${ENCLO_PREFIX:-}
    while [ $# -gt 0 ]; do
        case $1 in
            --version) [ $# -ge 2 ] || die "--version needs a version"; version=$2; shift 2 ;;
            --version=*) version=${1#--version=}; shift ;;
            --prefix) [ $# -ge 2 ] || die "--prefix needs a directory"; prefix=$2; shift 2 ;;
            --prefix=*) prefix=${1#--prefix=}; shift ;;
            -h | --help) usage; exit 0 ;;
            *) die "unknown argument $1. --help lists the options" ;;
        esac
    done

    case $(uname -s) in
        MINGW* | MSYS* | CYGWIN*) windows ;;
    esac
    platform=$(detect_platform)

    if [ -z "$prefix" ]; then
        if [ "$(id -u)" -eq 0 ]; then
            prefix=/usr/local
        else
            [ -n "${HOME:-}" ] || die "HOME is not set. Pass --prefix"
            prefix=$HOME/.local
        fi
    fi
    case $prefix in
        /*) ;;
        *) die "the prefix must be an absolute path, got $prefix" ;;
    esac

    version=${version#v}
    [ -n "$version" ] || version=$(latest_version)
    case $version in
        *[!0-9A-Za-z.-]* | [!0-9]*) die "$version is not a release version, such as 0.5.1" ;;
        *.*.*) ;;
        *) die "$version is not a release version, such as 0.5.1" ;;
    esac

    name=enclo-$version-$platform.tar.gz
    tmp=$(mktemp -d 2>/dev/null || mktemp -d -t enclo-install)
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 130' INT TERM

    say "downloading enclo $version for $platform"
    fetch "$RELEASES/download/v$version/$name" "$tmp/$name" ||
        die "could not download $RELEASES/download/v$version/$name. Is $version a release?"
    fetch "$RELEASES/download/v$version/SHA256SUMS" "$tmp/SHA256SUMS" ||
        die "release $version has no SHA256SUMS to check the download against"
    want=$(awk -v name="$name" '$2 == name || $2 == "*" name { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$want" ] || die "SHA256SUMS of release $version does not list $name"
    got=$(sha256_of "$tmp/$name")
    [ "$got" = "$want" ] || die "$name does not match SHA256SUMS: expected $want, got $got"
    say "checked $name against SHA256SUMS"

    tar -xzf "$tmp/$name" -C "$tmp"
    tree=$tmp/enclo-$version-$platform
    [ -x "$tree/bin/enclo" ] && [ -f "$tree/share/enclo/files.sha256" ] ||
        die "$name does not hold an enclo release"

    if [ -x "$tree/install.sh" ]; then
        # The Linux release installs itself, and checks /dev/kvm.
        "$tree/install.sh" --prefix "$prefix"
    else
        install_tree "$tree" "$version" "$prefix"
        case ":$PATH:" in
            *":$prefix/bin:"*) ;;
            *) say "Add $prefix/bin to PATH, for example in ~/.zprofile: export PATH=\"$prefix/bin:\$PATH\"" ;;
        esac
    fi

    # Another enclo earlier on PATH, such as Homebrew's, would be the one
    # that runs.
    found=$(command -v enclo 2>/dev/null || true)
    if [ -n "$found" ] && [ "$found" != "$prefix/bin/enclo" ]; then
        say "Note: \`enclo\` runs $found, another install, and not this one. Remove that one,"
        say "such as with \`brew uninstall enclo\`, or put $prefix/bin before it on PATH."
    fi

    enclo=enclo
    case ":$PATH:" in
        *":$prefix/bin:"*) ;;
        *) enclo=$prefix/bin/enclo ;;
    esac
    say ""
    say "Next, connect Claude Code and Codex, then start a new session of your harness:"
    say "  $enclo setup"
    say "The first sandbox downloads the image sandboxes boot, about 3 GB, once."
}

main "$@"
