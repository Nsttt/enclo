//! The image cache under the data directory, and the one call that fills
//! it: [`Store::pull`], which resolves a reference, downloads what is
//! missing, flattens the layers and builds the root image.
//!
//! ```text
//! <data>/
//!   blobs/sha256/ab/abcd...          config and layer blobs, by digest
//!   images/sha256-<hex>.erofs        one root image per manifest digest
//!   images/sha256-<hex>.json         what it was built from, and its config
//!   refs/<arch>/<reference>          the digest a reference last resolved to
//!   tmp/                             downloads and builds in progress
//! ```
//!
//! A root image is built with `mkfs.erofs` in tar mode, a block size of
//! 4096 and LZ4HC, the one compression the guest kernel reads. 03-storage
//! has the reasons for both. Builds of one digest take a file lock, so ten
//! callers that pull one image at once make it once, and the others find it
//! made.
//!
//! What it leaves out: garbage collection of images nobody uses, which is
//! milestone 5, and private registries.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::flatten;
use crate::reference::{Reference, check_digest};
use crate::registry::{Client, Descriptor};

/// The EROFS block size: the guest's page size on both architectures.
pub const BLOCK_SIZE: u32 = 4096;

/// What a process in the sandbox gets from the image's config.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// `NAME=value`, as the image sets them.
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub entrypoint: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
}

/// A built root image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// The manifest's digest, which names the image.
    pub digest: String,
    /// The references it was pulled as, short form, newest first.
    pub references: Vec<String>,
    /// The OCI architecture: `arm64` or `amd64`.
    pub arch: String,
    /// The root image.
    pub root: PathBuf,
    /// Its size in bytes.
    pub size: u64,
    pub config: Config,
    /// The blobs it was built from, so a removal knows which to keep.
    pub blobs: Vec<String>,
    /// Unix seconds.
    pub created: u64,
}

/// The guest architecture of this host, by its OCI name.
pub fn oci_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    }
}

pub struct Store {
    data: PathBuf,
    mkfs_erofs: PathBuf,
    client: Client,
}

impl Store {
    /// The cache under `data`, building with the `mkfs.erofs` at
    /// `mkfs_erofs`.
    pub fn new(data: &Path, mkfs_erofs: &Path) -> Store {
        Store {
            data: data.to_owned(),
            mkfs_erofs: mkfs_erofs.to_owned(),
            client: Client::new(),
        }
    }

    fn images(&self) -> PathBuf {
        self.data.join("images")
    }

    fn tmp(&self) -> PathBuf {
        self.data.join("tmp")
    }

    fn blob(&self, digest: &str) -> PathBuf {
        let hex = digest.trim_start_matches("sha256:");
        self.data
            .join("blobs")
            .join("sha256")
            .join(&hex[..2])
            .join(hex)
    }

    fn image_files(&self, digest: &str) -> (PathBuf, PathBuf) {
        let name = digest.replace(':', "-");
        let dir = self.images();
        (
            dir.join(format!("{name}.erofs")),
            dir.join(format!("{name}.json")),
        )
    }

    fn ref_file(&self, reference: &Reference, arch: &str) -> PathBuf {
        // A reference has slashes and a colon in it. Both become something
        // a file name can hold, one way: `%` never appears in a reference.
        let name = reference.short().replace('%', "%25").replace('/', "%2F");
        self.data.join("refs").join(arch).join(name)
    }

    /// The image a reference resolved to the last time it was pulled here,
    /// with no registry asked.
    pub fn find(&self, text: &str, arch: &str) -> Result<Option<Image>> {
        let reference = Reference::parse(text)?;
        if let crate::reference::Target::Digest(digest) = &reference.target {
            return self.get(digest);
        }
        match fs::read_to_string(self.ref_file(&reference, arch)) {
            Ok(digest) => self.get(digest.trim()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow!(e).context("reading a reference")),
        }
    }

    /// The image with this manifest digest, if it is built.
    pub fn get(&self, digest: &str) -> Result<Option<Image>> {
        check_digest(digest)?;
        let (root, json) = self.image_files(digest);
        let text = match fs::read(&json) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(anyhow!(e).context(format!("reading {}", json.display()))),
        };
        if !root.is_file() {
            return Ok(None);
        }
        let mut image: Image = serde_json::from_slice(&text)
            .with_context(|| format!("{} does not parse", json.display()))?;
        image.root = root;
        Ok(Some(image))
    }

    pub fn list(&self) -> Result<Vec<Image>> {
        let mut images = Vec::new();
        let entries = match fs::read_dir(self.images()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(images),
            Err(e) => return Err(anyhow!(e).context("listing the images")),
        };
        for entry in entries {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            if let Some(digest) = name.strip_suffix(".json") {
                if let Some(image) = self.get(&digest.replacen('-', ":", 1))? {
                    images.push(image);
                }
            }
        }
        images.sort_by_key(|image| std::cmp::Reverse(image.created));
        Ok(images)
    }

    /// Resolves `text` for `arch`, downloads what the cache lacks, and
    /// builds the root image unless it is built already. `log` hears each
    /// step, for a person watching.
    pub fn pull(&self, text: &str, arch: &str, log: &mut dyn FnMut(&str)) -> Result<Image> {
        let reference = Reference::parse(text)?;
        for dir in [self.images(), self.tmp(), self.data.join("refs").join(arch)] {
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        log(&format!("resolving {reference} for linux/{arch}"));
        let resolved = self.client.resolve(&reference, arch)?;
        let digest = resolved.digest.clone();
        // One build of a digest at a time. The lock is held until the image
        // is in place, and whoever comes next finds it there.
        let _lock = FileLock::take(
            &self
                .tmp()
                .join(format!("{}.lock", digest.replace(':', "-"))),
        )?;
        if let Some(mut image) = self.get(&digest)? {
            self.note_reference(&mut image, &reference, arch)?;
            return Ok(image);
        }
        let manifest = &resolved.manifest;
        let mut blobs = vec![manifest.config.clone()];
        blobs.extend(manifest.layers.iter().cloned());
        let total: u64 = manifest.layers.iter().map(|l| l.size).sum();
        log(&format!(
            "{} layers, {} MiB compressed",
            manifest.layers.len(),
            total.div_ceil(1 << 20)
        ));
        for blob in &blobs {
            self.fetch(&reference, blob, log)?;
        }
        let config = self.config(&manifest.config, arch, &reference)?;
        log("building the root image");
        let built = self.build(&manifest.layers, &digest, log)?;
        let mut image = Image {
            digest: digest.clone(),
            references: Vec::new(),
            arch: arch.to_owned(),
            size: fs::metadata(&built)?.len(),
            root: built,
            config,
            blobs: blobs.iter().map(|b| b.digest.clone()).collect(),
            created: now(),
        };
        self.note_reference(&mut image, &reference, arch)?;
        log(&format!(
            "{reference} is {digest}, {} MiB",
            image.size.div_ceil(1 << 20)
        ));
        Ok(image)
    }

    /// Removes the image with this digest, and every blob no other image
    /// was built from. The caller has checked that no sandbox uses it.
    pub fn remove(&self, digest: &str) -> Result<Image> {
        let image = self
            .get(digest)?
            .ok_or_else(|| anyhow!("no image {digest} is here"))?;
        let (root, json) = self.image_files(digest);
        fs::remove_file(&json).with_context(|| format!("removing {}", json.display()))?;
        let _ = fs::remove_file(&root);
        // References that resolved to it go with it.
        if let Ok(arches) = fs::read_dir(self.data.join("refs")) {
            for arch in arches.flatten() {
                for file in fs::read_dir(arch.path()).into_iter().flatten().flatten() {
                    if fs::read_to_string(file.path()).is_ok_and(|d| d.trim() == digest) {
                        let _ = fs::remove_file(file.path());
                    }
                }
            }
        }
        let kept: std::collections::HashSet<String> =
            self.list()?.into_iter().flat_map(|i| i.blobs).collect();
        for blob in &image.blobs {
            if !kept.contains(blob) {
                let _ = fs::remove_file(self.blob(blob));
            }
        }
        Ok(image)
    }

    fn note_reference(&self, image: &mut Image, reference: &Reference, arch: &str) -> Result<()> {
        let short = reference.short();
        image.references.retain(|r| *r != short);
        image.references.insert(0, short);
        let (_, json) = self.image_files(&image.digest);
        write_atomic(&json, &serde_json::to_vec_pretty(image)?)?;
        if matches!(reference.target, crate::reference::Target::Tag(_)) {
            write_atomic(&self.ref_file(reference, arch), image.digest.as_bytes())?;
        }
        Ok(())
    }

    fn fetch(
        &self,
        reference: &Reference,
        blob: &Descriptor,
        log: &mut dyn FnMut(&str),
    ) -> Result<()> {
        let dest = self.blob(&blob.digest);
        if fs::metadata(&dest).is_ok_and(|m| m.len() == blob.size) {
            return Ok(());
        }
        fs::create_dir_all(dest.parent().expect("a blob is in a directory"))?;
        if blob.size > 1 << 20 {
            log(&format!(
                "downloading {} ({} MiB)",
                &blob.digest[..19],
                blob.size.div_ceil(1 << 20)
            ));
        }
        self.client.blob(reference, blob, &dest)
    }

    fn config(&self, blob: &Descriptor, arch: &str, reference: &Reference) -> Result<Config> {
        #[derive(Deserialize)]
        struct Raw {
            architecture: Option<String>,
            os: Option<String>,
            #[serde(default)]
            config: Option<RawConfig>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct RawConfig {
            env: Option<Vec<String>>,
            working_dir: Option<String>,
            user: Option<String>,
            entrypoint: Option<Vec<String>>,
            cmd: Option<Vec<String>>,
        }
        let text = fs::read(self.blob(&blob.digest))?;
        let raw: Raw = serde_json::from_slice(&text)
            .with_context(|| format!("the config of {reference} does not parse"))?;
        if raw.os.as_deref().is_some_and(|os| os != "linux") {
            bail!(
                "{reference} is an image for {}, not linux",
                raw.os.unwrap_or_default()
            );
        }
        if raw.architecture.as_deref().is_some_and(|a| a != arch) {
            bail!(
                "{reference} is built for {}, and this host's sandboxes are {arch}",
                raw.architecture.unwrap_or_default()
            );
        }
        let config = raw.config.unwrap_or(RawConfig {
            env: None,
            working_dir: None,
            user: None,
            entrypoint: None,
            cmd: None,
        });
        Ok(Config {
            env: config.env.unwrap_or_default(),
            working_dir: config.working_dir.filter(|d| !d.is_empty()),
            user: config.user.filter(|u| !u.is_empty()),
            entrypoint: config.entrypoint.unwrap_or_default(),
            cmd: config.cmd.unwrap_or_default(),
        })
    }

    /// Flattens the layers into `mkfs.erofs` and renames the result into
    /// `images/`.
    fn build(
        &self,
        layers: &[Descriptor],
        digest: &str,
        log: &mut dyn FnMut(&str),
    ) -> Result<PathBuf> {
        let (dest, _) = self.image_files(digest);
        let work = self.tmp().join(format!(
            "build-{}-{}",
            digest.replace(':', "-"),
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work)?;
        let result = (|| -> Result<()> {
            let open = || -> Result<Vec<Box<dyn std::io::Read>>> {
                layers
                    .iter()
                    .map(|l| flatten::open_layer(&self.blob(&l.digest)))
                    .collect()
            };
            let plan = flatten::plan(open()?)?;
            let out = work.join("root.erofs");
            let mut child = Command::new(&self.mkfs_erofs)
                .args(["--quiet", "-T0", "--tar=f"])
                .arg(format!("-b{BLOCK_SIZE}"))
                .arg("-zlz4hc")
                .arg(&out)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .with_context(|| format!("starting {}", self.mkfs_erofs.display()))?;
            let stdin = child.stdin.take().expect("stdin was piped");
            let mut pipe = BufWriter::with_capacity(1 << 20, stdin);
            let written = flatten::write(&plan, open()?, &mut pipe, &work);
            let flushed = pipe.flush();
            drop(pipe);
            let output = child.wait_with_output()?;
            if !output.status.success() {
                bail!(
                    "mkfs.erofs failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            let summary = written?;
            flushed?;
            log(&format!(
                "{} files, {} whiteouts applied{}{}",
                summary.members,
                summary.whiteouts,
                if summary.acls_dropped > 0 {
                    format!(", ACLs dropped from {}", summary.acls_dropped)
                } else {
                    String::new()
                },
                if summary.links_copied + summary.links_dropped > 0 {
                    format!(
                        ", {} hard links copied and {} dropped",
                        summary.links_copied, summary.links_dropped
                    )
                } else {
                    String::new()
                }
            ));
            fs::rename(&out, &dest).with_context(|| format!("renaming into {}", dest.display()))
        })();
        let _ = fs::remove_dir_all(&work);
        result.map(|()| dest)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("renaming into {}", path.display()))
}

/// An exclusive `flock` on a file, held until it is dropped.
struct FileLock {
    _file: File,
}

impl FileLock {
    fn take(path: &Path) -> Result<FileLock> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        // SAFETY: flock takes a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(anyhow!(std::io::Error::last_os_error())
                .context(format!("locking {}", path.display())));
        }
        Ok(FileLock { _file: file })
    }
}
