//! A checksum manifest and its signature.
//!
//! The manifest is what `sha256sum` writes: one line per file, the hash in
//! lowercase hex, two spaces, and the file's path relative to the
//! manifest's directory. `sha256sum -c` and `shasum -a 256 -c` check it
//! without enclo. A name may not be absolute, may not have a `..` part, and
//! may appear once.
//!
//! The signature sits in `<manifest>.sig`, one line:
//!
//! ```text
//! enclo-signature-v1 <key id> <128 hex digits>
//! ```
//!
//! The 64 bytes are an Ed25519 signature over the manifest's bytes exactly
//! as they are on disk. The key id says which of the trusted keys to check
//! it with, so a rotation can sign with a new key while the old one is still
//! trusted.
//!
//! `enclo deploy` calls [`Manifest::verify`] on `SHA256SUMS` and then
//! [`Manifest::check`] on the tarball it is about to send.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

use anyhow::{Context, Result, bail};
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use sha2::{Digest, Sha256};

use crate::keys;

/// The first word of a signature line.
const SIGNATURE_TAG: &str = "enclo-signature-v1";

/// A manifest whose signature has been checked, or that was built here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    entries: BTreeMap<String, [u8; 32]>,
}

impl Manifest {
    /// Checks `signature` over `text` against the keys this build trusts,
    /// and only then reads the manifest.
    pub fn verify(text: &[u8], signature: &str) -> Result<Manifest> {
        Manifest::verify_with(text, signature, &keys::trusted()?)
    }

    /// The same, with the keys given.
    pub fn verify_with(text: &[u8], signature: &str, trusted: &[PublicKey]) -> Result<Manifest> {
        let line = signature.trim_end_matches('\n');
        let mut words = line.split(' ');
        let (Some(SIGNATURE_TAG), Some(id), Some(hex), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            bail!(
                "the signature is not one line of the form `{SIGNATURE_TAG} <key id> <signature>`"
            );
        };
        let Some(key) = trusted.iter().find(|key| keys::id(key) == id) else {
            bail!(
                "the manifest is signed with key {id}, which this enclo does not trust. It \
                 trusts {}",
                trusted.iter().map(keys::id).collect::<Vec<_>>().join(", ")
            );
        };
        let bytes = from_hex(hex)?;
        let signature = Signature::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("the signature is not 64 bytes"))?;
        if key.verify(text, &signature).is_err() {
            bail!("the manifest does not match its signature by key {id}");
        }
        let text = std::str::from_utf8(text).context("the manifest is not UTF-8")?;
        Manifest::parse(text)
    }

    /// Reads a manifest without checking any signature. For one this
    /// process made, or one that is about to be signed.
    pub fn parse(text: &str) -> Result<Manifest> {
        let mut entries = BTreeMap::new();
        for (number, line) in text.lines().enumerate() {
            let number = number + 1;
            if line.is_empty() {
                continue;
            }
            // `sha256sum` writes two spaces, or a space and a star for a file
            // it read in binary mode, which on these systems is the same.
            let (hex, name) = match (line.get(..64), line.get(64..66), line.get(66..)) {
                (Some(hex), Some("  " | " *"), Some(name)) => (hex, name),
                _ => bail!("line {number} of the manifest is not `<sha256>  <name>`"),
            };
            check_name(name).with_context(|| format!("line {number} of the manifest"))?;
            let hash: [u8; 32] = from_hex(hex)
                .with_context(|| format!("line {number} of the manifest"))?
                .try_into()
                .map_err(|_| anyhow::anyhow!("line {number} of the manifest"))?;
            if entries.insert(name.to_owned(), hash).is_some() {
                bail!("the manifest names {name} twice");
            }
        }
        if entries.is_empty() {
            bail!("the manifest lists no file");
        }
        Ok(Manifest { entries })
    }

    /// A manifest of the given names and hashes.
    pub fn from_entries(entries: impl IntoIterator<Item = (String, [u8; 32])>) -> Result<Manifest> {
        let mut map = BTreeMap::new();
        for (name, hash) in entries {
            check_name(&name)?;
            if map.insert(name.clone(), hash).is_some() {
                bail!("{name} is listed twice");
            }
        }
        Ok(Manifest { entries: map })
    }

    /// The manifest's text, as `sha256sum` writes it, sorted by name.
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        for (name, hash) in &self.entries {
            text.push_str(&to_hex(hash));
            text.push_str("  ");
            text.push_str(name);
            text.push('\n');
        }
        text
    }

    /// The names it lists, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn hash(&self, name: &str) -> Option<&[u8; 32]> {
        self.entries.get(name)
    }

    /// Checks that `bytes` are what the manifest lists under `name`.
    pub fn check_bytes(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let expected = self.expected(name)?;
        let actual: [u8; 32] = Sha256::digest(bytes).into();
        compare(name, expected, &actual)
    }

    /// Checks that the file at `path` is what the manifest lists under
    /// `name`.
    pub fn check(&self, name: &str, path: &Path) -> Result<()> {
        let expected = self.expected(name)?;
        let actual = sha256_file(path)?;
        compare(name, expected, &actual)
    }

    fn expected(&self, name: &str) -> Result<&[u8; 32]> {
        self.entries
            .get(name)
            .with_context(|| format!("the manifest does not list {name}"))
    }
}

fn compare(name: &str, expected: &[u8; 32], actual: &[u8; 32]) -> Result<()> {
    if expected != actual {
        bail!(
            "{name} has sha256 {}, and the signed manifest says {}",
            to_hex(actual),
            to_hex(expected)
        );
    }
    Ok(())
}

/// A name is a relative path that stays below the manifest's directory.
fn check_name(name: &str) -> Result<()> {
    let path = Path::new(name);
    let fine = !name.is_empty()
        && !name.contains('\n')
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    if !fine {
        bail!("{name:?} is not a relative path inside the release");
    }
    Ok(())
}

/// Signs `text` with the key whose 32-byte seed is given, and returns the
/// signature line, with its newline.
pub fn sign(text: &[u8], seed: &[u8; 32]) -> String {
    let pair = KeyPair::from_seed(Seed::new(*seed));
    let signature = pair.sk.sign(text, None);
    format!(
        "{SIGNATURE_TAG} {} {}\n",
        keys::id(&pair.pk),
        to_hex(signature.as_ref())
    )
}

/// The public key of a 32-byte seed.
pub fn public_key(seed: &[u8; 32]) -> PublicKey {
    KeyPair::from_seed(Seed::new(*seed)).pk
}

/// The SHA-256 of a file, read in pieces.
pub fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = file
            .read(&mut buffer)
            .with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize().into())
}

pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[usize::from(byte >> 4)] as char);
        text.push(DIGITS[usize::from(byte & 0xf)] as char);
    }
    text
}

pub fn from_hex(text: &str) -> Result<Vec<u8>> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        bail!("{text:?} is not hex: it has an odd number of digits");
    }
    bytes
        .chunks(2)
        .map(|pair| match (digit(pair[0]), digit(pair[1])) {
            (Some(high), Some(low)) => Ok(high << 4 | low),
            _ => bail!("{text:?} is not hex"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: [u8; 32] = [7; 32];
    const OTHER: [u8; 32] = [9; 32];

    fn text() -> String {
        let hash = |bytes: &[u8]| -> [u8; 32] { Sha256::digest(bytes).into() };
        Manifest::from_entries([
            ("bin/enclo".to_owned(), hash(b"enclo")),
            (
                "enclo-0.3.0-darwin-arm64.tar.gz".to_owned(),
                hash(b"tarball"),
            ),
        ])
        .unwrap()
        .to_text()
    }

    #[test]
    fn a_signed_manifest_verifies_with_its_key_and_lists_its_files() {
        let text = text();
        let signature = sign(text.as_bytes(), &SEED);
        assert!(signature.starts_with("enclo-signature-v1 "));
        let manifest =
            Manifest::verify_with(text.as_bytes(), &signature, &[public_key(&SEED)]).unwrap();
        assert_eq!(
            manifest.names().collect::<Vec<_>>(),
            ["bin/enclo", "enclo-0.3.0-darwin-arm64.tar.gz"]
        );
        manifest.check_bytes("bin/enclo", b"enclo").unwrap();
        let err = manifest.check_bytes("bin/enclo", b"other").unwrap_err();
        assert!(
            err.to_string().contains("the signed manifest says"),
            "{err}"
        );
        assert!(manifest.check_bytes("lib/missing", b"").is_err());
        // The text is what sha256sum writes.
        assert!(text.contains(&format!(
            "{}  bin/enclo\n",
            to_hex(&Sha256::digest(b"enclo"))
        )));
    }

    #[test]
    fn a_changed_manifest_or_an_unknown_key_is_refused() {
        let text = text();
        let signature = sign(text.as_bytes(), &SEED);
        let trusted = [public_key(&SEED)];

        let changed = text.replace("bin/enclo", "bin/evil!");
        let err = Manifest::verify_with(changed.as_bytes(), &signature, &trusted).unwrap_err();
        assert!(
            err.to_string().contains("does not match its signature"),
            "{err}"
        );

        let by_other = sign(text.as_bytes(), &OTHER);
        let err = Manifest::verify_with(text.as_bytes(), &by_other, &trusted).unwrap_err();
        assert!(
            err.to_string().contains("which this enclo does not trust"),
            "{err}"
        );

        // A signature by a trusted key's id, made with another key.
        let forged = by_other.replace(&keys::id(&public_key(&OTHER)), &keys::id(&trusted[0]));
        assert!(Manifest::verify_with(text.as_bytes(), &forged, &trusted).is_err());

        for bad in [
            "",
            "enclo-signature-v1 abc",
            "other x y",
            "enclo-signature-v1 a b c",
        ] {
            assert!(
                Manifest::verify_with(text.as_bytes(), bad, &trusted).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn names_that_leave_the_release_are_refused() {
        let hash = "a".repeat(64);
        for name in ["/etc/passwd", "../up", "a/../../b", "", "./x"] {
            let line = format!("{hash}  {name}\n");
            assert!(Manifest::parse(&line).is_err(), "{name:?}");
        }
        let twice = format!("{hash}  a\n{hash}  a\n");
        assert!(Manifest::parse(&twice).is_err());
        let binary_mode = format!("{hash} *a\n");
        assert!(Manifest::parse(&binary_mode).unwrap().hash("a").is_some());
        assert!(Manifest::parse("").is_err());
        assert!(Manifest::parse("short  a\n").is_err());
    }

    #[test]
    fn hex_goes_both_ways() {
        assert_eq!(to_hex(&[0, 1, 0xab, 0xff]), "0001abff");
        assert_eq!(from_hex("0001ABff").unwrap(), [0, 1, 0xab, 0xff]);
        assert!(from_hex("0").is_err());
        assert!(from_hex("0g").is_err());
    }
}
