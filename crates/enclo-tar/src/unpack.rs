//! Writes the members of an archive under one directory, and nowhere else.
//!
//! The archive is hostile, whoever wrote it: on the host it comes out of a
//! guest, and in the guest out of a host that may have been handed it. So:
//!
//! - A member path that is absolute, empty, holds a `.` or `..` component, an
//!   empty component or a NUL, has a component over 255 bytes, more than 256
//!   components, or is over 4096 bytes is [`Error::Unsafe`], and the
//!   extraction stops. The one exception is `.` alone, the archive's root.
//! - Every parent is reached from the destination's descriptor one component
//!   at a time, with `mkdirat` and `openat(O_DIRECTORY | O_NOFOLLOW)`. A
//!   component that is a symlink, whether an earlier member planted it or it
//!   was there before, skips the member and lists it. No path is ever
//!   resolved by the kernel from the destination's name.
//! - A file is written to a temporary name opened with `O_CREAT | O_EXCL |
//!   O_NOFOLLOW` and renamed over its final name, so a reader never sees half
//!   a file and an interrupted extraction leaves only whole ones. The
//!   temporary file is removed on every error.
//! - A symlink is made only when its target is relative and, resolved
//!   lexically from the link's own directory, stays inside the destination.
//!   Others are skipped and listed.
//! - Hard links, devices, FIFOs and sockets are skipped and listed.
//! - Modes keep their permission bits only, never set-uid, set-gid or
//!   sticky. A directory is always writable by its owner, so its members can
//!   be written. Nothing is chowned unless [`Policy::owner`] says to whom.
//! - Sizes come from the headers, and every read is bounded by one.
//!
//! On Windows the same rules hold, with `NtCreateFile` relative to a
//! directory handle in place of `openat`, and `FILE_OPEN_REPARSE_POINT` in
//! place of `O_NOFOLLOW`: a reparse point on the path, a symlink or a
//! junction, skips the member. A file is renamed into place through its
//! handle, relative to its directory's. Beyond that:
//!
//! - A name Windows cannot hold, with a `\`, a `:` that would name a
//!   stream, a character Windows forbids, a trailing dot or space, or a DOS
//!   device name such as `CON`, skips the member. So does one that is not
//!   UTF-8.
//! - Symlinks are skipped, since making one takes a privilege most accounts
//!   do not hold.
//! - Modes and owners are not kept.

#[cfg(unix)]
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, OwnedHandle, RawHandle};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{CHUNK, Entry, Error, Kind, MAX_PATH};

const MAX_COMPONENT: usize = 255;
const MAX_COMPONENTS: usize = 256;
/// How many skipped members are named in a [`Summary`]. The rest are only
/// counted, so an archive of a million devices costs no memory.
pub const MAX_LISTED: usize = 1000;

/// What the extraction may do beyond writing files.
#[derive(Clone, Copy, Debug, Default)]
pub struct Policy {
    /// Give every member this uid and gid. `None` leaves them to whoever
    /// runs the extraction.
    pub owner: Option<(u32, u32)>,
}

/// What became of one member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Written,
    Skipped(&'static str),
}

/// What an extraction wrote and what it left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub bytes: u64,
    /// Member paths as the archive has them, and why each was left out:
    /// the first [`MAX_LISTED`] of them.
    pub skipped: Vec<(Vec<u8>, &'static str)>,
    /// How many members were left out, listed or not.
    pub skipped_count: u64,
}

/// A directory held open: a descriptor on Unix, a handle on Windows.
#[cfg(unix)]
pub type Dir = OwnedFd;
/// A directory held open: a descriptor on Unix, a handle on Windows.
#[cfg(windows)]
pub type Dir = OwnedHandle;

/// A directory's descriptor or handle, borrowed for one call.
#[cfg(unix)]
type At = RawFd;
#[cfg(windows)]
type At = RawHandle;

#[cfg(unix)]
fn raw(dir: &Dir) -> At {
    dir.as_raw_fd()
}

#[cfg(windows)]
fn raw(dir: &Dir) -> At {
    dir.as_raw_handle()
}

/// Extracts members under a directory held open by its descriptor.
pub struct Unpacker {
    dest: Dir,
    // Owners are not kept on Windows.
    #[cfg_attr(windows, allow(dead_code))]
    policy: Policy,
    summary: Summary,
    cancel: Option<&'static AtomicBool>,
    made: u64,
}

/// Why a parent directory could not be entered.
enum Blocked {
    Skip(&'static str),
    Io(io::Error),
}

impl Unpacker {
    /// `dest` must be a directory opened for reading. Nothing is written
    /// outside it. On Windows it must be opened with
    /// `FILE_FLAG_BACKUP_SEMANTICS`, as [`open_dir`] opens it.
    pub fn new(dest: Dir, policy: Policy) -> Unpacker {
        Unpacker {
            dest,
            policy,
            summary: Summary::default(),
            cancel: None,
            made: 0,
        }
    }

    /// Ends a file's copy when `flag` is raised and a read is interrupted,
    /// as a signal handler installed without `SA_RESTART` interrupts it. The
    /// temporary file goes, and [`Unpacker::entry`] returns an error of kind
    /// `Interrupted`.
    pub fn cancel_on(&mut self, flag: &'static AtomicBool) {
        self.cancel = Some(flag);
    }

    /// Writes one member, whose data is `data`. Reads at most `entry.size`
    /// bytes of it.
    pub fn entry(&mut self, entry: &Entry, data: &mut dyn Read) -> Result<Outcome, Error> {
        let Some(parts) = components(&entry.path)? else {
            // `.`, the root of the archive, which is the destination.
            return match entry.kind {
                Kind::Dir => Ok(Outcome::Written),
                _ => Err(Error::Unsafe("`.` is not a directory".into())),
            };
        };
        let (name, parents) = parts.split_last().expect("components are never empty");
        #[cfg(windows)]
        if let Some(why) = parts.iter().find_map(|part| windows::refused(part)) {
            return Ok(self.skip(entry, why));
        }
        let mut held: Option<Dir> = None;
        for component in parents {
            match self.enter(held.as_ref().map_or(raw(&self.dest), raw), component, 0o755) {
                Ok(dir) => held = Some(dir),
                Err(Blocked::Skip(why)) => return Ok(self.skip(entry, why)),
                Err(Blocked::Io(e)) => return Err(Error::Io(e)),
            }
        }
        let at = held.as_ref().map_or(raw(&self.dest), raw);
        match entry.kind {
            Kind::Dir => match self.enter(at, name, 0o700) {
                Ok(dir) => {
                    // Writable by its owner whatever the archive says, so
                    // the members after it can be written.
                    #[cfg(unix)]
                    check(unsafe {
                        libc::fchmod(dir.as_raw_fd(), ((entry.mode & 0o777) | 0o700) as _)
                    })?;
                    drop(dir);
                    self.summary.dirs += 1;
                    Ok(Outcome::Written)
                }
                Err(Blocked::Skip(why)) => Ok(self.skip(entry, why)),
                Err(Blocked::Io(e)) => Err(Error::Io(e)),
            },
            Kind::File => self.file(at, name, entry, data),
            #[cfg(unix)]
            Kind::Symlink => self.symlink(at, name, parents.len(), entry),
            #[cfg(windows)]
            Kind::Symlink => Ok(self.skip(entry, "links are not made on Windows")),
            Kind::Hardlink => Ok(self.skip(entry, "it is a hard link")),
            Kind::Other(_) => Ok(self.skip(entry, "it is a device, a FIFO or a socket")),
        }
    }

    /// What was written and what was left out.
    pub fn finish(self) -> Summary {
        self.summary
    }

    fn skip(&mut self, entry: &Entry, why: &'static str) -> Outcome {
        if self.summary.skipped.len() < MAX_LISTED {
            self.summary.skipped.push((entry.path.clone(), why));
        }
        self.summary.skipped_count += 1;
        Outcome::Skipped(why)
    }

    /// Opens the directory `name` in `at`, making it first when it is not
    /// there. A symlink or a file in its place is a reason to skip.
    #[cfg(unix)]
    fn enter(&self, at: At, name: &[u8], mode: u32) -> Result<Dir, Blocked> {
        let c_name = c_string(name);
        // SAFETY: a valid descriptor and a NUL-terminated name.
        let made = unsafe { libc::mkdirat(at, c_name.as_ptr(), mode as libc::mode_t) } == 0;
        if !made {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EEXIST) {
                return Err(Blocked::Io(e));
            }
        }
        // SAFETY: as above.
        let fd = unsafe {
            libc::openat(
                at,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
                    Err(Blocked::Skip(if is_symlink(at, &c_name) {
                        "a directory on its path is a symlink"
                    } else {
                        "a directory on its path is not a directory"
                    }))
                }
                _ => Err(Blocked::Io(e)),
            };
        }
        // SAFETY: openat returned a descriptor nothing else owns.
        let dir = unsafe { OwnedFd::from_raw_fd(fd) };
        if made && let Some((uid, gid)) = self.policy.owner {
            check(unsafe { libc::fchown(dir.as_raw_fd(), uid, gid) }).map_err(Blocked::Io)?;
        }
        Ok(dir)
    }

    fn temporary_name(&mut self) -> String {
        self.made += 1;
        format!(".enclo-tmp-{}-{}", std::process::id(), self.made)
    }

    #[cfg(unix)]
    fn file(
        &mut self,
        at: At,
        name: &[u8],
        entry: &Entry,
        data: &mut dyn Read,
    ) -> Result<Outcome, Error> {
        let temporary = c_string(self.temporary_name().as_bytes());
        // SAFETY: a valid descriptor and a NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                at,
                temporary.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(Error::Io(io::Error::last_os_error()));
        }
        // SAFETY: openat returned a descriptor nothing else owns.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let written = self.copy(entry.size, data, &mut file).and_then(|()| {
            check(unsafe { libc::fchmod(file.as_raw_fd(), (entry.mode & 0o777) as _) })?;
            if let Some((uid, gid)) = self.policy.owner {
                check(unsafe { libc::fchown(file.as_raw_fd(), uid, gid) })?;
            }
            Ok(())
        });
        drop(file);
        if let Err(e) = written {
            unlink(at, &temporary);
            return Err(e);
        }
        let outcome = self.replace(at, &temporary, name, entry)?;
        if outcome == Outcome::Written {
            self.summary.files += 1;
            self.summary.bytes += entry.size;
        }
        Ok(outcome)
    }

    /// Copies exactly `size` bytes, in blocks.
    fn copy(&self, size: u64, data: &mut dyn Read, out: &mut File) -> Result<(), Error> {
        let mut buffer = vec![0u8; CHUNK.min(size.max(1) as usize)];
        let mut left = size;
        while left > 0 {
            let want = left.min(buffer.len() as u64) as usize;
            match data.read(&mut buffer[..want]) {
                Ok(0) => return Err(Error::Format("the stream ends inside a member".into())),
                Ok(n) => {
                    out.write_all(&buffer[..n])?;
                    left -= n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if self.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return Err(Error::Io(e));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Err(Error::Format("the stream ends inside a member".into()));
                }
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn symlink(
        &mut self,
        at: At,
        name: &[u8],
        depth: usize,
        entry: &Entry,
    ) -> Result<Outcome, Error> {
        if !stays_inside(&entry.link, depth) {
            return Ok(self.skip(entry, "it is a link that points outside the destination"));
        }
        let temporary = c_string(self.temporary_name().as_bytes());
        let target = c_string(&entry.link);
        // SAFETY: valid NUL-terminated strings and a valid descriptor.
        check(unsafe { libc::symlinkat(target.as_ptr(), at, temporary.as_ptr()) })?;
        if let Some((uid, gid)) = self.policy.owner
            && let Err(e) = check(unsafe {
                libc::fchownat(at, temporary.as_ptr(), uid, gid, libc::AT_SYMLINK_NOFOLLOW)
            })
        {
            unlink(at, &temporary);
            return Err(Error::Io(e));
        }
        let outcome = self.replace(at, &temporary, name, entry)?;
        if outcome == Outcome::Written {
            self.summary.links += 1;
        }
        Ok(outcome)
    }

    /// Renames the finished temporary over `name`. A directory in the way
    /// skips the member.
    #[cfg(unix)]
    fn replace(
        &mut self,
        at: RawFd,
        temporary: &CString,
        name: &[u8],
        entry: &Entry,
    ) -> Result<Outcome, Error> {
        let c_name = c_string(name);
        // SAFETY: a valid descriptor and NUL-terminated names.
        if unsafe { libc::renameat(at, temporary.as_ptr(), at, c_name.as_ptr()) } == 0 {
            return Ok(Outcome::Written);
        }
        let e = io::Error::last_os_error();
        unlink(at, temporary);
        match e.raw_os_error() {
            Some(libc::EISDIR) | Some(libc::ENOTEMPTY) | Some(libc::EEXIST) => {
                Ok(self.skip(entry, "a directory is in its place"))
            }
            _ => Err(Error::Io(e)),
        }
    }
}

/// The components of a member's path, or `None` for `.`. Anything that is
/// not a plain relative path is [`Error::Unsafe`].
fn components(path: &[u8]) -> Result<Option<Vec<&[u8]>>, Error> {
    let shown = || String::from_utf8_lossy(&path[..path.len().min(200)]).into_owned();
    if path == b"." {
        return Ok(None);
    }
    if path.is_empty() {
        return Err(Error::Unsafe("a member has an empty path".into()));
    }
    if path.len() > MAX_PATH {
        return Err(Error::Unsafe(format!(
            "a member's path is {} bytes, over the {MAX_PATH} allowed",
            path.len()
        )));
    }
    if path.contains(&0) {
        return Err(Error::Unsafe("a member's path holds a NUL byte".into()));
    }
    if path.starts_with(b"/") {
        return Err(Error::Unsafe(format!("{:?} is an absolute path", shown())));
    }
    let parts: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
    if parts.len() > MAX_COMPONENTS {
        return Err(Error::Unsafe(format!(
            "{:?} has more than {MAX_COMPONENTS} components",
            shown()
        )));
    }
    for part in &parts {
        match *part {
            b"" => {
                return Err(Error::Unsafe(format!(
                    "{:?} has an empty component",
                    shown()
                )));
            }
            b"." | b".." => {
                return Err(Error::Unsafe(format!(
                    "{:?} has a `.` or `..` component",
                    shown()
                )));
            }
            part if part.len() > MAX_COMPONENT => {
                return Err(Error::Unsafe(format!(
                    "{:?} has a component over {MAX_COMPONENT} bytes",
                    shown()
                )));
            }
            _ => {}
        }
    }
    Ok(Some(parts))
}

/// Whether a link `depth` directories below the destination, pointing at
/// `target`, stays inside it when resolved by its words alone. Absolute
/// targets never do. A link inside may still point at another link: that
/// one was checked the same way when it was made, or skipped.
#[cfg_attr(windows, allow(dead_code))]
fn stays_inside(target: &[u8], depth: usize) -> bool {
    if target.is_empty() || target.starts_with(b"/") || target.contains(&0) {
        return false;
    }
    let mut level = depth as i64;
    for part in target.split(|&b| b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                level -= 1;
                if level < 0 {
                    return false;
                }
            }
            _ => level += 1,
        }
    }
    true
}

#[cfg(unix)]
type RawFd = std::os::fd::RawFd;

#[cfg(unix)]
fn is_symlink(at: RawFd, name: &CString) -> bool {
    // SAFETY: a zeroed stat is a valid buffer for fstatat to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a valid descriptor, a NUL-terminated name and a buffer.
    let looked =
        unsafe { libc::fstatat(at, name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) } == 0;
    looked && (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

#[cfg(unix)]
fn unlink(at: RawFd, name: &CString) {
    // SAFETY: a valid descriptor and a NUL-terminated name. A failure leaves
    // a temporary file behind, which is all it can do.
    unsafe {
        libc::unlinkat(at, name.as_ptr(), 0);
    }
}

#[cfg(unix)]
fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `components` has refused every NUL by the time a name gets here.
#[cfg(unix)]
fn c_string(bytes: &[u8]) -> CString {
    CString::new(bytes).expect("checked for NUL bytes")
}

/// Opens a directory to unpack into, as [`Unpacker::new`] takes it.
#[cfg(unix)]
pub fn open_dir(path: &std::path::Path) -> io::Result<Dir> {
    Ok(File::open(path)?.into())
}

/// Opens a directory to unpack into, as [`Unpacker::new`] takes it.
#[cfg(windows)]
pub fn open_dir(path: &std::path::Path) -> io::Result<Dir> {
    windows::open_dir(path)
}

#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Reader, Writer, pack::tests::temp, ustar};
    use std::fs;
    use std::io::Cursor;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::Path;

    fn unpack(bytes: &[u8], dest: &Path) -> Result<Summary, Error> {
        let mut unpacker = Unpacker::new(open_dir(dest).unwrap(), Policy::default());
        let mut reader = Reader::new(Cursor::new(bytes));
        while let Some(entry) = reader.next()? {
            unpacker.entry(&entry, &mut reader.data())?;
        }
        Ok(unpacker.finish())
    }

    /// A header with any flag, path and link, with nothing checked.
    fn raw(flag: u8, path: &[u8], link: &[u8], size: u64) -> Vec<u8> {
        ustar(flag, path, link, 0o644, 0, size).to_vec()
    }

    fn end(mut bytes: Vec<u8>) -> Vec<u8> {
        bytes.extend([0u8; 1024]);
        bytes
    }

    /// The destination's parent holds only the destination and the sibling
    /// that every test made: nothing was written beside it.
    fn nothing_outside(base: &Path) {
        let mut names: Vec<String> = fs::read_dir(base)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["dest", "sibling"]);
        let sibling: Vec<_> = fs::read_dir(base.join("sibling")).unwrap().collect();
        assert!(sibling.is_empty(), "something was written in the sibling");
    }

    fn setup(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = temp(name);
        fs::create_dir(base.join("dest")).unwrap();
        fs::create_dir(base.join("sibling")).unwrap();
        (base.clone(), base.join("dest"))
    }

    #[cfg(unix)]
    #[test]
    fn a_packed_tree_unpacks_to_the_same_tree() {
        let source = temp("roundtrip-source");
        fs::create_dir_all(source.join("dir/sub")).unwrap();
        fs::write(source.join("dir/sub/file"), vec![9u8; 70_000]).unwrap();
        fs::write(source.join("empty"), b"").unwrap();
        fs::set_permissions(source.join("empty"), fs::Permissions::from_mode(0o751)).unwrap();
        symlink("dir/sub/file", source.join("link")).unwrap();
        let mut writer = Writer::new(Vec::new());
        crate::pack(&source, &mut |_, _| true, false, &mut writer).unwrap();
        let bytes = writer.finish().unwrap();

        let (base, dest) = setup("roundtrip");
        let summary = unpack(&bytes, &dest).unwrap();
        assert_eq!(
            fs::read(dest.join("dir/sub/file")).unwrap(),
            vec![9u8; 70_000]
        );
        assert_eq!(fs::read(dest.join("empty")).unwrap(), b"");
        assert_eq!(
            fs::metadata(dest.join("empty")).unwrap().mode() & 0o777,
            0o751
        );
        assert_eq!(
            fs::read_link(dest.join("link")).unwrap(),
            Path::new("dir/sub/file")
        );
        assert_eq!(
            (summary.files, summary.dirs, summary.links, summary.bytes),
            (2, 2, 1, 70_000)
        );
        assert!(summary.skipped.is_empty());
        // No temporary file is left.
        assert!(!fs::read_dir(&dest).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".enclo-tmp")
        }));
        nothing_outside(&base);
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&source).unwrap();
    }

    #[test]
    fn paths_that_leave_the_destination_stop_the_extraction() {
        for path in [
            &b"/etc/evil"[..],
            b"a/../../b",
            b"../b",
            b"a/./b",
            b"a//b",
            &[b'x'; 300][..],
        ] {
            let (base, dest) = setup("unsafe");
            let mut bytes = raw(b'0', &path[..path.len().min(100)], b"", 1);
            if path.len() > 100 {
                bytes = Vec::new();
                let mut writer = Writer::new(&mut bytes);
                writer.file(path, 0o644, 0, 1, &mut &b"x"[..]).unwrap();
            } else {
                bytes.push(b'x');
                bytes.resize(1024, 0);
            }
            let err = unpack(&end(bytes), &dest).unwrap_err();
            assert!(matches!(err, Error::Unsafe(_)), "{path:?}: {err}");
            nothing_outside(&base);
            assert!(fs::read_dir(&dest).unwrap().next().is_none());
            fs::remove_dir_all(&base).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_is_never_written_through() {
        let (base, dest) = setup("planted");
        let sibling = base.join("sibling");
        // An archive's own link to outside, then a member through it.
        let mut bytes = Vec::new();
        {
            let mut w = Writer::new(&mut bytes);
            w.symlink(b"x", sibling.as_os_str().as_encoded_bytes(), 0)
                .unwrap();
            w.file(b"x/passwd", 0o644, 0, 4, &mut &b"evil"[..]).unwrap();
            w.symlink(b"up", b"..", 0).unwrap();
            w.file(b"up/y", 0o644, 0, 4, &mut &b"evil"[..]).unwrap();
            w.dir(b"z", 0o755, 0).unwrap();
            w.symlink(b"z/ok", b"../x", 0).unwrap();
            w.finish().unwrap();
        }
        let summary = unpack(&bytes, &dest).unwrap();
        let skipped: Vec<(String, &str)> = summary
            .skipped
            .iter()
            .map(|(p, why)| (String::from_utf8_lossy(p).into_owned(), *why))
            .collect();
        let outside = "it is a link that points outside the destination";
        assert_eq!(
            skipped,
            [("x".to_owned(), outside), ("up".to_owned(), outside)]
        );
        // With the links refused, the members after them land in real
        // directories inside the destination.
        assert_eq!(fs::read(dest.join("x/passwd")).unwrap(), b"evil");
        assert_eq!(fs::read(dest.join("up/y")).unwrap(), b"evil");
        assert!(fs::symlink_metadata(dest.join("x")).unwrap().is_dir());
        // A link that stays inside is made.
        assert_eq!(fs::read_link(dest.join("z/ok")).unwrap(), Path::new("../x"));
        nothing_outside(&base);

        // A link made by an earlier member is not written through either.
        let mut bytes = Vec::new();
        {
            let mut w = Writer::new(&mut bytes);
            w.symlink(b"inner", b"z", 0).unwrap();
            w.file(b"inner/f", 0o644, 0, 4, &mut &b"evil"[..]).unwrap();
            w.finish().unwrap();
        }
        let summary = unpack(&bytes, &dest).unwrap();
        assert_eq!(summary.skipped[0].1, "a directory on its path is a symlink");
        assert!(!dest.join("z/f").exists());

        // A symlink that was already in the destination is not followed.
        symlink(&sibling, dest.join("pre")).unwrap();
        let mut bytes = Vec::new();
        {
            let mut w = Writer::new(&mut bytes);
            w.file(b"pre/f", 0o644, 0, 4, &mut &b"evil"[..]).unwrap();
            w.finish().unwrap();
        }
        let summary = unpack(&bytes, &dest).unwrap();
        assert_eq!(summary.skipped[0].1, "a directory on its path is a symlink");
        fs::remove_file(dest.join("pre")).unwrap();
        nothing_outside(&base);
        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_devices_and_special_modes_are_left_out_or_masked() {
        let (base, dest) = setup("special");
        let mut bytes = Vec::new();
        bytes.extend(raw(b'1', b"hard", b"/etc/passwd", 0));
        bytes.extend(raw(b'3', b"dev", b"", 0));
        bytes.extend(raw(b'6', b"fifo", b"", 0));
        let mut suid = ustar(b'0', b"suid", b"", 0o4755, 0, 1);
        // Recompute the checksum for the edited mode.
        suid[148..156].fill(b' ');
        let sum: u32 = suid.iter().map(|&b| u32::from(b)).sum();
        suid[148..154].copy_from_slice(format!("{sum:06o}").as_bytes());
        suid[154] = 0;
        bytes.extend(suid);
        let mut data = vec![b'#'];
        data.resize(512, 0);
        bytes.extend(data);
        let summary = unpack(&end(bytes), &dest).unwrap();
        assert_eq!(summary.skipped.len(), 3);
        assert!(!dest.join("hard").exists() && !dest.join("dev").exists());
        assert_eq!(
            fs::metadata(dest.join("suid")).unwrap().mode() & 0o7777,
            0o755
        );
        nothing_outside(&base);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_same_name_twice_keeps_the_last_and_a_directory_in_the_way_is_skipped() {
        let (base, dest) = setup("twice");
        let mut bytes = Vec::new();
        {
            let mut w = Writer::new(&mut bytes);
            w.file(b"f", 0o644, 0, 5, &mut &b"first"[..]).unwrap();
            w.file(b"f", 0o644, 0, 6, &mut &b"second"[..]).unwrap();
            w.dir(b"d", 0o755, 0).unwrap();
            w.file(b"d/inner", 0o644, 0, 1, &mut &b"i"[..]).unwrap();
            w.file(b"d", 0o644, 0, 1, &mut &b"x"[..]).unwrap();
            w.finish().unwrap();
        }
        let summary = unpack(&bytes, &dest).unwrap();
        assert_eq!(fs::read(dest.join("f")).unwrap(), b"second");
        assert_eq!(
            summary.skipped,
            [(b"d".to_vec(), "a directory is in its place")]
        );
        assert_eq!(fs::read(dest.join("d/inner")).unwrap(), b"i");
        nothing_outside(&base);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_stream_cut_inside_a_file_leaves_no_file_at_all() {
        let (base, dest) = setup("cut");
        let mut bytes = Vec::new();
        {
            let mut w = Writer::new(&mut bytes);
            w.file(b"whole", 0o644, 0, 3, &mut &b"abc"[..]).unwrap();
            w.file(b"half", 0o644, 0, 10_000, &mut &[1u8; 10_000][..])
                .unwrap();
            w.finish().unwrap();
        }
        let err = unpack(&bytes[..1024 + 512 + 4000], &dest).unwrap_err();
        assert!(matches!(err, Error::Format(_)), "{err}");
        let mut names: Vec<String> = fs::read_dir(&dest)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["whole"]);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn skipped_members_are_counted_and_only_the_first_are_named() {
        let (base, dest) = setup("many");
        let mut bytes = Vec::new();
        for n in 0..(MAX_LISTED + 5) {
            bytes.extend(raw(b'3', format!("dev{n}").as_bytes(), b"", 0));
        }
        let summary = unpack(&end(bytes), &dest).unwrap();
        assert_eq!(summary.skipped.len(), MAX_LISTED);
        assert_eq!(summary.skipped_count, (MAX_LISTED + 5) as u64);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn lexical_link_checks() {
        assert!(stays_inside(b"a/b", 0));
        assert!(stays_inside(b"..", 1));
        assert!(stays_inside(b"../x/../y", 1));
        assert!(!stays_inside(b"..", 0));
        assert!(!stays_inside(b"a/../..", 0));
        assert!(!stays_inside(b"/etc", 3));
        assert!(!stays_inside(b"", 0));
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_planted_junction_is_never_written_through_and_links_are_not_made() {
        let (base, dest) = setup("junction");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(dest.join("pre"))
            .arg(base.join("sibling"))
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let mut bytes = Vec::new();
        {
            let mut w = Writer::new(&mut bytes);
            w.file(b"pre/escaped", 0o644, 0, 1, &mut &b"x"[..]).unwrap();
            w.symlink(b"link", b"f", 0).unwrap();
            w.file(b"f", 0o644, 0, 2, &mut &b"ok"[..]).unwrap();
            w.finish().unwrap();
        }
        let summary = unpack(&bytes, &dest).unwrap();
        assert_eq!(
            summary.skipped,
            [
                (
                    b"pre/escaped".to_vec(),
                    "a directory on its path is a symlink"
                ),
                (b"link".to_vec(), "links are not made on Windows"),
            ]
        );
        assert_eq!(fs::read(dest.join("f")).unwrap(), b"ok");
        fs::remove_dir(dest.join("pre")).unwrap();
        nothing_outside(&base);
        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_names_windows_cannot_hold_are_skipped() {
        let (base, dest) = setup("names");
        let mut bytes = Vec::new();
        {
            let mut w = Writer::new(&mut bytes);
            for name in [
                &b"a:stream"[..],
                b"back\\slash",
                b"dot.",
                b"con.txt",
                b"d/nul",
                b"ok",
            ] {
                w.file(name, 0o644, 0, 1, &mut &b"x"[..]).unwrap();
            }
            w.finish().unwrap();
        }
        let summary = unpack(&bytes, &dest).unwrap();
        assert_eq!(summary.files, 1);
        assert_eq!(summary.skipped_count, 5);
        let names: Vec<String> = fs::read_dir(&dest)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["ok"]);
        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_packed_tree_unpacks_to_the_same_tree() {
        let source = temp("win-roundtrip-source");
        fs::create_dir_all(source.join("dir/sub")).unwrap();
        fs::write(source.join("dir/sub/file"), vec![9u8; 70_000]).unwrap();
        fs::write(source.join("empty"), b"").unwrap();
        let mut writer = Writer::new(Vec::new());
        let packed = crate::pack(&source, &mut |_, _| true, false, &mut writer).unwrap();
        assert_eq!((packed.files, packed.dirs), (2, 3));
        let bytes = writer.finish().unwrap();
        let mut reader = Reader::new(Cursor::new(&bytes[..]));
        let mut names = Vec::new();
        while let Some(entry) = reader.next().unwrap() {
            assert_eq!(entry.mode & 0o777, 0o755);
            names.push(String::from_utf8(entry.path).unwrap());
        }
        assert_eq!(names, [".", "dir", "dir/sub", "dir/sub/file", "empty"]);
        let (base, dest) = setup("win-roundtrip");
        let summary = unpack(&bytes, &dest).unwrap();
        assert_eq!((summary.files, summary.dirs, summary.bytes), (2, 2, 70_000));
        assert_eq!(
            fs::read(dest.join("dir/sub/file")).unwrap(),
            vec![9u8; 70_000]
        );
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&source).unwrap();
    }
}
