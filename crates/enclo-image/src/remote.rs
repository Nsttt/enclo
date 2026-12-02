//! enclo's own root image, which a release names and downloads on first use
//! instead of carrying.
//!
//! The image is several GB, so a release holds `rootfs.json`, the pin:
//! the image's size and SHA-256, and the parts it is published in, each
//! with its own URL, size and SHA-256. The release's signed manifest covers
//! the pin, so what it names is as trusted as the release.
//!
//! The parts are the image compressed with zstd and cut to fit a GitHub
//! release, whose assets are at most 2 GiB. [`fetch`] downloads each part
//! beside the image, picking up where a cut download stopped, checks it,
//! then decompresses the parts as one stream into the image and checks
//! that. Nothing is at `dest` until all of it matches.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::registry::to_hex;

/// The pin a release carries in place of the image.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    /// 1. A later format is refused, not misread.
    pub format: u32,
    /// Of the image itself, decompressed: 64 lowercase hex digits.
    pub sha256: String,
    pub size: u64,
    /// `zstd`, or `none` for parts that are the image itself.
    pub compression: String,
    pub parts: Vec<Part>,
}

/// One piece of the compressed image.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

impl Pin {
    /// Reads and checks a pin.
    pub fn parse(text: &str) -> Result<Pin> {
        let pin: Pin = serde_json::from_str(text).context("reading the root image's pin")?;
        if pin.format != 1 {
            bail!(
                "the root image's pin is format {}, and this enclo reads format 1",
                pin.format
            );
        }
        if !matches!(pin.compression.as_str(), "zstd" | "none") {
            bail!(
                "the root image's pin names compression {:?}",
                pin.compression
            );
        }
        if pin.parts.is_empty() {
            bail!("the root image's pin names no parts");
        }
        for sum in std::iter::once(&pin.sha256).chain(pin.parts.iter().map(|p| &p.sha256)) {
            if sum.len() != 64 || !sum.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                bail!("the root image's pin holds {sum:?}, which is not a SHA-256");
            }
        }
        // The checksums are what make a part trusted. https keeps what is
        // downloaded private too. A server on this machine is for testing.
        for part in &pin.parts {
            let local = [
                "http://127.0.0.1:",
                "http://127.0.0.1/",
                "http://localhost:",
            ]
            .iter()
            .any(|prefix| part.url.starts_with(prefix));
            if !part.url.starts_with("https://") && !local {
                bail!(
                    "the root image's pin names {}, which is not https",
                    part.url
                );
            }
        }
        Ok(pin)
    }

    /// What all the parts add up to: what a download moves.
    pub fn download_size(&self) -> u64 {
        self.parts.iter().map(|part| part.size).sum()
    }

    /// The file name the image has once it is here, by its checksum, so
    /// two releases with one image share it.
    pub fn file_name(&self) -> String {
        format!("rootfs-{}.erofs", self.sha256)
    }
}

/// How long a request may take to start answering. The body has no limit:
/// a part is a GB or two.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Downloads and builds the image `pin` names at `dest`. The parts are kept
/// beside `dest` while it runs, so a download that was cut goes on from
/// where it was. `progress` hears the bytes downloaded so far and the
/// total, now and then.
///
/// Two processes may fetch one image at once, such as the daemon and `enclo
/// doctor`. A lock beside `dest` makes the second wait for the first, and
/// then find the image there.
pub fn fetch(pin: &Pin, dest: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    let _held = lock_beside(dest)?;
    if dest.is_file() {
        return Ok(());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(RESPONSE_TIMEOUT))
        .http_status_as_error(false)
        .user_agent(concat!("enclo/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let total = pin.download_size();
    let mut before = 0u64;
    let mut parts = Vec::with_capacity(pin.parts.len());
    for (index, part) in pin.parts.iter().enumerate() {
        let path = part_path(dest, index);
        download_part(&agent, part, &path, &mut |done| {
            progress(before + done, total)
        })
        .with_context(|| format!("downloading part {} of {}", index + 1, pin.parts.len()))?;
        before += part.size;
        parts.push(path);
    }
    assemble(pin, &parts, dest)?;
    for path in &parts {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

/// Takes the lock of the image at `dest`, waiting for whoever holds it, and
/// holds it until the file returned is dropped.
fn lock_beside(dest: &Path) -> Result<File> {
    use std::os::fd::AsRawFd;
    let path = dest.with_extension("erofs.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    loop {
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(anyhow!(err).context(format!("locking {}", path.display())));
        }
    }
}

/// Where part `index` of the image at `dest` is kept while it downloads.
fn part_path(dest: &Path, index: usize) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".part{index}"));
    dest.with_file_name(name)
}

/// One part to `path`, resumed from what is there, and checked.
fn download_part(
    agent: &ureq::Agent,
    part: &Part,
    path: &Path,
    progress: &mut dyn FnMut(u64),
) -> Result<()> {
    let mut have = fs::metadata(path).map_or(0, |m| m.len());
    if have > part.size {
        fs::remove_file(path)?;
        have = 0;
    }
    if have < part.size {
        let mut request = agent.get(&part.url);
        if have > 0 {
            request = request.header("Range", format!("bytes={have}-"));
        }
        let response = request.call().map_err(|e| anyhow!("{}: {e}", part.url))?;
        let status = response.status().as_u16();
        let mut out = match status {
            206 if have > 0 => OpenOptions::new().append(true).open(path)?,
            200 => {
                have = 0;
                File::create(path).with_context(|| format!("creating {}", path.display()))?
            }
            _ => bail!("{} answered {status}", part.url),
        };
        let mut body = response.into_body();
        let mut reader = body.with_config().limit(part.size - have + 1).reader();
        let mut buf = vec![0u8; 1 << 20];
        let mut done = have;
        progress(done);
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(anyhow!(e).context(part.url.clone())),
            };
            done += n as u64;
            if done > part.size {
                bail!("{} is larger than the {} bytes pinned", part.url, part.size);
            }
            out.write_all(&buf[..n])
                .with_context(|| format!("writing {}", path.display()))?;
            progress(done);
        }
        out.sync_all()?;
        if done != part.size {
            bail!(
                "{} ended after {done} of its {} bytes. Run it again to go on from there",
                part.url,
                part.size
            );
        }
    }
    let got = sha256_of(path)?;
    if got != part.sha256 {
        // A part that does not match is no start for the next try.
        let _ = fs::remove_file(path);
        bail!(
            "{} arrived with SHA-256 {got}, not the {} pinned",
            part.url,
            part.sha256
        );
    }
    Ok(())
}

/// Decompresses the parts, read one after the other, into `dest`, and
/// checks the result.
fn assemble(pin: &Pin, parts: &[PathBuf], dest: &Path) -> Result<()> {
    let mut joined: Box<dyn Read> = Box::new(io::empty());
    for path in parts {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        joined = Box::new(joined.chain(file));
    }
    let mut reader: Box<dyn Read> = match pin.compression.as_str() {
        "zstd" => Box::new(
            ruzstd::decoding::StreamingDecoder::new(io::BufReader::with_capacity(1 << 20, joined))
                .map_err(|e| anyhow!("the root image is not zstd: {e}"))?,
        ),
        _ => joined,
    };
    let temporary = dest.with_extension(format!("erofs.tmp{}", std::process::id()));
    let result = (|| -> Result<()> {
        let mut out = File::create(&temporary)
            .with_context(|| format!("creating {}", temporary.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut total = 0u64;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(anyhow!(e).context("decompressing the root image")),
            };
            total += n as u64;
            if total > pin.size {
                bail!(
                    "the root image is larger than the {} bytes pinned",
                    pin.size
                );
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])
                .with_context(|| format!("writing {}", temporary.display()))?;
        }
        if total != pin.size {
            bail!(
                "the root image is {total} bytes, not the {} pinned",
                pin.size
            );
        }
        let got = to_hex(&hasher.finalize());
        if got != pin.sha256 {
            bail!(
                "the root image has SHA-256 {got}, not the {} pinned",
                pin.sha256
            );
        }
        out.sync_all()?;
        fs::rename(&temporary, dest).with_context(|| format!("renaming into {}", dest.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn sha256_of(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(to_hex(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin_text(parts: &str) -> String {
        format!(
            r#"{{"format":1,"sha256":"{}","size":3,"compression":"zstd","parts":[{parts}]}}"#,
            "a".repeat(64)
        )
    }

    #[test]
    fn a_pin_is_checked_before_it_is_used() {
        let part = format!(
            r#"{{"url":"https://x/p0","sha256":"{}","size":9}}"#,
            "b".repeat(64)
        );
        let pin = Pin::parse(&pin_text(&part)).unwrap();
        assert_eq!(pin.download_size(), 9);
        assert_eq!(pin.file_name(), format!("rootfs-{}.erofs", "a".repeat(64)));
        assert!(Pin::parse(&pin_text("")).is_err());
        let http = part.replace("https://", "http://");
        assert!(Pin::parse(&pin_text(&http)).is_err());
        let short = part.replace(&"b".repeat(64), "abc");
        assert!(Pin::parse(&pin_text(&short)).is_err());
        assert!(Pin::parse(&pin_text(&part).replace("\"format\":1", "\"format\":2")).is_err());
        assert!(Pin::parse(&pin_text(&part).replace("zstd", "xz")).is_err());
    }

    #[test]
    fn parts_are_joined_decompressed_and_checked() {
        let dir = std::env::temp_dir().join(format!("enclo-remote-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let image: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let packed = ruzstd::encoding::compress_to_vec(
            image.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let (a, b) = packed.split_at(packed.len() / 2);
        let dest = dir.join("rootfs.erofs");
        let paths = [part_path(&dest, 0), part_path(&dest, 1)];
        fs::write(&paths[0], a).unwrap();
        fs::write(&paths[1], b).unwrap();
        let mut pin = Pin {
            format: 1,
            sha256: to_hex(&Sha256::digest(&image)),
            size: image.len() as u64,
            compression: "zstd".to_owned(),
            parts: Vec::new(),
        };
        assemble(&pin, &paths, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), image);
        // A second fetch, as another process's would be, takes the lock and
        // finds the image there, without downloading.
        fetch(&pin, &dest, &mut |_, _| panic!("nothing to download")).unwrap();

        fs::remove_file(&dest).unwrap();
        pin.sha256 = "0".repeat(64);
        let err = assemble(&pin, &paths, &dest).unwrap_err();
        assert!(err.to_string().contains("not the"), "{err}");
        assert!(!dest.exists());
        assert!(
            !dest
                .with_extension(format!("erofs.tmp{}", std::process::id()))
                .exists()
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
