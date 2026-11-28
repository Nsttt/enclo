//! `/enclo-agent fs tar-in DEST` and `/enclo-agent fs tar-out PATH`: the
//! agent started again by `exec::spawn` to move files between the host and
//! the workload, as a tar stream on stdin or stdout.
//!
//! It runs outside the workload's root, so it works whatever the workload
//! did to its own programs, and its first act is to enter that root. Paths
//! are the workload's.
//!
//! - `tar-in DEST` makes DEST and its parents, then extracts the archive on
//!   stdin into it with `enclo_tar::Unpacker`, owned by root. SIGTERM ends
//!   it with the file it was writing removed, so a cut transfer leaves only
//!   whole files.
//! - `tar-out PATH` writes PATH to stdout: a directory as `.` and the tree
//!   under it, not crossing into another filesystem; anything else as one
//!   member named by its last component.
//!
//! The last line on stderr is one JSON object,
//! `{"files":N,"dirs":N,"links":N,"bytes":N,"skipped":N}`. The host reads it
//! as untrusted text. Exit codes: 0, 1 for any other failure, 28 when the
//! disk is full, 66 when PATH does not exist.

use std::ffi::{CString, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use enclo_tar::{Error, Policy, Reader, Unpacker, Writer, pack};

use crate::guest::ROOT_DIR;

const EXIT_OK: i32 = 0;
const EXIT_FAILED: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_NO_SPACE: i32 = 28;
const EXIT_MISSING: i32 = 66;

/// How many skipped paths are named on stderr before the count.
const NAMED_SKIPS: usize = 20;

/// Raised by SIGTERM during `tar-in`.
static TERMINATED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERMINATED.store(true, Ordering::Relaxed);
}

/// Runs the helper named by `args`, the words after `fs`, and exits.
pub fn helper(args: &[OsString]) -> ! {
    let code = match enter_root() {
        Err(e) => {
            eprintln!("enclo-agent fs: entering the workload root: {e}");
            EXIT_FAILED
        }
        Ok(()) => match args {
            [op, dest] if op == "tar-in" => tar_in(Path::new(dest)),
            [op, path] if op == "tar-out" => tar_out(Path::new(path)),
            _ => {
                eprintln!("usage: enclo-agent fs tar-in DEST | tar-out PATH");
                EXIT_USAGE
            }
        },
    };
    std::process::exit(code)
}

fn enter_root() -> io::Result<()> {
    let root = CString::new(ROOT_DIR).expect("a constant without NUL");
    // SAFETY: a NUL-terminated path; this process has no other threads.
    if unsafe { libc::chroot(root.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    std::env::set_current_dir("/")
}

/// Prints the summary line and returns `code`.
fn report(code: i32, files: u64, dirs: u64, links: u64, bytes: u64, skipped: usize) -> i32 {
    eprintln!(
        "{{\"files\":{files},\"dirs\":{dirs},\"links\":{links},\"bytes\":{bytes},\
         \"skipped\":{skipped}}}"
    );
    code
}

fn exit_for(e: &Error) -> i32 {
    match e {
        Error::Io(e) if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) => {
            EXIT_NO_SPACE
        }
        _ => EXIT_FAILED,
    }
}

fn tar_in(dest: &Path) -> i32 {
    // Without SA_RESTART, so a read of stdin that SIGTERM interrupts
    // returns, and the unpacker removes the file it was writing.
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_term as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
    }
    if !dest.is_absolute() {
        eprintln!("enclo-agent fs: {} is not an absolute path", dest.display());
        return report(EXIT_USAGE, 0, 0, 0, 0, 0);
    }
    if let Err(e) = fs::create_dir_all(dest) {
        eprintln!("enclo-agent fs: making {}: {e}", dest.display());
        let code = exit_for(&Error::Io(e));
        return report(code, 0, 0, 0, 0, 0);
    }
    let dir: OwnedFd = match File::open(dest) {
        Ok(file) if file.metadata().is_ok_and(|m| m.is_dir()) => file.into(),
        Ok(_) => {
            eprintln!("enclo-agent fs: {} is not a directory", dest.display());
            return report(EXIT_FAILED, 0, 0, 0, 0, 0);
        }
        Err(e) => {
            eprintln!("enclo-agent fs: opening {}: {e}", dest.display());
            return report(EXIT_FAILED, 0, 0, 0, 0, 0);
        }
    };
    let sync_fd = std::os::fd::AsRawFd::as_raw_fd(&dir);
    // The descriptor stays open in the unpacker until the end, where the
    // filesystem is synced through a copy of it.
    // SAFETY: dup of a descriptor this process holds.
    let sync_copy = unsafe { libc::dup(sync_fd) };
    let mut unpacker = Unpacker::new(
        dir,
        Policy {
            owner: Some((0, 0)),
        },
    );
    unpacker.cancel_on(&TERMINATED);
    let stdin = io::stdin();
    let mut reader = Reader::new(stdin.lock());
    let failed = loop {
        if TERMINATED.load(Ordering::Relaxed) {
            break Some(Error::Io(io::Error::from(io::ErrorKind::Interrupted)));
        }
        match reader.next() {
            Ok(Some(entry)) => {
                if let Err(e) = unpacker.entry(&entry, &mut reader.data()) {
                    break Some(e);
                }
            }
            Ok(None) => break None,
            Err(e) => break Some(e),
        }
    };
    let summary = unpacker.finish();
    if sync_copy >= 0 {
        // SAFETY: a descriptor this process holds, closed once.
        unsafe {
            libc::syncfs(sync_copy);
            libc::close(sync_copy);
        }
    }
    for (path, why) in summary.skipped.iter().take(NAMED_SKIPS) {
        eprintln!(
            "enclo-agent fs: skipped {}: {why}",
            String::from_utf8_lossy(path)
        );
    }
    let code = match &failed {
        None => {
            // Whatever follows the archive's end, padding to a record size
            // most often, is read so the sender is never left blocked.
            let _ = io::copy(&mut reader.into_inner(), &mut io::sink());
            EXIT_OK
        }
        Some(e) => {
            eprintln!("enclo-agent fs: extracting into {}: {e}", dest.display());
            exit_for(e)
        }
    };
    report(
        code,
        summary.files,
        summary.dirs,
        summary.links,
        summary.bytes,
        summary.skipped_count as usize,
    )
}

fn tar_out(path: &Path) -> i32 {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!("enclo-agent fs: {} does not exist", path.display());
            return report(EXIT_MISSING, 0, 0, 0, 0, 0);
        }
        Err(e) => {
            eprintln!("enclo-agent fs: {}: {e}", path.display());
            return report(EXIT_FAILED, 0, 0, 0, 0, 0);
        }
    };
    let stdout = io::stdout();
    let mut writer = Writer::new(BufWriter::with_capacity(64 * 1024, stdout.lock()));
    let written: Result<(u64, u64, u64, u64, usize), Error> = if meta.is_dir() {
        pack(path, &mut |_, _| true, true, &mut writer).map(|summary| {
            for (path, why) in summary.skipped.iter().take(NAMED_SKIPS) {
                eprintln!("enclo-agent fs: skipped {}: {why}", path.display());
            }
            (
                summary.files,
                summary.dirs,
                summary.links,
                summary.bytes,
                summary.skipped.len(),
            )
        })
    } else {
        one(path, &meta, &mut writer)
    };
    let finished = written.and_then(|counts| {
        writer.finish()?.flush()?;
        Ok(counts)
    });
    match finished {
        Ok((files, dirs, links, bytes, skipped)) => {
            report(EXIT_OK, files, dirs, links, bytes, skipped)
        }
        Err(e) => {
            eprintln!("enclo-agent fs: sending {}: {e}", path.display());
            report(exit_for(&e), 0, 0, 0, 0, 0)
        }
    }
}

/// A path that is not a directory, as one member named by its last
/// component.
fn one<W: Write>(
    path: &Path,
    meta: &fs::Metadata,
    writer: &mut Writer<W>,
) -> Result<(u64, u64, u64, u64, usize), Error> {
    let name = path
        .file_name()
        .map(|name| name.as_bytes().to_vec())
        .unwrap_or_else(|| b"file".to_vec());
    let mtime = meta.mtime().max(0) as u64;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        writer.symlink(&name, target.as_os_str().as_bytes(), mtime)?;
        return Ok((0, 0, 1, 0, 0));
    }
    if !meta.is_file() {
        eprintln!(
            "enclo-agent fs: {} is a device, a FIFO or a socket",
            path.display()
        );
        return Ok((0, 0, 0, 0, 1));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let size = file.metadata()?.len();
    writer.file(&name, meta.mode(), mtime, size, &mut file as &mut dyn Read)?;
    Ok((1, 0, 0, size, 0))
}
