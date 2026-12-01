//! The keys a release manifest may be signed with.
//!
//! The private half of the release key exists in one place: the GitHub
//! Actions secret `ENCLO_RELEASE_SIGNING_KEY` of the `Nsttt/enclo`
//! repository, which only the release workflow reads. It was generated with
//! `enclo-release keygen`, set with `gh secret set`, and the file it was
//! written to was deleted. docs/releasing.md says how to rotate it.
//!
//! A key is named by its id: the first eight bytes of the SHA-256 of the
//! public key, in hex. A signature names the id of the key that made it.
//!
//! Rotation needs a release that trusts both keys. So this is a list, and
//! the CLI accepts a manifest signed by any key on it.
//!
//! A build can be told to trust one other key instead, by setting
//! `ENCLO_RELEASE_PUBLIC_KEY` to its hex when it is compiled.
//! `scripts/release.sh` does that for a release built by hand, which it
//! signs with a key it makes for that one build. Such a binary trusts that
//! key alone, and not the release key.

use anyhow::{Result, bail};
use ed25519_compact::PublicKey;
use sha2::{Digest, Sha256};

/// The public halves of the release keys, in hex, newest first.
pub const RELEASE_KEYS: &[&str] = &[
    // Made on 1 December 2026. Key id 6aa53c49c0560130.
    "8eb18e081825545efdd647a50244b092b5331975b6958c0a8e93d018415f161d",
];

/// What a build was told to trust instead, if anything.
const OVERRIDE: Option<&str> = option_env!("ENCLO_RELEASE_PUBLIC_KEY");

/// The keys this build trusts.
pub fn trusted() -> Result<Vec<PublicKey>> {
    match OVERRIDE.filter(|key| !key.is_empty()) {
        Some(key) => Ok(vec![parse(key)?]),
        None => RELEASE_KEYS.iter().map(|key| parse(key)).collect(),
    }
}

/// Whether this build trusts a key of its own instead of the release key.
pub fn is_overridden() -> bool {
    OVERRIDE.is_some_and(|key| !key.is_empty())
}

/// A public key from its 64 hex digits.
pub fn parse(hex: &str) -> Result<PublicKey> {
    let bytes = crate::manifest::from_hex(hex.trim())?;
    match PublicKey::from_slice(&bytes) {
        Ok(key) => Ok(key),
        Err(_) => bail!("{hex:?} is not an Ed25519 public key"),
    }
}

/// The id a signature names a key by.
pub fn id(key: &PublicKey) -> String {
    let digest = Sha256::digest(key.as_ref());
    crate::manifest::to_hex(&digest[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_compiled_keys_parse() {
        let keys = trusted().unwrap();
        assert!(!keys.is_empty());
        for key in RELEASE_KEYS {
            assert_eq!(key.len(), 64, "{key}");
            assert_eq!(id(&parse(key).unwrap()).len(), 16);
        }
    }

    #[test]
    fn a_key_that_is_not_one_is_refused() {
        assert!(parse("00").is_err());
        assert!(parse("zz").is_err());
        assert!(parse(&"0".repeat(63)).is_err());
    }
}
