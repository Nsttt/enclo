//! `enclo pull`: a path in a sandbox onto the host.
//!
//! The agent's `tar-out` helper sends the path as a tar stream, and the
//! host writes it with `enclo_tar::Unpacker`, which trusts nothing in it:
//! the guest wrote every byte. Where it lands works as `cp -r` would:
//!
//! - DEST is an existing directory: the target is DEST/<name of PATH>.
//!   Otherwise DEST is the target, and its parent must exist.
//! - The target does not exist: the stream is written into a staging
//!   directory beside it, `.enclo-pull-<pid>-<n>`, which is renamed into
//!   place when it is whole. A pull that fails or is interrupted removes it,
//!   and one killed outright leaves it for the next pull into that
//!   directory to sweep, once its process is gone.
//! - The target is a directory and PATH is one: merged, nothing deleted.
//! - The target is a file and PATH is one: replaced in one rename.
//! - A directory where a file goes, or the other way round: conflict.

use std::fs;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use enclo_ctl::Frame;
use enclo_tar::{Entry, Kind, Policy, Reader, Unpacker};

use crate::ctl::Conn;
use crate::error::{Code, coded};
use crate::home::{Dist, Home};
use crate::id::SandboxId;
use crate::push::{self, check_guest_path};
use crate::vm;

const STAGING_PREFIX: &str = ".enclo-pull-";

/// What a pull wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullSummary {
    pub target: PathBuf,
    pub exec: u64,
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub bytes: u64,
    /// Member paths left out, and why: links that point outside, devices.
    /// The first `enclo_tar::MAX_LISTED` of them.
    pub skipped: Vec<(Vec<u8>, &'static str)>,
    pub skipped_count: u64,
}

/// The name a path in the sandbox has, its last component.
fn name_of(path: &str) -> Result<&str> {
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if name.is_empty() || name == "." || name == ".." {
        return Err(coded(
            Code::InvalidArgument,
            format!("{path:?} does not name a file or a directory to pull. Name one below /"),
        ));
    }
    Ok(name)
}

/// Where a pull of a path called `name` to `dest` lands.
pub fn target_of(dest: &Path, name: &str) -> Result<PathBuf> {
    if dest.is_dir() {
        return Ok(dest.join(name));
    }
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        return Err(coded(
            Code::NotFound,
            format!("{} does not exist", parent.display()),
        ));
    }
    Ok(dest.to_owned())
}

/// Copies `path` from the sandbox to `dest` on the host.
pub fn pull(
    home: &Home,
    dist: &Dist,
    id: &SandboxId,
    path: &str,
    dest: &Path,
    deadline: Instant,
) -> Result<PullSummary> {
    check_guest_path(path, "the path to pull")?;
    let name = name_of(path)?;
    let target = target_of(dest, name)?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_owned();
    sweep(&parent);
    let existing = fs::symlink_metadata(&target).ok();

    let (exec, mut conn) = push::start(home, dist, id, "tar-out", path, deadline)?;
    // Nothing goes to the helper's stdin.
    let _ = conn.send_data(&[]);
    let mut stream = FromStream {
        conn: &mut conn,
        pending: Vec::new(),
        at: 0,
        exit: None,
    };
    let outcome = write(&mut stream, &target, &parent, name, existing.as_ref());
    let exit = stream.exit.take();
    let written = match outcome {
        Ok(written) => written,
        Err(e) => {
            // Dropping the connection ends the helper.
            drop(conn);
            return Err(e);
        }
    };
    let result = push::finish(home, id, exec, &mut conn, exit)?;
    let ended = push::ended(home, id, &result, "the pull", path);
    let summary = match (ended, written) {
        (Ok(_), Some((summary, staged))) => {
            if let Some(staged) = staged {
                staged.commit(&target)?;
            }
            summary
        }
        (Err(e), Some((_, staged))) => {
            drop(staged);
            return Err(e);
        }
        (Err(e), None) => return Err(e),
        (Ok(_), None) => {
            return Err(coded(
                Code::Internal,
                format!("the sandbox sent nothing for {path}"),
            ));
        }
    };
    Ok(PullSummary {
        target,
        exec,
        files: summary.files,
        dirs: summary.dirs,
        links: summary.links,
        bytes: summary.bytes,
        skipped: summary.skipped,
        skipped_count: summary.skipped_count,
    })
}

/// A staging directory, removed when dropped unless committed.
struct Staged {
    dir: PathBuf,
    /// What is renamed onto the target: the directory itself, or the one
    /// member in it.
    what: PathBuf,
    committed: bool,
}

impl Staged {
    fn commit(mut self, target: &Path) -> Result<()> {
        fs::rename(&self.what, target).map_err(|e| host_error(e, target))?;
        self.committed = true;
        if self.what != self.dir {
            let _ = fs::remove_dir_all(&self.dir);
        }
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.committed || self.what != self.dir {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// Reads the archive and writes it. `None` when the stream held no member,
/// which is how a path that does not exist ends.
#[allow(clippy::type_complexity)]
fn write(
    stream: &mut FromStream,
    target: &Path,
    parent: &Path,
    name: &str,
    existing: Option<&fs::Metadata>,
) -> Result<Option<(enclo_tar::Summary, Option<Staged>)>> {
    let mut reader = Reader::new(stream);
    let first = match reader.next() {
        Ok(Some(first)) => first,
        Ok(None) => return Ok(None),
        Err(e) => return Err(tar_error(e, target)),
    };
    let is_tree = first.kind == Kind::Dir && first.path == b".";
    match existing {
        Some(meta) if meta.is_dir() && !is_tree => {
            return Err(coded(
                Code::Conflict,
                format!("{} is a directory, and {name} is not", target.display()),
            ));
        }
        Some(meta) if !meta.is_dir() && is_tree => {
            return Err(coded(
                Code::Conflict,
                format!(
                    "{} exists and is not a directory, and {name} is one",
                    target.display()
                ),
            ));
        }
        _ => {}
    }
    // A tree merged into the directory that is there. Anything else is
    // written aside and renamed into place.
    let (into, staged) = if is_tree && existing.is_some() {
        (target.to_owned(), None)
    } else {
        let dir = stage(parent)?;
        let what = if is_tree {
            dir.clone()
        } else {
            dir.join(member_name(&first)?)
        };
        (
            dir.clone(),
            Some(Staged {
                dir,
                what,
                committed: false,
            }),
        )
    };
    // A tree written aside gets the mode of the directory it was, as the
    // unpacker gives any directory: owner-writable, no special bits.
    if is_tree && staged.is_some() {
        fs::set_permissions(
            &into,
            fs::Permissions::from_mode((first.mode & 0o777) | 0o700),
        )
        .with_context(|| format!("setting the mode of {}", into.display()))?;
    }
    let fd: OwnedFd = fs::File::open(&into)
        .with_context(|| format!("opening {}", into.display()))?
        .into();
    let mut unpacker = Unpacker::new(fd, Policy::default());
    let mut next: Option<Entry> = Some(first);
    while let Some(entry) = next {
        if vm::INTERRUPTED.load(Ordering::Relaxed) {
            return Err(coded(Code::Internal, "interrupted"));
        }
        unpacker
            .entry(&entry, &mut reader.data())
            .map_err(|e| tar_error(e, target))?;
        next = reader.next().map_err(|e| tar_error(e, target))?;
    }
    Ok(Some((unpacker.finish(), staged)))
}

/// The name a single member has, which is the one thing a stream of a file
/// holds. Checked by the unpacker as well.
fn member_name(entry: &Entry) -> Result<PathBuf> {
    let name = std::str::from_utf8(&entry.path).unwrap_or("");
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(coded(
            Code::UnsafePath,
            "the sandbox sent a file under a name that is not a single component",
        ));
    }
    Ok(PathBuf::from(name))
}

fn tar_error(e: enclo_tar::Error, target: &Path) -> anyhow::Error {
    match e {
        enclo_tar::Error::Unsafe(why) => coded(
            Code::UnsafePath,
            format!(
                "the sandbox sent {why}, and the pull to {} was stopped",
                target.display()
            ),
        ),
        enclo_tar::Error::Io(e) => host_error(e, target),
        enclo_tar::Error::Format(why) => coded(
            Code::Unavailable,
            format!("the pull to {} was cut short: {why}", target.display()),
        ),
    }
}

fn host_error(e: io::Error, target: &Path) -> anyhow::Error {
    if e.raw_os_error() == Some(libc::ENOSPC) {
        return coded(
            Code::InsufficientStorage,
            format!("the host volume that holds {} is full", target.display()),
        );
    }
    anyhow::Error::new(e).context(format!("writing {}", target.display()))
}

/// Makes a staging directory in `parent`, private to this user.
fn stage(parent: &Path) -> Result<PathBuf> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let dir = parent.join(format!(
        "{STAGING_PREFIX}{}-{}{nanos}",
        std::process::id(),
        MADE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| host_error(e, &dir))?;
    Ok(dir)
}

/// Removes staging directories in `parent` whose process is gone. One of a
/// process that runs is a pull in progress.
fn sweep(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let me = unsafe { libc::getuid() };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(STAGING_PREFIX)) else {
            continue;
        };
        let Some(pid) = rest.split('-').next().and_then(|p| p.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_dir() || meta.uid() != me {
            continue;
        }
        // SAFETY: signal 0 only asks whether the process exists.
        let alive = pid > 0
            && (unsafe { libc::kill(pid, 0) } == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM));
        if !alive {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// The stream's stdout as a reader. It ends at the exit event, which it
/// keeps.
struct FromStream<'a> {
    conn: &'a mut Conn,
    pending: Vec<u8>,
    at: usize,
    exit: Option<serde_json::Value>,
}

impl Read for FromStream<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.at == self.pending.len() {
            if self.exit.is_some() {
                return Ok(0);
            }
            if vm::INTERRUPTED.load(Ordering::Relaxed) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            match self
                .conn
                .next_frame(Some(Instant::now() + std::time::Duration::from_millis(250)))?
            {
                None => continue,
                Some(Frame::Data { bytes, .. }) => {
                    self.pending = bytes;
                    self.at = 0;
                }
                Some(Frame::Json(value)) => self.exit = Some(value),
                Some(Frame::Eof) => return Ok(0),
            }
        }
        let n = buffer.len().min(self.pending.len() - self.at);
        buffer[..n].copy_from_slice(&self.pending[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("enclo-pull-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_target_is_found_as_cp_finds_it() {
        let base = temp("target");
        fs::create_dir(base.join("existing")).unwrap();
        assert_eq!(
            target_of(&base.join("existing"), "app").unwrap(),
            base.join("existing/app")
        );
        assert_eq!(
            target_of(&base.join("new"), "app").unwrap(),
            base.join("new")
        );
        let err = target_of(&base.join("missing/new"), "app").unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::NotFound);
        assert_eq!(name_of("/root/app/").unwrap(), "app");
        assert_eq!(name_of("/etc/hosts").unwrap(), "hosts");
        assert!(name_of("/").is_err());
        assert!(name_of("/a/..").is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_staging_directory_of_a_dead_process_is_swept_and_a_live_one_kept() {
        let base = temp("sweep");
        // A pid that is not running: the largest a pid can be, past any
        // real one on these systems.
        let dead = base.join(format!("{STAGING_PREFIX}99999999-1"));
        let live = base.join(format!("{STAGING_PREFIX}{}-1", std::process::id()));
        let other = base.join("unrelated");
        for dir in [&dead, &live, &other] {
            fs::create_dir(dir).unwrap();
        }
        sweep(&base);
        assert!(!dead.exists());
        assert!(live.exists() && other.exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_staged_pull_that_is_dropped_leaves_nothing() {
        let base = temp("staged");
        let dir = stage(&base).unwrap();
        fs::write(dir.join("half"), b"x").unwrap();
        drop(Staged {
            dir: dir.clone(),
            what: dir.clone(),
            committed: false,
        });
        assert!(fs::read_dir(&base).unwrap().next().is_none());

        // Committed, a single member is renamed into place and the staging
        // directory goes.
        let dir = stage(&base).unwrap();
        fs::write(dir.join("file"), b"data").unwrap();
        Staged {
            dir: dir.clone(),
            what: dir.join("file"),
            committed: false,
        }
        .commit(&base.join("out"))
        .unwrap();
        assert_eq!(fs::read(base.join("out")).unwrap(), b"data");
        assert!(!dir.exists());
        fs::remove_dir_all(&base).unwrap();
    }
}
