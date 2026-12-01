#!/usr/bin/env bash
# Builds a release: one self-contained tarball for this platform.
#
#   scripts/release.sh
#
# It writes target/dist/enclo-<version>-darwin-arm64.tar.gz and prints its
# SHA-256, which is what the Homebrew cask needs. The version is the
# workspace's, from Cargo.toml. Nothing is uploaded and nothing is tagged.
#
#   enclo-<version>-darwin-arm64/
#     LICENSE  VERSION
#     bin/enclo
#     libexec/enclo-shim                    signed with the hypervisor entitlement
#     lib/libkrun.1.dylib                   the project's own builds, found by the
#     lib/libkrunfw.5.dylib                 shim at @loader_path/../lib
#     share/enclo/system.erofs              the guest agent
#     share/enclo/rootfs.erofs              Alpine, the image sandboxes boot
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
# The manifest is signed with the release key when ENCLO_RELEASE_SIGNING_KEY
# holds it, which only the release workflow has. Without it, this makes a
# key for this one build, compiles its public half into the binary with
# ENCLO_RELEASE_PUBLIC_KEY, and signs with it, so a release built by hand
# works and trusts nothing but itself. That key is deleted at the end.
#
# The tree has to be clean, so the commit in VERSION says what was built.
# ENCLO_RELEASE_DIRTY=1 builds anyway and says "dirty" in VERSION, for
# trying this script out. Builds go to target/dist-build, so a release
# build does not replace what `make` built in target/release.
#
# What it leaves out: a pinned mkfs.erofs, which comes with OCI images, and
# the Linux release, which milestone 2 adds.

set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"

die() {
    echo "scripts/release.sh: $*" >&2
    exit 1
}

[ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ] ||
    die "only the macOS arm64 release is defined so far, and this is $(uname -sm)"
dirty=
if [ -n "$(git status --porcelain)" ]; then
    [ "${ENCLO_RELEASE_DIRTY:-}" = 1 ] ||
        die "the working tree has changes. Commit them first, so the release names the commit it was built from"
    dirty=" dirty"
fi

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || die "could not read the version from Cargo.toml"
commit=$(git rev-parse HEAD)
name=enclo-$version-darwin-arm64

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
if [ -n "${ENCLO_RELEASE_SIGNING_KEY:-}" ]; then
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
vmm=$repo/guest/out/vmm/darwin-aarch64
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
LIBKRUN_LIB_DIR=$vmm/lib LIBKRUNFW_LIB_DIR=$vmm/lib \
    cargo build --release --locked -p enclo-cli -p enclo-shim
shim=$CARGO_TARGET_DIR/release/enclo-shim
cli=$CARGO_TARGET_DIR/release/enclo
# Whether a binary still names a path of this machine. grep reads the file
# itself: with `strings` in front, grep -q would close the pipe at the first
# match and pipefail would hide the match.
holds_home() {
    LC_ALL=C grep -a -q -F -e "$HOME" -e "$repo" "$1"
}
# The shim is checked once its rpath is the release's.
for binary in "$cli" "$repo/target/aarch64-unknown-linux-musl/release/enclo-agent"; do
    ! holds_home "$binary" || die "$binary still holds a path under $HOME"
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
install -m 0755 "$shim" "$stage/libexec/enclo-shim"
install -m 0755 "$vmm/lib/libkrun.1.dylib" "$vmm/lib/libkrunfw.5.dylib" "$stage/lib/"

# The shim was linked against the libraries in $vmm/lib, whose install
# names are already @rpath/..., and the build added that directory as an
# rpath. A release finds them beside itself and nowhere else.
for rpath in $(otool -l "$stage/libexec/enclo-shim" | awk '/cmd LC_RPATH/ { getline; getline; print $2 }'); do
    install_name_tool -delete_rpath "$rpath" "$stage/libexec/enclo-shim"
done
install_name_tool -add_rpath @loader_path/../lib "$stage/libexec/enclo-shim"
otool -L "$stage/libexec/enclo-shim" | grep -q '@rpath/libkrun\.1\.dylib' ||
    die "the shim does not link @rpath/libkrun.1.dylib: $(otool -L "$stage/libexec/enclo-shim" | grep -i krun)"
[ "$(otool -l "$stage/libexec/enclo-shim" | awk '/cmd LC_RPATH/ { getline; getline; print $2 }')" = @loader_path/../lib ] ||
    die "the shim's rpaths are not just @loader_path/../lib"
for binary in "$stage/libexec/enclo-shim" "$stage/lib/libkrun.1.dylib" "$stage/lib/libkrunfw.5.dylib"; do
    ! holds_home "$binary" || die "$binary still holds a path under $HOME"
done
# Changing the load commands breaks the signature, and the shim needs the
# hypervisor entitlement in a signature of its own anyway.
scripts/sign-macos.sh "$stage/libexec/enclo-shim"
codesign -d --entitlements - "$stage/libexec/enclo-shim" 2>&1 | grep -q com.apple.security.hypervisor ||
    die "the staged shim is signed without the hypervisor entitlement"
for file in "$stage/libexec/enclo-shim" "$stage/lib/libkrun.1.dylib" "$stage/lib/libkrunfw.5.dylib" \
    "$stage/bin/enclo"; do
    codesign --verify "$file" || die "$file's signature does not verify"
done

install -m 0644 guest/out/system.erofs "$stage/share/enclo/system.erofs"
install -m 0644 guest/out/rootfs.erofs "$stage/share/enclo/rootfs.erofs"
"$tool" pack-sparse guest/out/sandbox-template.ext4 \
    "$stage/share/enclo/sandbox-template.ext4.sparse"

# What the tarball bundles, and under which licence: libkrun is
# Apache-2.0, libkrunfw is LGPL-2.1 and holds a GPL-2.0 Linux kernel, whose
# source a binary has to come with, and Alpine is a collection of its own.
licenses=$stage/share/licenses
mkdir -p "$licenses/libkrun" "$licenses/libkrunfw" "$licenses/alpine"
tar -xzOf "guest/out/cache/libkrun-$(sed -n 's/^libkrun //p' "$vmm/VERSIONS").tar.gz" \
    "libkrun-$(sed -n 's/^libkrun //p' "$vmm/VERSIONS")/LICENSE" >"$licenses/libkrun/LICENSE"
cp "$vmm/LICENSE-LGPL-2.1-only" "$vmm/LICENSE-GPL-2.0-only" "$licenses/libkrunfw/"
cat >"$licenses/libkrunfw/SOURCE" <<EOF
lib/libkrunfw.5.dylib is libkrunfw $(sed -n 's/^libkrunfw //p' "$vmm/VERSIONS"), built from the kernel
bundle the libkrunfw project publishes for macOS. It contains a Linux
kernel, under GPL-2.0, built from this source:

  $(sed -n 's/^kernel source //p' "$vmm/VERSIONS")

and the libkrunfw source of the same version:

  https://github.com/libkrun/libkrunfw/archive/refs/tags/v$(sed -n 's/^libkrunfw //p' "$vmm/VERSIONS").tar.gz
EOF
cat >"$licenses/alpine/SOURCE" <<'EOF'
share/enclo/rootfs.erofs is the Alpine Linux minirootfs, unchanged. Each
package in it is under its own licence; /lib/apk/db/installed in the image
lists them. Alpine's sources are at https://gitlab.alpinelinux.org/alpine.
EOF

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
COPYFILE_DISABLE=1 tar -czf "$dist/$name.tar.gz" \
    --no-xattrs --no-mac-metadata --uid 0 --gid 0 --uname root --gname wheel \
    -C "$work" "$name"

sha=$(shasum -a 256 "$dist/$name.tar.gz" | cut -d' ' -f1)
size=$(wc -c <"$dist/$name.tar.gz" | tr -d ' ')
echo
echo "$name.tar.gz  $size bytes"
echo
echo "For the cask:"
echo
echo "  version \"$version\""
echo "  sha256 \"$sha\""
