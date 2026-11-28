//! Sandbox ids: `sb_` and eight characters from an alphabet without the
//! letters and digits that are easy to misread.
//!
//! An id becomes a directory name. So every id that arrives from outside,
//! whether from a command line, a harness or a directory listing, goes
//! through [`SandboxId::parse`] before it is used, and the only way to hold a
//! [`SandboxId`] is to have passed that check. The word `current` is not an
//! id. `store::resolve` turns it into one.

use std::fmt;
use std::fs::File;
use std::io::Read;

use anyhow::{Context, Result, bail};

pub const PREFIX: &str = "sb_";
/// No `i`, `l`, `o`, `0` or `1`.
pub const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
pub const RANDOM_CHARS: usize = 8;

/// An id of the right shape. It says nothing about whether the sandbox exists.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SandboxId(String);

impl SandboxId {
    /// Accepts exactly `sb_` followed by eight characters of the alphabet.
    pub fn parse(text: &str) -> Result<SandboxId> {
        let well_formed = text
            .strip_prefix(PREFIX)
            .is_some_and(|rest| rest.len() == RANDOM_CHARS && rest.bytes().all(in_alphabet));
        if !well_formed {
            bail!(
                "{:?} is not a sandbox id. An id looks like sb_k3m9x2pq, and `current` \
                 stands for the last sandbox created",
                shown(text)
            );
        }
        Ok(SandboxId(text.to_owned()))
    }

    /// A new id from the operating system's random source.
    pub fn generate() -> Result<SandboxId> {
        let mut source = File::open("/dev/urandom").context("opening /dev/urandom")?;
        let mut id = String::from(PREFIX);
        // 248 is the largest multiple of the alphabet's 31 characters that
        // fits in a byte. Bytes at or above it are thrown away, so every
        // character is equally likely.
        let fair = (256 / ALPHABET.len() * ALPHABET.len()) as u8;
        let mut buf = [0u8; 16];
        while id.len() < PREFIX.len() + RANDOM_CHARS {
            source
                .read_exact(&mut buf)
                .context("reading /dev/urandom")?;
            for &byte in &buf {
                if byte < fair && id.len() < PREFIX.len() + RANDOM_CHARS {
                    id.push(ALPHABET[byte as usize % ALPHABET.len()] as char);
                }
            }
        }
        Ok(SandboxId(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SandboxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn in_alphabet(byte: u8) -> bool {
    ALPHABET.contains(&byte)
}

/// A rejected id, made safe to print: it can come from a harness or a file,
/// so it is cut short and its control characters are dropped.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(40).collect()
}

/// The name of a sandbox, which works wherever its id does: a lowercase
/// letter, then up to 31 lowercase letters, digits and hyphens, not ending
/// in a hyphen. `current` and `all` are words of the command line and not
/// names. A name has no underscore, so it is never an id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

/// The longest a name may be.
pub const MAX_NAME: usize = 32;

impl Name {
    pub fn parse(text: &str) -> Result<Name> {
        let bytes = text.as_bytes();
        let well_formed = !bytes.is_empty()
            && bytes.len() <= MAX_NAME
            && bytes[0].is_ascii_lowercase()
            && bytes
                .iter()
                .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !text.ends_with('-');
        if !well_formed {
            bail!(
                "{:?} is not a sandbox name. A name is a lowercase letter, then up to {} \
                 lowercase letters, digits and hyphens, not ending in a hyphen, such as dev or \
                 web-2",
                shown(text),
                MAX_NAME - 1
            );
        }
        if text == "current" || text == "all" {
            bail!("{text:?} is a word of the command line, and cannot be a sandbox's name");
        }
        Ok(Name(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_their_grammar_and_are_never_ids() {
        for good in ["dev", "web-2", "a", "x1", &"a".repeat(32)] {
            assert!(Name::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "Dev",
            "2dev",
            "-dev",
            "dev-",
            "dev_1",
            "d.v",
            "dé",
            "sb_k3m9x2pq",
            "current",
            "all",
            &"a".repeat(33),
        ] {
            assert!(Name::parse(bad).is_err(), "{bad}");
        }
        // An id never parses as a name, and a name never as an id.
        let id = SandboxId::generate().unwrap();
        assert!(Name::parse(id.as_str()).is_err());
        assert!(SandboxId::parse("dev").is_err());
    }

    #[test]
    fn a_well_formed_id_is_accepted() {
        let id = SandboxId::parse("sb_k3m9x2pq").unwrap();
        assert_eq!(id.as_str(), "sb_k3m9x2pq");
        assert_eq!(id.to_string(), "sb_k3m9x2pq");
    }

    #[test]
    fn anything_else_is_refused() {
        let bad = [
            "",
            "current",
            "sb_",
            "sb_k3m9x2p",
            "sb_k3m9x2pqq",
            "k3m9x2pqsb_",
            "SB_k3m9x2pq",
            "sb_K3m9x2pq",
            // Characters left out of the alphabet.
            "sb_k3m9x2pi",
            "sb_k3m9x2pl",
            "sb_k3m9x2po",
            "sb_k3m9x2p0",
            "sb_k3m9x2p1",
            // Anything that could step out of the sandboxes directory.
            "..",
            "sb_../../ab",
            "sb_k3m9/2pq",
            "sb_k3m9x2pq/",
            "/sb_k3m9x2pq",
            "sb_k3m9x2pq\n",
            " sb_k3m9x2pq",
            "sb_k3m9x2p\0",
            "sb_k3m9x2pé",
        ];
        for text in bad {
            assert!(SandboxId::parse(text).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn a_rejected_id_is_cleaned_before_it_is_shown() {
        let hostile = format!("\x1b[2J{}", "x".repeat(500));
        let text = format!("{:#}", SandboxId::parse(&hostile).unwrap_err());
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(text.len() < 300, "{}", text.len());
    }

    #[test]
    fn generated_ids_are_well_formed_and_differ() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let id = SandboxId::generate().unwrap();
            assert_eq!(SandboxId::parse(id.as_str()).unwrap(), id);
            seen.insert(id);
        }
        // 31^8 ids: two hundred draws that collide mean a broken generator.
        assert_eq!(seen.len(), 200);
    }
}
