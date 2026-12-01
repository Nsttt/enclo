//! An image reference as a person writes it, `python:3.12` or
//! `ghcr.io/owner/tool@sha256:...`, and what it means: a registry, a
//! repository in it, and a tag or a digest.
//!
//! The rules are Docker's: a first component with a dot or a colon in it,
//! or `localhost`, is a registry, and anything else is on Docker Hub, where
//! a name with no slash lives under `library/`. A reference with neither tag
//! nor digest means `latest`.
//!
//! What it leaves out: registry mirrors and the `docker.io` aliases other
//! than the two Docker Hub answers to.

use std::fmt;

use anyhow::{Result, bail};

/// Docker Hub's API host, which `docker.io` names stand for.
pub const DOCKER_HUB: &str = "registry-1.docker.io";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Reference {
    /// The host, with a port if there is one.
    pub registry: String,
    /// The path in it, such as `library/python`.
    pub repository: String,
    /// What it points at in the repository.
    pub target: Target,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Tag(String),
    /// `sha256:` and 64 hex digits.
    Digest(String),
}

impl Reference {
    pub fn parse(text: &str) -> Result<Reference> {
        let text = text.trim();
        if text.is_empty() || text.len() > 512 {
            bail!("an image reference is between 1 and 512 characters");
        }
        if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("{text:?} is not an image reference: it has a space or a control character");
        }
        let (rest, digest) = match text.split_once('@') {
            Some((rest, digest)) => (rest, Some(digest)),
            None => (text, None),
        };
        // A tag follows the last colon, unless that colon is in the
        // registry's host:port, which comes before the first slash.
        let last_slash = rest.rfind('/').map_or(0, |i| i + 1);
        let (name, tag) = match rest[last_slash..].rfind(':') {
            Some(i) => (&rest[..last_slash + i], Some(&rest[last_slash + i + 1..])),
            None => (rest, None),
        };
        let (registry, repository) = match name.split_once('/') {
            Some((first, path))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (first.to_owned(), path.to_owned())
            }
            _ => (DOCKER_HUB.to_owned(), name.to_owned()),
        };
        let registry = match registry.as_str() {
            "docker.io" | "index.docker.io" => DOCKER_HUB.to_owned(),
            _ => registry,
        };
        let repository = if registry == DOCKER_HUB && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };
        check_repository(&repository, text)?;
        let target = match (digest, tag) {
            (Some(digest), _) => {
                check_digest(digest)?;
                Target::Digest(digest.to_owned())
            }
            (None, Some(tag)) => {
                check_tag(tag, text)?;
                Target::Tag(tag.to_owned())
            }
            (None, None) => Target::Tag("latest".to_owned()),
        };
        Ok(Reference {
            registry,
            repository,
            target,
        })
    }

    /// The name a person would recognise, `python:3.12`, with Docker Hub's
    /// defaults left out.
    pub fn short(&self) -> String {
        let name = if self.registry == DOCKER_HUB {
            self.repository
                .strip_prefix("library/")
                .unwrap_or(&self.repository)
                .to_owned()
        } else {
            format!("{}/{}", self.registry, self.repository)
        };
        match &self.target {
            Target::Tag(tag) => format!("{name}:{tag}"),
            Target::Digest(digest) => format!("{name}@{digest}"),
        }
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.short())
    }
}

/// `sha256:` and 64 lowercase hex digits.
pub fn check_digest(digest: &str) -> Result<()> {
    match digest.strip_prefix("sha256:") {
        Some(hex)
            if hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            Ok(())
        }
        _ => bail!("{digest:?} is not a sha256 digest: sha256: and 64 lowercase hex digits"),
    }
}

fn check_tag(tag: &str, text: &str) -> Result<()> {
    let ok = !tag.is_empty()
        && tag.len() <= 128
        && tag
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !ok {
        bail!("{text:?} has a tag that is not one: {tag:?}");
    }
    Ok(())
}

fn check_repository(repository: &str, text: &str) -> Result<()> {
    let ok = !repository.is_empty()
        && repository.split('/').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && part.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        });
    if !ok {
        bail!(
            "{text:?} is not an image reference: a repository is lowercase letters, digits, and \
             . _ - between slashes"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> (String, String, Target) {
        let r = Reference::parse(text).unwrap();
        (r.registry, r.repository, r.target)
    }

    #[test]
    fn docker_hub_names_take_its_defaults() {
        assert_eq!(
            parsed("python:3.12"),
            (
                DOCKER_HUB.into(),
                "library/python".into(),
                Target::Tag("3.12".into())
            )
        );
        assert_eq!(
            parsed("alpine"),
            (
                DOCKER_HUB.into(),
                "library/alpine".into(),
                Target::Tag("latest".into())
            )
        );
        assert_eq!(
            parsed("docker.io/grafana/grafana:11.0.0"),
            (
                DOCKER_HUB.into(),
                "grafana/grafana".into(),
                Target::Tag("11.0.0".into())
            )
        );
        assert_eq!(
            Reference::parse("python:3.12").unwrap().short(),
            "python:3.12"
        );
    }

    #[test]
    fn other_registries_ports_and_digests() {
        let digest = format!("sha256:{}", "a".repeat(64));
        assert_eq!(
            parsed(&format!("ghcr.io/owner/tool@{digest}")),
            (
                "ghcr.io".into(),
                "owner/tool".into(),
                Target::Digest(digest.clone())
            )
        );
        assert_eq!(
            parsed("localhost:5000/dev/app:v1"),
            (
                "localhost:5000".into(),
                "dev/app".into(),
                Target::Tag("v1".into())
            )
        );
        assert_eq!(
            parsed("registry.example.com:443/app"),
            (
                "registry.example.com:443".into(),
                "app".into(),
                Target::Tag("latest".into())
            )
        );
        assert_eq!(
            Reference::parse(&format!("ghcr.io/owner/tool:v2@{digest}"))
                .unwrap()
                .target,
            Target::Digest(digest)
        );
    }

    #[test]
    fn what_is_not_a_reference_is_refused() {
        for bad in [
            "",
            "Python:3",
            "python:",
            "python:3 12",
            "python@sha256:abc",
            "a//b",
            "python:-x",
        ] {
            assert!(Reference::parse(bad).is_err(), "{bad:?} was accepted");
        }
    }
}
