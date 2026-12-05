//! Unpacking a zip, for `enclo deploy` to check the Windows release on any
//! machine before it sends it.
//!
//! The Windows release is a zip that Windows PowerShell's
//! `Compress-Archive` writes, with entries stored or deflated and named
//! with backslashes. [`unpack`] reads its central directory, refuses an
//! entry that would land outside the destination, and writes each file
//! with `/` and `\` both taken as separators.
//!
//! What it leaves out: ZIP64, encryption, and every compression method but
//! stored and deflate. The Windows release needs none of them, and an
//! archive that does is refused, not misread.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

const END_OF_CENTRAL_DIRECTORY: u32 = 0x0605_4b50;
const CENTRAL_FILE_HEADER: u32 = 0x0201_4b50;
const LOCAL_FILE_HEADER: u32 = 0x0403_4b50;
/// The end record is 22 bytes, followed by a comment of at most 64 KiB.
const END_SEARCH: u64 = 22 + 0xffff;

/// One file or directory of the archive.
#[derive(Debug)]
struct Entry {
    name: String,
    method: u16,
    flags: u16,
    compressed: u64,
    size: u64,
    local_header: u64,
}

/// Unpacks every entry of the zip at `archive` under `dest`, which must
/// exist. Returns the paths it wrote, relative to `dest`.
pub fn unpack(archive: &Path, dest: &Path) -> Result<Vec<PathBuf>> {
    let mut file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let entries = central_directory(&mut file)
        .with_context(|| format!("{} is not a zip enclo can read", archive.display()))?;
    let mut written = Vec::new();
    for entry in entries {
        let relative = safe_path(&entry.name)?;
        let target = dest.join(&relative);
        if entry.name.ends_with('/') || entry.name.ends_with('\\') {
            fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        extract(&mut file, &entry, &target)
            .with_context(|| format!("unpacking {} from {}", entry.name, archive.display()))?;
        written.push(relative);
    }
    Ok(written)
}

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn central_directory(file: &mut File) -> Result<Vec<Entry>> {
    let len = file.seek(SeekFrom::End(0))?;
    let start = len.saturating_sub(END_SEARCH);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let Some(end) = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&at| u32_at(&tail, at) == END_OF_CENTRAL_DIRECTORY)
    else {
        bail!("it has no end of central directory record");
    };
    let count = u16_at(&tail, end + 10);
    let size = u32_at(&tail, end + 12);
    let offset = u32_at(&tail, end + 16);
    if count == 0xffff || size == u32::MAX || offset == u32::MAX {
        bail!("it is a ZIP64 archive");
    }
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut directory = vec![0u8; size as usize];
    file.read_exact(&mut directory)?;
    let mut entries = Vec::with_capacity(usize::from(count));
    let mut at = 0;
    for _ in 0..count {
        if at + 46 > directory.len() || u32_at(&directory, at) != CENTRAL_FILE_HEADER {
            bail!("its central directory is cut short");
        }
        let flags = u16_at(&directory, at + 8);
        let method = u16_at(&directory, at + 10);
        let compressed = u32_at(&directory, at + 20);
        let size = u32_at(&directory, at + 24);
        let name_len = usize::from(u16_at(&directory, at + 28));
        let extra_len = usize::from(u16_at(&directory, at + 30));
        let comment_len = usize::from(u16_at(&directory, at + 32));
        let local_header = u32_at(&directory, at + 42);
        if compressed == u32::MAX || size == u32::MAX || local_header == u32::MAX {
            bail!("it is a ZIP64 archive");
        }
        let name_end = at + 46 + name_len;
        if name_end > directory.len() {
            bail!("its central directory is cut short");
        }
        let name = String::from_utf8_lossy(&directory[at + 46..name_end]).into_owned();
        entries.push(Entry {
            name,
            method,
            flags,
            compressed: u64::from(compressed),
            size: u64::from(size),
            local_header: u64::from(local_header),
        });
        at = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

/// An entry's name as a relative path, either separator taken, or an
/// error for one that would leave the destination.
fn safe_path(name: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for part in name.split(['/', '\\']).filter(|p| !p.is_empty()) {
        let component = Path::new(part).components().next();
        match component {
            Some(Component::Normal(_)) if Path::new(part).components().count() == 1 => {
                path.push(part);
            }
            Some(Component::CurDir) => {}
            _ => bail!("the archive names {name:?}, which would land outside it"),
        }
    }
    if path.as_os_str().is_empty() || name.contains(':') {
        bail!("the archive names {name:?}, which would land outside it");
    }
    Ok(path)
}

fn extract(file: &mut File, entry: &Entry, target: &Path) -> Result<()> {
    if entry.flags & 1 != 0 {
        bail!("it is encrypted");
    }
    file.seek(SeekFrom::Start(entry.local_header))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)?;
    if u32_at(&header, 0) != LOCAL_FILE_HEADER {
        bail!("its local header is missing");
    }
    let skip = u64::from(u16_at(&header, 26)) + u64::from(u16_at(&header, 28));
    file.seek(SeekFrom::Current(skip as i64))?;
    let mut data = (&mut *file).take(entry.compressed);
    let mut out = File::create(target)?;
    let copied = match entry.method {
        0 => io::copy(&mut data, &mut out)?,
        8 => io::copy(&mut flate2::read::DeflateDecoder::new(data), &mut out)?,
        other => bail!("it is compressed with method {other}, not stored or deflate"),
    };
    if copied != entry.size {
        bail!(
            "it holds {copied} bytes, and the archive says {}",
            entry.size
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A zip of `files`, deflated or stored, in the shape `Compress-Archive`
    /// writes: backslashes and no data descriptors.
    fn zip_of(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data, deflate) in files {
            let body = if *deflate {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            } else {
                data.to_vec()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            out.extend(LOCAL_FILE_HEADER.to_le_bytes());
            out.extend([20, 0, 0, 0]);
            out.extend(method.to_le_bytes());
            out.extend([0u8; 8]);
            out.extend((body.len() as u32).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(name.as_bytes());
            out.extend(&body);
            central.extend(CENTRAL_FILE_HEADER.to_le_bytes());
            central.extend([20, 0, 20, 0, 0, 0]);
            central.extend(method.to_le_bytes());
            central.extend([0u8; 8]);
            central.extend((body.len() as u32).to_le_bytes());
            central.extend((data.len() as u32).to_le_bytes());
            central.extend((name.len() as u16).to_le_bytes());
            central.extend([0u8; 12]);
            central.extend(offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let directory_at = out.len() as u32;
        out.extend(&central);
        out.extend(END_OF_CENTRAL_DIRECTORY.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((central.len() as u32).to_le_bytes());
        out.extend(directory_at.to_le_bytes());
        out.extend([0u8; 2]);
        out
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("enclo-zip-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_windows_zip_unpacks_with_its_backslashes_as_directories() {
        let dir = scratch("unpack");
        let archive = dir.join("a.zip");
        let big = vec![b'x'; 100_000];
        fs::write(
            &archive,
            zip_of(&[
                ("enclo-1-windows-x86_64\\VERSION", b"enclo 1\n", false),
                ("enclo-1-windows-x86_64\\bin\\enclo.exe", &big, true),
            ]),
        )
        .unwrap();
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let written = unpack(&archive, &out).unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(
            fs::read(out.join("enclo-1-windows-x86_64/VERSION")).unwrap(),
            b"enclo 1\n"
        );
        assert_eq!(
            fs::read(out.join("enclo-1-windows-x86_64/bin/enclo.exe")).unwrap(),
            big
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_that_climbs_out_is_refused() {
        for name in [
            "..\\evil",
            "a/../../evil",
            "/etc/evil",
            "C:\\evil",
            "\\\\host\\x",
        ] {
            let dir = scratch("climb");
            let archive = dir.join("a.zip");
            fs::write(&archive, zip_of(&[(name, b"x", false)])).unwrap();
            let out = dir.join("out");
            fs::create_dir_all(&out).unwrap();
            let refused = unpack(&archive, &out);
            assert!(
                refused.is_err() || name.starts_with('/') || name.starts_with("\\\\"),
                "{name} was unpacked"
            );
            // A leading separator is dropped, so the entry stays inside.
            if let Ok(written) = refused {
                assert!(written.iter().all(|p| out.join(p).starts_with(&out)));
            }
            assert!(!dir.join("evil").exists(), "{name}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn something_else_is_not_read_as_a_zip() {
        let dir = scratch("junk");
        let archive = dir.join("a.zip");
        fs::write(&archive, b"not a zip at all").unwrap();
        assert!(unpack(&archive, &dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
