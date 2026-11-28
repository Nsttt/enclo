#!/usr/bin/env bash
# Builds the release tarball the Homebrew cask installs:
#
#   scripts/release.sh
#
# It writes target/dist/enclo-<version>-darwin-arm64.tar.gz and prints its
# SHA-256, which is what the cask in the tap needs. The version is the
# workspace's, from Cargo.toml. Nothing is uploaded and nothing is tagged.
#
#   enclo-<version>-darwin-arm64/
#     LICENSE
#     VERSION                      the version and the commit it was built from
#     bin/enclo
#     libexec/enclo/enclo-shim     signed with the hypervisor entitlement
#     libexec/enclo/system.erofs   the guest agent
#     libexec/enclo/mkimage.sh     makes the two images below on install
#
# The tarball holds enclo's own code and nothing else. The Alpine root image
# and the sandbox disk template are made on the machine that installs it, by
# `mkimage.sh all`: it downloads Alpine's tarball from Alpine, and the cask
# hands it Homebrew's mkfs.erofs and mke2fs. libkrun comes from Homebrew
# too, and the shim is linked against the copy there.
#
# Only the macOS arm64 release is defined so far. The tree has to be clean,
# so the commit in VERSION says what was built.

set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"

die() {
    echo "scripts/release.sh: $*" >&2
    exit 1
}

[ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ] ||
    die "only the macOS arm64 release is defined so far, and this is $(uname -sm)"
[ -z "$(git status --porcelain)" ] ||
    die "the working tree has changes. Commit them first, so the release names the commit it was built from"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || die "could not read the version from Cargo.toml"
commit=$(git rev-parse HEAD)
name=enclo-$version-darwin-arm64

# A lock file that does not match Cargo.toml would be rewritten by the
# build, and the release would then hold dependencies no commit records.
cargo metadata --locked --format-version 1 >/dev/null ||
    die "Cargo.lock does not match Cargo.toml. Run \`cargo check\` and commit Cargo.lock first"

echo "==> building enclo $version at $commit"
# Rust keeps the paths of source files for its panic messages. Without this
# the binaries would carry the home directory of whoever built them. The
# flags differ from a plain build's, so cargo compiles everything again
# here, and again at the next `make`.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS="--remap-path-prefix=$cargo_home/registry/src=/cargo --remap-path-prefix=$repo=/enclo"
make guest shim cli
for binary in target/release/enclo target/release/enclo-shim \
    target/aarch64-unknown-linux-musl/release/enclo-agent; do
    # grep reads the file itself. With `strings` in front, grep -q would
    # close the pipe at the first match and pipefail would hide the match.
    if LC_ALL=C grep -a -q -F -e "$HOME" -e "$repo" "$binary"; then
        die "$binary still holds a path under $HOME"
    fi
done

[ -z "$(git status --porcelain)" ] ||
    die "the build changed tracked files, so $commit is not what was built: $(git status --porcelain | head -n 3)"

shim=$repo/target/release/enclo-shim
cli=$repo/target/release/enclo
[ "$("$cli" version)" = "enclo $version" ] ||
    die "$cli says \"$("$cli" version)\", expected \"enclo $version\""
# The cask does not sign anything, so the shim has to arrive signed.
entitlements=$(codesign -d --entitlements - "$shim" 2>&1) ||
    die "$shim is not signed"
case $entitlements in
    *com.apple.security.hypervisor*) ;;
    *) die "$shim is signed without the hypervisor entitlement" ;;
esac
# A release shim loads libkrun from Homebrew's stable path, which a cask
# that depends on the libkrun formula can count on. A path with a version in it would
# break at the next upgrade.
otool -L "$shim" | grep -q '/opt/homebrew/opt/libkrun/lib/libkrun\.1\.dylib' ||
    die "$shim does not link /opt/homebrew/opt/libkrun/lib/libkrun.1.dylib: $(otool -L "$shim" | grep -i krun)"

dist=$repo/target/dist
stage=$dist/$name
rm -rf "$stage" "$dist/$name.tar.gz"
mkdir -p "$stage/bin" "$stage/libexec/enclo"
install -m 0644 LICENSE "$stage/LICENSE"
printf 'enclo %s\ncommit %s\n' "$version" "$commit" >"$stage/VERSION"
install -m 0755 "$cli" "$stage/bin/enclo"
install -m 0755 "$shim" "$stage/libexec/enclo/enclo-shim"
install -m 0644 guest/out/system.erofs "$stage/libexec/enclo/system.erofs"
install -m 0755 guest/mkimage.sh "$stage/libexec/enclo/mkimage.sh"

# `install` copies the file and keeps the signature inside it. Check the
# copy, since that is the one that ships.
codesign --verify "$stage/libexec/enclo/enclo-shim" ||
    die "the staged shim's signature does not verify"

echo "==> $dist/$name.tar.gz"
# No extended attributes and no AppleDouble files, and root as the owner,
# whoever built it.
COPYFILE_DISABLE=1 tar -czf "$dist/$name.tar.gz" \
    --no-xattrs --no-mac-metadata --uid 0 --gid 0 --uname root --gname wheel \
    -C "$dist" "$name"
rm -rf "$stage"

sha=$(shasum -a 256 "$dist/$name.tar.gz" | cut -d' ' -f1)
size=$(wc -c <"$dist/$name.tar.gz" | tr -d ' ')
echo
echo "$name.tar.gz  $size bytes"
echo
echo "For the cask:"
echo
echo "  version \"$version\""
echo "  sha256 \"$sha\""
