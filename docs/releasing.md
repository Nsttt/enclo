# Releasing enclo

A release is one tarball per platform, built by `scripts/release.sh` and
signed with the release key: macOS arm64, and Linux x86-64, which `enclo
deploy` installs on a server and a person can install by hand.

## What a release holds

```text
enclo-<version>-darwin-arm64/
  LICENSE  VERSION
  bin/enclo
  libexec/enclo-shim                    ad-hoc signed, hypervisor entitlement
  lib/libkrun.2.dylib                   our builds, @rpath install names
  lib/libkrunfw.6.dylib
  share/enclo/system.erofs              the guest agent
  share/enclo/rootfs.json               the pin of the root image, published beside it
  share/enclo/sandbox-template.ext4.sparse
  share/enclo/files.sha256              every file above, and its signature
  share/enclo/files.sha256.sig
  share/licenses/                       libkrun, libkrunfw and its kernel source,
                                        and Wolfi's packages with their licences
```

Beside each tarball the release has the root image sandboxes boot, for that
platform's architecture, compressed with zstd and cut into parts under
GitHub's 2 GiB limit for an asset:

```text
enclo-rootfs-<version>-aarch64.erofs.zst.00   about 1.9 GB
enclo-rootfs-<version>-aarch64.erofs.zst.01   the rest
```

The image is Wolfi with languages, Docker and coding agents in it, about
4 GB, which is too much to download with every install and every
upgrade. `share/enclo/rootfs.json` pins it instead: its SHA-256 and size,
and each part's URL, size and SHA-256. The signed manifest covers the pin.
The first sandbox that needs the image downloads the parts, checks each,
decompresses them and checks the image, into `~/.enclo/data/rootfs/`, by
its checksum. A release that pins the same image downloads nothing.
`scripts/pack-rootfs.sh` makes the parts and the pin, and
`ENCLO_ROOTFS_URL_BASE` says where they will be published, by default the
`v<version>` release of `Nsttt/homebrew-enclo`.

Nothing else is downloaded or built at install time. On first use `enclo` copies
the runtime to `~/.enclo/dist/<version>/`, checks each file against the
signed manifest, and runs sandboxes from the copy, so an upgrade never
removes a file a running sandbox uses. D29 in the
[decision log](design/09-decisions.md) has the reasons.

`scripts/build-vmm.sh` builds the two libraries from pinned sources:
libkrun 2 from a pinned commit of its main branch, and libkrunfw 6 from
the prebuilt kernel bundle its project publishes for macOS builders. It
needs Rust with the aarch64-unknown-linux-musl target and the Command Line
Tools, and nothing from Homebrew. `guest/build.sh` builds the
images, and needs Homebrew's `erofs-utils`, `e2fsprogs`, `apko` and `zstd`
on the machine that builds a release, not on the machines that install one.
The Wolfi image is built from the packages `guest/wolfi.lock` pins, and the
coding agents and Kotlin that Wolfi does not package from the downloads
`guest/extras.lock` pins, so a release holds the versions that were
committed. `guest/extras.sh lock` takes each vendor's latest release. `share/licenses/wolfi/PACKAGES`
lists each of them with its licence, taken from the image's own package
database. To ship newer Wolfi packages, run `guest/mkimage.sh lock` and
commit the lock before building the release.

## The Linux release

`enclo-<version>-linux-x86_64.tar.gz` has the same tree with `lib/libkrun.so.2`
and `lib/libkrunfw.so.6`, which the shim finds through the rpath
`$ORIGIN/../lib`, and an `install.sh` at its top:

```sh
tar -xzf enclo-<version>-linux-x86_64.tar.gz
./enclo-<version>-linux-x86_64/install.sh     # ~/.local, or /usr/local as root
```

It runs where glibc is 2.34 or newer: Debian 12, Ubuntu 22.04, RHEL 9 and
later. `scripts/release.sh` builds `enclo` and the shim with
`cargo zigbuild --target x86_64-unknown-linux-gnu.2.34`, so the machine
that builds it can be newer, and refuses a binary that asks for a newer
glibc. That machine needs `cargo-zigbuild`, `zig`, `patchelf`, and
`erofs-utils`, `e2fsprogs`, `zstd` and apko for the guest images.
`scripts/install-apko.sh` installs that apko.

## Making a release

1. Set the version in `Cargo.toml`, run `cargo check` so `Cargo.lock`
   follows, and commit.
2. Tag the commit `v<version>` and push the tag. The `ci` workflow's
   `release-macos` and `release-linux` jobs build the two tarballs, sign
   their manifests with the release key, unpack them, check the shim
   (on macOS its signature and entitlement, on Linux that it loads the
   bundled libkrun), and upload them with their root image parts as the
   `enclo-darwin-arm64` and `enclo-linux-x86_64` artifacts.
3. Download the artifacts and boot each one: unpack it, set `ENCLO_HOME`
   to an empty directory, and run `bin/enclo doctor` and a command with
   `bin/enclo run`. The macOS one on a Mac, where the confinement line
   says the bundled libkrun ran; the Linux one on a Linux x86-64 machine
   with KVM, such as `enclo-dev`. Every line is `ok`. CI cannot boot a
   sandbox, so this step is the one that does. The pin names URLs that
   step 4 publishes, so put the image where a download would, first:

   ```sh
   sum=$(jq -r .sha256 enclo-<version>-<platform>/share/enclo/rootfs.json)
   mkdir -p "$ENCLO_HOME/data/rootfs"
   cat enclo-rootfs-<version>-<arch>.erofs.zst.* | zstd -d \
       >"$ENCLO_HOME/data/rootfs/rootfs-$sum.erofs"
   ```

   Then, once step 4 is done, `enclo image pull default` with another
   empty `ENCLO_HOME` checks the download itself.
4. Publish them: a release `v<version>` on `Nsttt/homebrew-enclo` with both
   tarballs and every root image part attached, since `enclo deploy`
   downloads the Linux tarball from there and every install downloads its
   image from there, and the cask's `version` and `sha256` changed to match the macOS
   one, which `scripts/release.sh` prints. The cask template is
   `packaging/homebrew/enclo.rb`. The same files, with a `SHA256SUMS`, go
   on the `v<version>` release of `Nsttt/enclo`.

To build a release for a tag again, or for a tag made before a release
job existed, start the workflow by hand from `main` and name the tag. The
tests run on `main`, and only the platforms asked for are built:

```sh
gh workflow run ci --ref main -f ref=v0.3.0 -f release=linux
```

A release built by hand, with no `ENCLO_RELEASE_SIGNING_KEY` set, is signed
with a key made for that one build, and its binaries trust that key and no
other. It works on the machine it was made for and is not for
publishing. `ENCLO_RELEASE_DIRTY=1` builds from a tree with changes and
says so in `VERSION`.

## The release key

An Ed25519 key. Its public half is in `crates/enclo-release/src/keys.rs`,
compiled into every `enclo`. Its private half exists in one place: the
GitHub Actions secret `ENCLO_RELEASE_SIGNING_KEY` of `Nsttt/enclo`, which
only the release job reads. It was made on 1 December 2026 with
`enclo-release keygen`, stored with `gh secret set`, and the file it was
written to was deleted. Its id is `6aa53c49c0560130`.

To rotate it:

1. `cargo run -p enclo-release -- keygen <file>` on a trusted machine. It
   prints the new public key and its id.
2. Add the public key at the top of `RELEASE_KEYS` in `keys.rs`, keeping
   the old one, and release that version signed with the old key. Every
   installed `enclo` that upgrades to it then trusts both.
3. `gh secret set ENCLO_RELEASE_SIGNING_KEY -R Nsttt/enclo < <file>`, then
   delete the file.
4. Release the next version signed with the new key. Once no supported
   version needs the old key, take it out of `RELEASE_KEYS`.

If the private key leaks, do the same at once, and say in the release
notes which releases were signed with which key.
