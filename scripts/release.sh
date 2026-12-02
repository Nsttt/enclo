#!/usr/bin/env bash
# Builds a release: one self-contained tarball for this platform.
#
#   scripts/release.sh
#
# On an Apple Silicon Mac it writes target/dist/enclo-<version>-darwin-arm64.tar.gz,
# on Linux x86-64 enclo-<version>-linux-x86_64.tar.gz, and prints its
# SHA-256, which is what the Homebrew cask or `enclo deploy` needs. The version is the
# workspace's, from Cargo.toml. Nothing is uploaded and nothing is tagged.
#
#   enclo-<version>-<platform>/
#     LICENSE  VERSION
#     install.sh                            Linux: installs the tree under a prefix
#     bin/enclo
#     libexec/enclo-shim                    on macOS signed with the hypervisor entitlement
#     lib/libkrun.2.dylib                   the project's own builds, found by the
#     lib/libkrunfw.6.dylib                 shim at @loader_path/../lib, or on Linux
#                                           lib/libkrun.so.2 and lib/libkrunfw.so.6
#                                           at $ORIGIN/../lib
#     share/enclo/system.erofs              the guest agent
#     share/enclo/rootfs.json               the pin of the image sandboxes boot
#     share/enclo/sandbox-template.ext4.sparse
#     share/enclo/files.sha256              every file in the tree, signed
#     share/enclo/files.sha256.sig
#     share/licenses/                       the licences of what is bundled
#
# The tree needs nothing at install time: no download, no mke2fs, no
# Homebrew formula. On first use, `enclo` copies its runtime to
# ~/.enclo/dist/<version>/ and checks every file against the signed
# manifest. enclo-release's install.rs and D29 in the decision log say why.
#
# The image sandboxes boot is several GB, so the tree pins it instead of
# carrying it: rootfs.json names its checksum and the parts it is published
# in, and the first sandbox downloads them. Beside the tarball this writes
# those parts, enclo-rootfs-<version>-<arch>.erofs.zst.00 and on, which go
# on the GitHub release next to it. ENCLO_ROOTFS_URL_BASE says where they
# will be, by default that release's download URL. scripts/pack-rootfs.sh
# makes them.
#
# The manifest is signed with the release key when ENCLO_RELEASE_SIGNING_KEY
# holds it, which only the release workflow has. Without it, this makes a
# key for this one build, compiles its public half into the binary with
# ENCLO_RELEASE_PUBLIC_KEY, and signs with it, so a release built by hand
# works and trusts nothing but itself. That key is deleted at the end.
# With both ENCLO_RELEASE_SIGNING_KEY and ENCLO_RELEASE_PUBLIC_KEY set, it
# signs with that key and the binaries trust it alone: a test client
# built with the same ENCLO_RELEASE_PUBLIC_KEY then accepts the release.
#
# The tree has to be clean, so the commit in VERSION says what was built.
# ENCLO_RELEASE_DIRTY=1 builds anyway and says "dirty" in VERSION, for
# trying this script out. Builds go to target/dist-build, so a release
# build does not replace what `make` built in target/release.
#
# A Linux release runs where glibc is 2.34 or newer, which the script checks
# against the symbols the binaries ask for, so build it on a distribution
# no newer than the oldest one it should run on.
#
# What it leaves out: a pinned mkfs.erofs, so a pull of an OCI image uses
# the host's, and Linux arm64.

set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"

die() {
    echo "scripts/release.sh: $*" >&2
    exit 1
}

case "$(uname -s)/$(uname -m)" in
    Darwin/arm64) platform=darwin-arm64 vmm_dir=darwin-aarch64 guest_arch=aarch64 ;;
    Linux/x86_64) platform=linux-x86_64 vmm_dir=linux-x86_64 guest_arch=x86_64 ;;
    *) die "a release is defined for macOS arm64 and Linux x86-64, and this is $(uname -sm)" ;;
esac
# The newest glibc a Linux release may ask for.
GLIBC_BASELINE=2.34
dirty=
if [ -n "$(git status --porcelain)" ]; then
    [ "${ENCLO_RELEASE_DIRTY:-}" = 1 ] ||
        die "the working tree has changes. Commit them first, so the release names the commit it was built from"
    dirty=" dirty"
fi

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || die "could not read the version from Cargo.toml"
commit=$(git rev-parse HEAD)
name=enclo-$version-$platform
rootfs_name=enclo-rootfs-$version-$guest_arch.erofs
rootfs_url_base=${ENCLO_ROOTFS_URL_BASE:-https://github.com/Nsttt/homebrew-enclo/releases/download/v$version}
command -v zstd >/dev/null || die "zstd not found, which packs the root image. On macOS: brew install zstd"

# A lock file that does not match Cargo.toml would be rewritten by the
# build, and the release would then hold dependencies no commit records.
cargo metadata --locked --format-version 1 >/dev/null ||
    die "Cargo.lock does not match Cargo.toml. Run \`cargo check\` and commit Cargo.lock first"

work=$(mktemp -d "${TMPDIR:-/tmp}/enclo-release.XXXXXX")
cleanup() { rm -rf "$work"; }
trap cleanup EXIT

export CARGO_TARGET_DIR=$repo/target/dist-build
tool=$CARGO_TARGET_DIR/release/enclo-release

echo "==> the signing key"
cargo build --release --locked -q -p enclo-release
if [ -n "${ENCLO_RELEASE_SIGNING_KEY:-}" ] && [ -n "${ENCLO_RELEASE_PUBLIC_KEY:-}" ]; then
    # Both halves of a key of someone's own, for a release a test machine
    # and a test client both trust, such as one `enclo deploy` sends.
    echo "a key given with both its halves. The binaries trust it alone"
    cargo build --release --locked -q -p enclo-release
elif [ -n "${ENCLO_RELEASE_SIGNING_KEY:-}" ]; then
    echo "the release key, from ENCLO_RELEASE_SIGNING_KEY"
    unset ENCLO_RELEASE_PUBLIC_KEY
else
    "$tool" keygen "$work/key" >"$work/keygen"
    ENCLO_RELEASE_SIGNING_KEY=$(cat "$work/key")
    ENCLO_RELEASE_PUBLIC_KEY=$(sed -n 's/^public key //p' "$work/keygen")
    export ENCLO_RELEASE_SIGNING_KEY ENCLO_RELEASE_PUBLIC_KEY
    echo "a key made for this build: $(sed -n 's/^key id *//p' "$work/keygen"). The binaries trust it alone"
    # And the tool itself, which checks the signature at the end.
    cargo build --release --locked -q -p enclo-release
fi

echo "==> the VMM and the guest kernel library"
vmm=$repo/guest/out/vmm/$vmm_dir
scripts/build-vmm.sh "$vmm" >"$work/vmm.log" 2>&1 || {
    tail -20 "$work/vmm.log" >&2
    die "scripts/build-vmm.sh failed"
}

# Rust keeps the paths of source files for its panic messages. Without this
# the binaries, the guest agent among them, would carry the home directory
# of whoever built them.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS="--remap-path-prefix=$cargo_home/registry/src=/cargo --remap-path-prefix=$repo=/enclo"

echo "==> the guest images"
# guest/build.sh takes the agent from target/, where it builds it.
env -u CARGO_TARGET_DIR ./guest/build.sh >"$work/guest.log" 2>&1 || {
    tail -20 "$work/guest.log" >&2
    die "guest/build.sh failed"
}

echo "==> building enclo $version at $commit$dirty"
if [ "$platform" = darwin-arm64 ]; then
    LIBKRUN_LIB_DIR=$vmm/lib LIBKRUNFW_LIB_DIR=$vmm/lib \
        cargo build --release --locked -p enclo-cli -p enclo-shim
    out=$CARGO_TARGET_DIR/release
else
    # Linked against the oldest glibc the release supports, whatever this
    # machine has, with zig as the linker.
    command -v cargo-zigbuild >/dev/null && command -v zig >/dev/null ||
        die "a Linux release links against glibc $GLIBC_BASELINE with cargo-zigbuild and zig. Install both: cargo install cargo-zigbuild, and zig from ziglang.org"
    LIBKRUN_LIB_DIR=$vmm/lib LIBKRUNFW_LIB_DIR=$vmm/lib \
        cargo zigbuild --release --locked --target "x86_64-unknown-linux-gnu.$GLIBC_BASELINE" \
        -p enclo-cli -p enclo-shim
    out=$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release
fi
shim=$out/enclo-shim
cli=$out/enclo
# Whether a binary still names a path of this machine. grep reads the file
# itself: with `strings` in front, grep -q would close the pipe at the first
# match and pipefail would hide the match.
# Paths of the build itself, and not $HOME alone: a guest path such as
# /root is in the binaries on purpose, and is the home of a root build.
holds_home() {
    LC_ALL=C grep -a -q -F -e "$repo" -e "$cargo_home" -e "${RUSTUP_HOME:-$HOME/.rustup}" "$1"
}
# The shim is checked once its rpath is the release's.
agent=$(ls "$repo"/target/*-unknown-linux-musl/release/enclo-agent | head -n 1)
for binary in "$cli" "$agent"; do
    ! holds_home "$binary" || die "$binary still holds a path of this build"
done
[ -n "$dirty" ] || [ -z "$(git status --porcelain)" ] ||
    die "the build changed tracked files, so $commit is not what was built: $(git status --porcelain | head -n 3)"
[ "$("$cli" version)" = "enclo $version" ] ||
    die "$cli says \"$("$cli" version)\", expected \"enclo $version\""

stage=$work/$name
mkdir -p "$stage/bin" "$stage/libexec" "$stage/lib" "$stage/share/enclo" "$stage/share/licenses"
install -m 0644 LICENSE "$stage/LICENSE"
printf 'enclo %s\ncommit %s%s\n' "$version" "$commit" "$dirty" >"$stage/VERSION"
install -m 0755 "$cli" "$stage/bin/enclo"
if [ "$platform" = linux-x86_64 ]; then
    install -m 0755 packaging/linux/install.sh "$stage/install.sh"
fi
install -m 0755 "$shim" "$stage/libexec/enclo-shim"
if [ "$platform" = darwin-arm64 ]; then
    install -m 0755 "$vmm/lib/libkrun.2.dylib" "$vmm/lib/libkrunfw.6.dylib" "$stage/lib/"

    # The shim was linked against the libraries in $vmm/lib, whose install
    # names are already @rpath/..., and the build added that directory as an
    # rpath. A release finds them beside itself and nowhere else.
    for rpath in $(otool -l "$stage/libexec/enclo-shim" | awk '/cmd LC_RPATH/ { getline; getline; print $2 }'); do
        install_name_tool -delete_rpath "$rpath" "$stage/libexec/enclo-shim"
    done
    install_name_tool -add_rpath @loader_path/../lib "$stage/libexec/enclo-shim"
    otool -L "$stage/libexec/enclo-shim" | grep -q '@rpath/libkrun\.2\.dylib' ||
        die "the shim does not link @rpath/libkrun.2.dylib: $(otool -L "$stage/libexec/enclo-shim" | grep -i krun)"
    [ "$(otool -l "$stage/libexec/enclo-shim" | awk '/cmd LC_RPATH/ { getline; getline; print $2 }')" = @loader_path/../lib ] ||
        die "the shim's rpaths are not just @loader_path/../lib"
    for binary in "$stage/libexec/enclo-shim" "$stage/lib/libkrun.2.dylib" "$stage/lib/libkrunfw.6.dylib"; do
        ! holds_home "$binary" || die "$binary still holds a path of this build"
    done
    # Changing the load commands breaks the signature, and the shim needs the
    # hypervisor entitlement in a signature of its own anyway.
    scripts/sign-macos.sh "$stage/libexec/enclo-shim"
    codesign -d --entitlements - "$stage/libexec/enclo-shim" 2>&1 | grep -q com.apple.security.hypervisor ||
        die "the staged shim is signed without the hypervisor entitlement"
    for file in "$stage/libexec/enclo-shim" "$stage/lib/libkrun.2.dylib" "$stage/lib/libkrunfw.6.dylib" \
        "$stage/bin/enclo"; do
        codesign --verify "$file" || die "$file's signature does not verify"
    done
else
    install -m 0755 "$vmm/lib/libkrun.so.2" "$vmm/lib/libkrunfw.so.6" "$stage/lib/"

    # libkrun opens libkrunfw by name while it runs, which only the older
    # DT_RPATH covers, so the shim gets that and not DT_RUNPATH.
    patchelf --force-rpath --set-rpath '$ORIGIN/../lib' "$stage/libexec/enclo-shim"
    readelf -d "$stage/libexec/enclo-shim" | grep -q 'Library rpath: \[\$ORIGIN/../lib\]' ||
        die "the shim's rpath is not just \$ORIGIN/../lib: $(readelf -d "$stage/libexec/enclo-shim" | grep -i path)"
    readelf -d "$stage/libexec/enclo-shim" | grep -q 'NEEDED.*\[libkrun\.so\.2\]' ||
        die "the shim does not link libkrun.so.2"
    for binary in "$stage/libexec/enclo-shim" "$stage/lib/libkrun.so.2" "$stage/lib/libkrunfw.so.6"; do
        ! holds_home "$binary" || die "$binary still holds a path of this build"
    done
    # The newest glibc symbol version each binary asks for.
    for binary in "$stage/bin/enclo" "$stage/libexec/enclo-shim" "$stage/lib/libkrun.so.2"; do
        newest=$(objdump -T "$binary" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -V | tail -n 1)
        if [ -n "$newest" ] && [ "$(printf '%s\n%s\n' "$newest" "$GLIBC_BASELINE" | sort -V | tail -n 1)" != "$GLIBC_BASELINE" ]; then
            die "$(basename "$binary") needs glibc $newest, newer than $GLIBC_BASELINE. Build on an older distribution"
        fi
    done
fi

install -m 0644 guest/out/system.erofs "$stage/share/enclo/system.erofs"
echo "==> the root image, in parts, and its pin"
scripts/pack-rootfs.sh guest/out/rootfs.erofs "$repo/target/dist" "$rootfs_url_base" "$rootfs_name"
mv "$repo/target/dist/rootfs.json" "$stage/share/enclo/rootfs.json"
"$tool" pack-sparse guest/out/sandbox-template.ext4 \
    "$stage/share/enclo/sandbox-template.ext4.sparse"

# What the tarball bundles, and under which licence: libkrun is
# Apache-2.0, libkrunfw is LGPL-2.1 and holds a GPL-2.0 Linux kernel, whose
# source a binary has to come with, and Wolfi is a collection of its own.
licenses=$stage/share/licenses
mkdir -p "$licenses/libkrun" "$licenses/libkrunfw" "$licenses/wolfi"
# VERSIONS says `libkrun 2.0.0 (<commit>)`, and the source is that commit's.
libkrun_commit=$(sed -n 's/^libkrun .*(\(.*\))$/\1/p' "$vmm/VERSIONS")
[ -n "$libkrun_commit" ] || die "$vmm/VERSIONS names no libkrun commit. Run scripts/build-vmm.sh again"
tar -xzOf "guest/out/cache/libkrun-$libkrun_commit.tar.gz" \
    "libkrun-$libkrun_commit/LICENSE" >"$licenses/libkrun/LICENSE"
cp "$vmm/LICENSE-LGPL-2.1-only" "$vmm/LICENSE-GPL-2.0-only" "$licenses/libkrunfw/"
cat >"$licenses/libkrunfw/SOURCE" <<EOF
The libkrunfw in lib/ is libkrunfw $(sed -n 's/^libkrunfw //p' "$vmm/VERSIONS"): on macOS built here
from the kernel bundle the libkrunfw project publishes for macOS builders,
on Linux the library that project publishes. It contains a Linux kernel,
under GPL-2.0, built from this source:

  $(sed -n 's/^kernel source //p' "$vmm/VERSIONS")

and the libkrunfw source of the same version:

  https://github.com/libkrun/libkrunfw/archive/refs/tags/v$(sed -n 's/^libkrunfw //p' "$vmm/VERSIONS").tar.gz
EOF
cat >"$licenses/wolfi/SOURCE" <<'EOF'
The root image sandboxes boot, which share/enclo/rootfs.json pins and enclo
downloads on first use, is Wolfi, built with apko from the packages that
guest/wolfi.yaml in enclo's source lists, at the versions guest/wolfi.lock
pins. Each package is under its own licence: PACKAGES beside this file
lists every package with its version and licence, as
/usr/lib/apk/db/installed in the image does. Wolfi builds each package
from the recipe of the same name at https://github.com/wolfi-dev/os, which
names the upstream source it is built from.

The image also holds the tools guest/extras.lock pins, each under its
vendor's own terms, which EXTRAS beside this file lists with where each
came from, and the files of guest/rootfs in enclo's source.
EOF
grep -v '^#' guest/extras.lock | awk '{ print $1, $2, $3, $4 }' >"$licenses/wolfi/EXTRAS"
# The image's own package database is the list, so it cannot drift from
# what the image holds.
tar -xOf "guest/out/cache/wolfi-rootfs-${vmm_dir#*-}.tar" usr/lib/apk/db/installed |
    awk '/^P:/ { p = substr($0, 3) } /^V:/ { v = substr($0, 3) } /^L:/ { print p, v, substr($0, 3) }' \
        >"$licenses/wolfi/PACKAGES"
[ -s "$licenses/wolfi/PACKAGES" ] || die "could not list the packages of the Wolfi image"

echo "==> the manifest"
"$tool" manifest "$stage" "$stage/share/enclo/files.sha256"
"$tool" sign "$stage/share/enclo/files.sha256"
"$tool" verify "$stage/share/enclo/files.sha256" "$stage"

dist=$repo/target/dist
mkdir -p "$dist"
rm -f "$dist/$name.tar.gz"
echo "==> $dist/$name.tar.gz"
# No extended attributes and no AppleDouble files, and root as the owner,
# whoever built it. The sparse template is packed, so tar sees no holes.
if [ "$platform" = darwin-arm64 ]; then
    COPYFILE_DISABLE=1 tar -czf "$dist/$name.tar.gz" \
        --no-xattrs --no-mac-metadata --uid 0 --gid 0 --uname root --gname wheel \
        -C "$work" "$name"
else
    tar -czf "$dist/$name.tar.gz" --owner=0 --group=0 --numeric-owner -C "$work" "$name"
fi

sha=$( (command -v sha256sum >/dev/null && sha256sum "$dist/$name.tar.gz") || shasum -a 256 "$dist/$name.tar.gz")
sha=${sha%% *}
size=$(wc -c <"$dist/$name.tar.gz" | tr -d ' ')
echo
echo "$name.tar.gz  $size bytes"
echo
echo "For the cask, or enclo deploy --artifact:"
echo
echo "  version \"$version\""
echo "  sha256 \"$sha\""
echo
echo "The root image goes on the release beside the tarball, where rootfs.json"
echo "in it says it is ($rootfs_url_base):"
echo
ls -l "$dist/$rootfs_name".zst.[0-9][0-9] | awk '{ print "  " $NF "  " $5 " bytes" }'
