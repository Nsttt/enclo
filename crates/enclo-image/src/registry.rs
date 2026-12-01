//! A client of the OCI distribution API, enough to pull a public image:
//! resolve a reference to the manifest for one architecture, and download
//! blobs with their digests checked.
//!
//! Registries answer anonymous pulls with a 401 that names a token
//! service, as Docker Hub and ghcr.io do. The client asks that service for
//! a pull token for the repository and sends it from then on. A redirect to
//! a blob store drops the token, which the store does not want.
//!
//! What it leaves out: credentials for private images, mirrors, and
//! resuming a download that was cut: a cut download starts again.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::reference::{Reference, Target, check_digest};

pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
/// The most a manifest or an index may be. Real ones are a few KiB.
const MANIFEST_LIMIT: u64 = 4 << 20;
/// How long a request may take to start answering.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// A blob, as a manifest names it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: String,
    pub size: u64,
}

/// An image manifest: one architecture's config and layers.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    #[serde(default)]
    pub media_type: Option<String>,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    manifests: Vec<IndexEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    media_type: Option<String>,
    digest: String,
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    architecture: String,
    os: String,
    #[serde(default)]
    variant: Option<String>,
}

/// What resolving a reference found.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// The digest of the manifest for the architecture asked for. This is
    /// what names the image: one tag can be a different image tomorrow.
    pub digest: String,
    pub manifest: Manifest,
}

pub struct Client {
    agent: ureq::Agent,
    /// Pull tokens, by registry and repository.
    tokens: Mutex<HashMap<(String, String), String>>,
}

impl Default for Client {
    fn default() -> Client {
        Client::new()
    }
}

impl Client {
    pub fn new() -> Client {
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(RESPONSE_TIMEOUT))
            .http_status_as_error(false)
            .user_agent(concat!("enclo/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Client {
            agent,
            tokens: Mutex::new(HashMap::new()),
        }
    }

    /// The manifest of `reference` for `arch`, which is an OCI
    /// architecture name: `arm64` or `amd64`.
    pub fn resolve(&self, reference: &Reference, arch: &str) -> Result<Resolved> {
        let wanted = match &reference.target {
            Target::Tag(tag) => tag.clone(),
            Target::Digest(digest) => digest.clone(),
        };
        let (media_type, body) = self.manifest(reference, &wanted)?;
        let mut digest = format!("sha256:{}", sha256_hex(&body));
        if let Target::Digest(asked) = &reference.target {
            if *asked != digest {
                bail!("the registry sent a manifest for {asked} whose digest is {digest}");
            }
        }
        let body =
            if is_index(&media_type, &body) {
                let index: Index = serde_json::from_slice(&body)
                    .with_context(|| format!("{reference} has an index that does not parse"))?;
                let chosen = pick(&index, arch).ok_or_else(|| {
                let has: Vec<String> = index
                    .manifests
                    .iter()
                    .filter_map(|m| m.platform.as_ref())
                    .filter(|p| p.os == "linux" && p.architecture != "unknown")
                    .map(|p| match &p.variant {
                        Some(variant) => format!("{}/{variant}", p.architecture),
                        None => p.architecture.clone(),
                    })
                    .collect();
                anyhow!(
                    "{reference} has no image for linux/{arch}, the architecture of this host's \
                     sandboxes. It has {}",
                    if has.is_empty() { "none for linux".to_owned() } else { has.join(", ") }
                )
            })?;
                check_digest(&chosen)?;
                let (_, body) = self.manifest(reference, &chosen)?;
                digest = format!("sha256:{}", sha256_hex(&body));
                if digest != chosen {
                    bail!("the registry sent a manifest for {chosen} whose digest is {digest}");
                }
                body
            } else {
                body
            };
        let manifest: Manifest = serde_json::from_slice(&body)
            .with_context(|| format!("the manifest of {reference} does not parse"))?;
        check_digest(&manifest.config.digest)?;
        for layer in &manifest.layers {
            check_digest(&layer.digest)?;
        }
        Ok(Resolved { digest, manifest })
    }

    /// Downloads blob `want` of `reference` to `dest`, checking its size
    /// and digest on the way. Nothing is left at `dest` unless both match.
    pub fn blob(&self, reference: &Reference, want: &Descriptor, dest: &Path) -> Result<()> {
        let url = format!(
            "https://{}/v2/{}/blobs/{}",
            reference.registry, reference.repository, want.digest
        );
        let response = self.get(reference, &url, None)?;
        let status = response.status().as_u16();
        if status != 200 {
            bail!(
                "{} answered {status} for blob {}",
                reference.registry,
                want.digest
            );
        }
        // A name of its own, so two pulls of one blob do not share a file.
        let part = dest.with_extension(format!(
            "part{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let result = (|| -> Result<()> {
            let mut out =
                File::create(&part).with_context(|| format!("creating {}", part.display()))?;
            let mut body = response.into_body();
            let mut reader = body
                .with_config()
                .limit(want.size.saturating_add(1))
                .reader();
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 256 * 1024];
            let mut total = 0u64;
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        return Err(anyhow!(e).context(format!("downloading {}", want.digest)));
                    }
                };
                total += n as u64;
                if total > want.size {
                    bail!(
                        "blob {} is larger than the {} bytes its manifest says",
                        want.digest,
                        want.size
                    );
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])
                    .with_context(|| format!("writing {}", part.display()))?;
            }
            if total != want.size {
                bail!(
                    "blob {} ended after {total} of the {} bytes its manifest says",
                    want.digest,
                    want.size
                );
            }
            let got = format!("sha256:{}", to_hex(&hasher.finalize()));
            if got != want.digest {
                bail!("blob {} arrived with digest {got}", want.digest);
            }
            out.sync_all()?;
            fs::rename(&part, dest).with_context(|| format!("renaming into {}", dest.display()))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        result
    }

    fn manifest(&self, reference: &Reference, wanted: &str) -> Result<(String, Vec<u8>)> {
        let url = format!(
            "https://{}/v2/{}/manifests/{wanted}",
            reference.registry, reference.repository
        );
        let accept = [OCI_INDEX, DOCKER_LIST, OCI_MANIFEST, DOCKER_MANIFEST].join(", ");
        let response = self.get(reference, &url, Some(&accept))?;
        match response.status().as_u16() {
            200 => {}
            404 => bail!("{reference} does not exist in {}", reference.registry),
            status => bail!(
                "{} answered {status} for the manifest of {reference}",
                reference.registry
            ),
        }
        let media_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        let body = response
            .into_body()
            .with_config()
            .limit(MANIFEST_LIMIT)
            .read_to_vec()
            .with_context(|| format!("reading the manifest of {reference}"))?;
        Ok((media_type, body))
    }

    /// A GET with the repository's pull token, fetching one when the
    /// registry asks for it.
    fn get(
        &self,
        reference: &Reference,
        url: &str,
        accept: Option<&str>,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let key = (reference.registry.clone(), reference.repository.clone());
        for attempt in 0..2 {
            let mut request = self.agent.get(url);
            if let Some(accept) = accept {
                request = request.header("Accept", accept);
            }
            let token = self
                .tokens
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&key)
                .cloned();
            if let Some(token) = &token {
                request = request.header("Authorization", &format!("Bearer {token}"));
            }
            let response = request
                .call()
                .map_err(|e| anyhow!("reaching {}: {e}", reference.registry))?;
            if response.status().as_u16() != 401 || attempt == 1 {
                return Ok(response);
            }
            let challenge = response
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let token = self.token(reference, &challenge)?;
            self.tokens
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.clone(), token);
        }
        unreachable!("the loop returns on its second pass")
    }

    fn token(&self, reference: &Reference, challenge: &str) -> Result<String> {
        let params = parse_challenge(challenge).ok_or_else(|| {
            anyhow!(
                "{} wants credentials for {reference}, and enclo pulls public images only",
                reference.registry
            )
        })?;
        let realm = params.get("realm").ok_or_else(|| {
            anyhow!(
                "{} sent a token challenge with no realm",
                reference.registry
            )
        })?;
        if !realm.starts_with("https://") {
            bail!(
                "{} names a token service that is not https: {realm}",
                reference.registry
            );
        }
        let scope = format!("repository:{}:pull", reference.repository);
        let mut request = self.agent.get(realm).query("scope", &scope);
        if let Some(service) = params.get("service") {
            request = request.query("service", service);
        }
        let response = request
            .call()
            .map_err(|e| anyhow!("reaching the token service {realm}: {e}"))?;
        let status = response.status().as_u16();
        if status != 200 {
            bail!(
                "the token service of {} answered {status} for {reference}: the image may be \
                 private, or not exist",
                reference.registry
            );
        }
        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let token: Token = serde_json::from_slice(
            &response
                .into_body()
                .with_config()
                .limit(1 << 20)
                .read_to_vec()
                .context("reading the token")?,
        )
        .context("the token service's answer does not parse")?;
        token
            .token
            .or(token.access_token)
            .ok_or_else(|| anyhow!("the token service of {} sent no token", reference.registry))
    }
}

fn is_index(media_type: &str, body: &[u8]) -> bool {
    if media_type == OCI_INDEX || media_type == DOCKER_LIST {
        return true;
    }
    // Some registries send JSON with no type: an index has `manifests`.
    media_type.is_empty()
        && serde_json::from_slice::<serde_json::Value>(body)
            .is_ok_and(|v| v.get("manifests").is_some())
}

/// The manifest of an index for linux/`arch`. On arm64, the `v8` variant or
/// one with no variant.
fn pick(index: &Index, arch: &str) -> Option<String> {
    index
        .manifests
        .iter()
        .filter(|m| {
            m.media_type
                .as_deref()
                .is_none_or(|t| t == OCI_MANIFEST || t == DOCKER_MANIFEST)
        })
        .filter_map(|m| m.platform.as_ref().map(|p| (m, p)))
        .filter(|(_, p)| p.os == "linux" && p.architecture == arch)
        .min_by_key(|(_, p)| match p.variant.as_deref() {
            None => 0,
            Some("v8") => 0,
            Some(_) => 1,
        })
        .map(|(m, _)| m.digest.clone())
}

/// `Bearer realm="...",service="...",scope="..."` as its parameters.
fn parse_challenge(challenge: &str) -> Option<HashMap<String, String>> {
    let rest = challenge.trim().strip_prefix("Bearer ")?;
    let mut params = HashMap::new();
    let mut rest = rest.trim();
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (value, tail) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            match after.find(',') {
                Some(end) => (&after[..end], &after[end..]),
                None => (after, ""),
            }
        };
        params.insert(key.trim().to_ascii_lowercase(), value.to_owned());
        rest = tail.trim_start().trim_start_matches(',').trim_start();
    }
    Some(params)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    to_hex(&Sha256::digest(bytes))
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_challenge_is_read() {
        let params = parse_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/python:pull""#,
        )
        .unwrap();
        assert_eq!(params["realm"], "https://auth.docker.io/token");
        assert_eq!(params["service"], "registry.docker.io");
        assert!(parse_challenge("Basic realm=\"x\"").is_none());
    }

    #[test]
    fn the_index_entry_for_the_architecture_is_chosen() {
        let index: Index = serde_json::from_value(serde_json::json!({
            "manifests": [
                {"mediaType": OCI_MANIFEST, "digest": "sha256:amd", "platform": {"architecture": "amd64", "os": "linux"}},
                {"mediaType": OCI_MANIFEST, "digest": "sha256:v7", "platform": {"architecture": "arm", "os": "linux", "variant": "v7"}},
                {"mediaType": OCI_MANIFEST, "digest": "sha256:arm", "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"}},
                {"mediaType": OCI_MANIFEST, "digest": "sha256:att", "platform": {"architecture": "unknown", "os": "unknown"}},
            ]
        }))
        .unwrap();
        assert_eq!(pick(&index, "arm64").as_deref(), Some("sha256:arm"));
        assert_eq!(pick(&index, "amd64").as_deref(), Some("sha256:amd"));
        assert_eq!(pick(&index, "riscv64"), None);
    }
}
