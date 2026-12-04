//! Walks a directory into a tar stream.
//!
//! The walk uses `lstat` and never follows a symlink: a link is stored as a
//! link, and its target is never opened. A file is opened with `O_NOFOLLOW`,
//! so a file swapped for a link between the look and the open is skipped
//! rather than read through. Hard links are stored as plain files, each with
//! its own copy of the data. FIFOs, sockets and devices are counted as
//! skipped. Directories are read in sorted order, so the same tree gives the
//! same archive.
//!
//! On Windows a reparse point, a symlink or a junction, is a link: the walk
//! never enters one, and a file is opened with `FILE_FLAG_OPEN_REPARSE_POINT`
//! so it is not read through. A volume mounted on a directory is a junction,
//! so the walk stays on one filesystem whatever `one_filesystem` says. Names
//! are stored with `/` between components, and a name that is not UTF-8 is
//! skipped. Windows keeps no Unix mode, so every directory and file is
//! stored with 0755, as Docker stores a build context sent from Windows: a
//! script stays runnable, and nothing is writable by anyone but its owner.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::{Error, Writer};

/// What [`pack`] put in the archive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackSummary {
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    /// File data, as the headers declare it.
    pub bytes: u64,
    /// Paths relative to the root that were left out, and why. Paths the
    /// filter refused are not here: see `ignored`.
    pub skipped: Vec<(PathBuf, &'static str)>,
    /// How many paths the filter refused. A refused directory counts once.
    pub ignored: u64,
}

/// Writes the tree under `root` to `out`: first `.` for `root` itself, then
/// every path under it, named relative to `root`.
///
/// `filter` is asked about every path below the root, with whether it is a
/// directory, and leaves out the ones it says no to. A directory it refuses
/// is not entered. With `one_filesystem`, a directory on another filesystem
/// than `root` is stored and not entered, as `tar --one-file-system` does.
///
/// An error reading the tree, a file that cannot be opened for instance,
/// skips that path and lists it. An error writing to `out` ends the walk.
pub fn pack<W: Write>(
    root: &Path,
    filter: &mut dyn FnMut(&Path, bool) -> bool,
    one_filesystem: bool,
    out: &mut Writer<W>,
) -> Result<PackSummary, Error> {
    walk(root, None, filter, one_filesystem, out)
}

/// As [`pack`], with every path in the archive under `prefix`, a relative
/// path, and `root` itself stored as `prefix`. `filter` is still asked
/// about paths relative to `root`, and `skipped` names them under
/// `prefix`. For a second tree in the same archive as another's subtree.
pub fn pack_under<W: Write>(
    root: &Path,
    prefix: &Path,
    filter: &mut dyn FnMut(&Path, bool) -> bool,
    one_filesystem: bool,
    out: &mut Writer<W>,
) -> Result<PackSummary, Error> {
    walk(root, Some(prefix), filter, one_filesystem, out)
}

fn walk<W: Write>(
    root: &Path,
    prefix: Option<&Path>,
    filter: &mut dyn FnMut(&Path, bool) -> bool,
    one_filesystem: bool,
    out: &mut Writer<W>,
) -> Result<PackSummary, Error> {
    let top = fs::symlink_metadata(root)?;
    if !top.is_dir() {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", root.display()),
        )));
    }
    let device = device_of(&top);
    let mut summary = PackSummary::default();
    match prefix {
        None => out.dir(b".", mode_of(&top), mtime_of(&top))?,
        Some(prefix) => {
            let Some(name) = name_of(prefix) else {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not UTF-8", prefix.display()),
                )));
            };
            out.dir(&name, mode_of(&top), mtime_of(&top))?;
        }
    }
    summary.dirs += 1;

    // Directories still to read, as paths relative to the root. A stack of
    // sorted lists keeps the order depth-first and sorted, with no
    // recursion however deep the tree is.
    let mut stack: Vec<std::vec::IntoIter<PathBuf>> = vec![
        children(root, Path::new(""))
            .unwrap_or_else(|_| Vec::new())
            .into_iter(),
    ];
    while let Some(level) = stack.last_mut() {
        let Some(relative) = level.next() else {
            stack.pop();
            continue;
        };
        let full = root.join(&relative);
        // What the archive calls it, and what a skip is reported as.
        let stored = match prefix {
            None => relative.clone(),
            Some(prefix) => prefix.join(&relative),
        };
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(_) => {
                summary
                    .skipped
                    .push((stored, "it vanished while it was read"));
                continue;
            }
        };
        let kind = meta.file_type();
        if !filter(&relative, kind.is_dir()) {
            summary.ignored += 1;
            continue;
        }
        let Some(name) = name_of(&stored) else {
            summary.skipped.push((stored, "its name is not UTF-8"));
            continue;
        };
        let name = &name[..];
        if kind.is_dir() {
            out.dir(name, mode_of(&meta), mtime_of(&meta))?;
            summary.dirs += 1;
            if one_filesystem && device_of(&meta) != device {
                continue;
            }
            match children(root, &relative) {
                Ok(list) => stack.push(list.into_iter()),
                Err(_) => summary
                    .skipped
                    .push((stored, "its contents could not be read")),
            }
        } else if kind.is_symlink() {
            match fs::read_link(&full) {
                Ok(target) => {
                    let Some(target) = name_of(&target) else {
                        summary.skipped.push((stored, "its target is not UTF-8"));
                        continue;
                    };
                    out.symlink(name, &target, mtime_of(&meta))?;
                    summary.links += 1;
                }
                Err(_) => summary.skipped.push((stored, "the link could not be read")),
            }
        } else if kind.is_file() {
            let Ok(mut file) = open_no_follow(&full) else {
                summary.skipped.push((stored, "it could not be opened"));
                continue;
            };
            // The size as the open file has it, which is what the header
            // promises. A file that changes after this is cut or padded.
            let Ok(opened) = file.metadata() else {
                summary.skipped.push((stored, "it could not be opened"));
                continue;
            };
            if !opened.is_file() {
                summary
                    .skipped
                    .push((stored, "it changed while it was read"));
                continue;
            }
            let size = opened.len();
            out.file(name, mode_of(&opened), mtime_of(&opened), size, &mut file)?;
            summary.files += 1;
            summary.bytes += size;
        } else {
            summary
                .skipped
                .push((stored, "it is a device, a FIFO or a socket"));
        }
    }
    Ok(summary)
}

/// The names in a directory, as paths relative to the root, sorted by their
/// bytes.
fn children(root: &Path, relative: &Path) -> io::Result<Vec<PathBuf>> {
    let mut names: Vec<std::ffi::OsString> = fs::read_dir(root.join(relative))?
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .collect();
    names.sort_by(|a, b| a.as_encoded_bytes().cmp(b.as_encoded_bytes()));
    Ok(names
        .into_iter()
        .map(|name| relative.join(OsStr::new(&name)))
        .collect())
}

/// A path as the archive names it: its bytes on Unix, and on Windows its
/// UTF-8 with `/` between components, or `None` when it is not UTF-8.
#[cfg(unix)]
fn name_of(path: &Path) -> Option<Cow<'_, [u8]>> {
    Some(Cow::Borrowed(path.as_os_str().as_bytes()))
}

#[cfg(windows)]
fn name_of(path: &Path) -> Option<Cow<'_, [u8]>> {
    let name = path.to_str()?;
    Some(if name.contains('\\') {
        Cow::Owned(name.replace('\\', "/").into_bytes())
    } else {
        Cow::Borrowed(name.as_bytes())
    })
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// Opens a reparse point as itself, which `pack` then sees is not a file.
#[cfg(windows)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> u32 {
    meta.mode()
}

#[cfg(windows)]
fn mode_of(_: &fs::Metadata) -> u32 {
    0o755
}

#[cfg(unix)]
fn device_of(meta: &fs::Metadata) -> u64 {
    meta.dev()
}

/// The walk never leaves the volume on Windows, as the module says.
#[cfg(windows)]
fn device_of(_: &fs::Metadata) -> u64 {
    0
}

fn mtime_of(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::{Kind, Reader};
    #[cfg(unix)]
    use std::io::{Cursor, Read};
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    pub(crate) fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "enclo-tar-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn names(bytes: &[u8]) -> Vec<(Kind, String, Vec<u8>)> {
        let mut reader = Reader::new(Cursor::new(bytes));
        let mut all = Vec::new();
        while let Some(entry) = reader.next().unwrap() {
            let mut data = Vec::new();
            reader.data().read_to_end(&mut data).unwrap();
            all.push((
                entry.kind,
                String::from_utf8(entry.path).unwrap(),
                if entry.kind == Kind::Symlink {
                    entry.link
                } else {
                    data
                },
            ));
        }
        all
    }

    #[cfg(unix)]
    #[test]
    fn a_tree_is_packed_in_order_and_a_link_is_never_followed() {
        let root = temp("pack");
        let outside = temp("pack-outside");
        fs::write(outside.join("secret"), b"do not read").unwrap();
        fs::create_dir_all(root.join("b/deep")).unwrap();
        fs::write(root.join("b/deep/x"), b"x").unwrap();
        fs::write(root.join("a"), b"hello").unwrap();
        fs::set_permissions(root.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink(outside.join("secret"), root.join("c")).unwrap();
        symlink(&outside, root.join("d")).unwrap();
        fs::create_dir(root.join("skipme")).unwrap();
        fs::write(root.join("skipme/inside"), b"no").unwrap();

        let mut writer = Writer::new(Vec::new());
        let mut asked = Vec::new();
        let summary = pack(
            &root,
            &mut |path, is_dir| {
                asked.push((path.to_owned(), is_dir));
                path != Path::new("skipme")
            },
            false,
            &mut writer,
        )
        .unwrap();
        let bytes = writer.finish().unwrap();
        let all = names(&bytes);
        let listed: Vec<&str> = all.iter().map(|(_, name, _)| name.as_str()).collect();
        assert_eq!(listed, [".", "a", "b", "b/deep", "b/deep/x", "c", "d"]);
        assert_eq!(all[1].2, b"hello");
        assert_eq!(all[5].0, Kind::Symlink);
        assert_eq!(all[5].2, outside.join("secret").as_os_str().as_bytes());
        assert!(!bytes.windows(11).any(|w| w == b"do not read"));
        assert_eq!(
            (summary.files, summary.dirs, summary.links, summary.ignored),
            (2, 3, 2, 1)
        );
        assert!(asked.contains(&(PathBuf::from("skipme"), true)));
        assert!(
            !asked
                .iter()
                .any(|(p, _)| p.starts_with("skipme") && p != Path::new("skipme"))
        );
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_skipped_and_named() {
        let root = temp("pack-fifo");
        let fifo = std::ffi::CString::new(root.join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path and a mode.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let mut writer = Writer::new(Vec::new());
        let summary = pack(&root, &mut |_, _| true, false, &mut writer).unwrap();
        assert_eq!(summary.skipped.len(), 1);
        assert_eq!(summary.skipped[0].0, PathBuf::from("pipe"));
        fs::remove_dir_all(&root).unwrap();
    }
}
