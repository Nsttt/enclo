#!/usr/bin/env bash
# Packs the root image for a release, which pins it instead of carrying it.
#
#   scripts/pack-rootfs.sh IMAGE OUT_DIR URL_BASE NAME
#
# Compresses IMAGE, guest/out/rootfs.erofs, with zstd, cuts the result into
# parts that fit a GitHub release asset, and writes them to OUT_DIR as
# NAME.zst.00, NAME.zst.01 and so on. Then it writes OUT_DIR/rootfs.json,
# the pin: the image's size and SHA-256, and each part's URL, URL_BASE/
# followed by its name, with its size and SHA-256. The release tree carries
# the pin, its signed manifest covers it, and `enclo` downloads the parts
# the first time a sandbox needs the image. enclo-image's remote.rs reads
# it.
#
# URL_BASE is where the parts are published, such as
# https://github.com/Nsttt/homebrew-enclo/releases/download/v0.4.0.

set -euo pipefail

die() {
    echo "scripts/pack-rootfs.sh: $*" >&2
    exit 1
}

[ $# -eq 4 ] || die "usage: scripts/pack-rootfs.sh IMAGE OUT_DIR URL_BASE NAME"
image=$1 out=$2 url_base=${3%/} name=$4
[ -f "$image" ] || die "$image is missing. Run guest/build.sh"
command -v zstd >/dev/null || die "zstd not found. On macOS: brew install zstd"
case $url_base in
    https://* | http://127.0.0.1* | http://localhost*) ;;
    *) die "URL_BASE must be https, got $url_base" ;;
esac

# GitHub takes assets of up to 2 GiB. A margin below that.
PART_BYTES=$((1900 * 1024 * 1024))

sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

size_of() {
    wc -c <"$1" | tr -d ' '
}

mkdir -p "$out"
rm -f "$out/$name".zst "$out/$name".zst.[0-9][0-9] "$out/rootfs.json"
# -10 takes a third off the LZ4 in the image for seconds of work, and the
# guest kernel reads only LZ4, so the image itself stays as it is.
zstd -T0 -10 -q -f "$image" -o "$out/$name.zst"
split -b "$PART_BYTES" -d -a 2 "$out/$name.zst" "$out/$name.zst."
rm -f "$out/$name.zst"

parts=
for part in "$out/$name".zst.[0-9][0-9]; do
    file=$(basename "$part")
    [ -z "$parts" ] || parts="$parts,"
    parts="$parts
    {\"url\": \"$url_base/$file\", \"sha256\": \"$(sha256 "$part")\", \"size\": $(size_of "$part")}"
done
cat >"$out/rootfs.json" <<EOF
{
  "format": 1,
  "sha256": "$(sha256 "$image")",
  "size": $(size_of "$image"),
  "compression": "zstd",
  "parts": [$parts
  ]
}
EOF
echo "==> $(ls "$out/$name".zst.[0-9][0-9] | wc -l | tr -d ' ') parts of $name.zst in $out"
