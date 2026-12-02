//! OCI images, pulled from a registry and built into the read-only EROFS
//! root image a sandbox boots.
//!
//! - [`reference`] reads `python:3.12` and the like.
//! - [`registry`] resolves a reference to the manifest for the guest's
//!   architecture and downloads blobs with their digests checked.
//! - [`flatten`] applies the layers, whiteouts and all, into one tar stream.
//! - [`store`] holds the blob cache and the built images under the data
//!   directory, and is what the daemon calls.
//! - [`remote`] downloads enclo's own root image, which a release pins
//!   instead of carrying.
//!
//! 03-storage in the design documents is the specification.

pub mod flatten;
pub mod reference;
pub mod registry;
pub mod remote;
pub mod store;

pub use store::{Config, Image, Store, oci_arch};
