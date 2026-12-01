//! What makes a release trustworthy, and what turns one into the directory
//! sandboxes run from.
//!
//! A release is built in CI and carries two signed checksum manifests, both
//! in the format `sha256sum` writes and checks:
//!
//! - `SHA256SUMS`, published beside the tarballs, lists the tarballs. It is
//!   what `enclo deploy` checks a Linux tarball against before it sends it
//!   to a host. See [`manifest`].
//! - `share/enclo/files.sha256`, inside each release tree, lists every file
//!   of that tree. It is what [`install`] checks when it copies a release
//!   to `~/.enclo/dist/<version>/` on first use.
//!
//! Each has a signature beside it, `<manifest>.sig`, an Ed25519 signature
//! by the release key. The public half of that key is compiled in, in
//! [`keys`]. Nothing here trusts a key it was handed at run time.
//!
//! The writable-disk template is a sparse file of 64 GiB that holds a few
//! megabytes. A release carries it packed, as `<name>.sparse`, and the copy
//! unpacks it. See [`sparse`].
//!
//! The binary of this crate, `enclo-release`, is the release tooling: it
//! makes keys, writes and signs manifests, and packs the template.
//! `scripts/release.sh` and the release workflow call it. The `enclo`
//! command links the library only.

pub mod install;
pub mod keys;
pub mod manifest;
pub mod sparse;

pub use install::Release;
pub use manifest::Manifest;
