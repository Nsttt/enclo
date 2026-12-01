//! Small file helpers shared by the store and the exec code: private
//! directories, files that appear whole or not at all, and bounded reads.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

/// Creates one directory that only its owner can enter.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// [`create_private_dir`], where a directory that is there already is
/// fine.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match create_private_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        other => other,
    }
}

/// Creates a new, empty file that only its owner can read, in place of
/// whatever had the name before.
///
/// The old entry is removed and the file is created fresh, never opened
/// through. So if the name was a symbolic link, put there by another user of
/// a directory they can write to, nothing is written to what it points at.
pub fn create_private(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    OpenOptions::new()
        .write(true)
        // Fails if the name exists again by now, link or not.
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)
}

/// Bytes free for this user on the volume that holds `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;

    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path holds a NUL byte"))?;
    // SAFETY: `stat` is plain data that statvfs fills in, and the path is a
    // valid C string for the length of the call.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The casts are no-ops on some platforms and widen on others.
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// Space the files under `dir` really take on the host, which for a sparse
/// file is less than its length. Symbolic links are not followed, and a
/// directory that cannot be read counts as empty.
pub fn allocated_bytes(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;

    fn walk(dir: &Path, depth: usize) -> u64 {
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        let mut total = 0;
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            total += meta.blocks() * 512;
            // The layout is two levels deep. The limit is for a directory
            // someone else built there.
            if meta.is_dir() && depth < 4 {
                total += walk(&entry.path(), depth + 1);
            }
        }
        total
    }
    walk(dir, 0)
}

/// Writes `content` to `path` so that a reader sees the old file, no file, or
/// the whole new file, never part of one: a temporary file next to it first,
/// then a rename over the real name.
pub fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(format!(".tmp{}", std::process::id()));
    let partial = Path::new(&partial);
    let written = create_private(partial).and_then(|mut file| file.write_all(content));
    let published = written.and_then(|()| fs::rename(partial, path));
    if published.is_err() {
        let _ = fs::remove_file(partial);
    }
    published
}

/// Reads a file that should be small, refusing one that is not. `Ok(None)`
/// means the file does not exist.
pub fn read_capped(path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut content = Vec::new();
    file.take(max + 1).read_to_end(&mut content)?;
    if content.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is larger than {max} bytes", path.display()),
        ));
    }
    Ok(Some(content))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn an_atomic_write_replaces_the_file_and_leaves_nothing_behind() {
        let tmp = TempDir::new("atomic");
        let path = tmp.path().join("result.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_link_under_a_name_about_to_be_written_is_replaced_not_followed() {
        let tmp = TempDir::new("nofollow");
        let victim = tmp.path().join("victim");
        fs::write(&victim, b"untouched").unwrap();

        // The file itself is a link.
        let path = tmp.path().join("log");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        create_private(&path).unwrap().write_all(b"new").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        assert!(!fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"new");

        // The temporary name an atomic write goes through is a link.
        let current = tmp.path().join("current");
        let partial = tmp
            .path()
            .join(format!("current.tmp{}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &partial).unwrap();
        write_atomic(&current, b"sb_abcdefgh\n").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(fs::read(&current).unwrap(), b"sb_abcdefgh\n");
        assert!(!partial.exists());
    }

    #[test]
    fn free_space_and_allocated_space_are_measured() {
        let tmp = TempDir::new("space");
        assert!(free_bytes(tmp.path()).unwrap() > 0);
        assert!(free_bytes(&tmp.path().join("missing")).is_err());

        assert_eq!(allocated_bytes(&tmp.path().join("missing")), 0);
        let nested = tmp.path().join("run");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("console.log"), vec![b'x'; 300_000]).unwrap();
        let counted = allocated_bytes(tmp.path());
        assert!(counted >= 300_000, "{counted}");
        assert!(counted < 2_000_000, "{counted}");
    }

    #[test]
    fn a_bounded_read_refuses_a_file_that_is_too_large() {
        let tmp = TempDir::new("capped");
        let path = tmp.path().join("file");
        assert_eq!(read_capped(&path, 4).unwrap(), None);
        fs::write(&path, b"1234").unwrap();
        assert_eq!(read_capped(&path, 4).unwrap().unwrap(), b"1234");
        fs::write(&path, b"12345").unwrap();
        assert!(read_capped(&path, 4).is_err());
    }
}
