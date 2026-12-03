//! The guest console, kept to a bounded size on the host.
//!
//! libkrun writes whatever the guest sends to its console to a path it is
//! given, and puts no limit on it. The guest decides how much that is: one
//! `cat /dev/zero > /dev/console` would fill the host's disk. So the path
//! libkrun gets is a named pipe, and a thread here drains the pipe into
//! `console.log`, which only ever holds the end of what was written.
//!
//! The console is read by people, and only its end is: it is where a guest
//! that failed to boot explains itself. Nothing else depends on it.
//!
//! Windows has no named pipe a path opens the way Unix's does, and a pipe
//! whose reader died would stop the guest's console there too. So on
//! Windows the VM process captures the console itself: [`capture_in_vm`]
//! gives libkrun the write end of an anonymous pipe and keeps the end of
//! what comes out of it in `console.log`, and the supervisor's [`capture`]
//! only waits a moment in [`Capture::settle`]. The console then flows for
//! exactly as long as the VM runs, whether the supervisor lives or not.
//!
//! What this file leaves out: guest input. The console has none.

use std::collections::VecDeque;
#[cfg(unix)]
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
#[cfg(any(unix, test))]
use std::time::Instant;

use anyhow::{Context, Result};
use enclo_sys::fs::OpenOptionsExt;

/// How much of the console survives a rotation: more than a failure report
/// ever reads.
const KEEP_BYTES: usize = 64 * 1024;
/// The most `console.log` ever holds. When the next write would pass it, the
/// file is cut back to its last [`KEEP_BYTES`].
const MAX_LOG_BYTES: u64 = 256 * 1024;

/// The end of the console, as it goes to the file.
struct Log {
    file: File,
    /// How much the file holds now.
    written: u64,
    /// The last [`KEEP_BYTES`] of everything written, for a rotation.
    tail: VecDeque<u8>,
}

impl Log {
    fn new(file: File) -> Log {
        Log {
            file,
            written: 0,
            tail: VecDeque::with_capacity(KEEP_BYTES),
        }
    }

    /// Adds one chunk. A failed write is not reported: the console is a
    /// convenience, and the guest must never be held up or stopped because
    /// the host could not keep a copy of it.
    fn append(&mut self, data: &[u8], keep: usize, max: u64) {
        let fresh = &data[data.len().saturating_sub(keep)..];
        let room = keep - fresh.len();
        let extra = self.tail.len().saturating_sub(room);
        self.tail.drain(..extra);
        self.tail.extend(fresh);

        if self.written + data.len() as u64 <= max {
            if self.file.write_all(data).is_ok() {
                self.written += data.len() as u64;
            }
            return;
        }
        // Start the file again with only the end of what there was.
        let (first, second) = self.tail.as_slices();
        let rewritten = self
            .file
            .set_len(0)
            .and_then(|()| self.file.seek(SeekFrom::Start(0)))
            .and_then(|_| self.file.write_all(first))
            .and_then(|()| self.file.write_all(second));
        self.written = match rewritten {
            Ok(()) => self.tail.len() as u64,
            // Unknown, so the next chunk tries a fresh start again.
            Err(_) => max,
        };
    }
}

/// The running capture of one VM's console.
#[cfg(unix)]
pub struct Capture {
    /// The read end of the pipe, owned by the draining thread.
    reader: RawFd,
    /// Held by the draining thread while it has bytes that are not in the
    /// file yet.
    writing: Arc<Mutex<()>>,
}

/// Makes `pipe` a named pipe for libkrun to write the console to and starts
/// the thread that keeps the end of it in `log`. Both paths are created with
/// the owner as their only reader, since a console can show secrets.
#[cfg(unix)]
pub fn capture(pipe: &Path, log: &Path) -> Result<Capture> {
    match std::fs::remove_file(pipe) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("removing a stale console pipe"),
    }
    let c_pipe = CString::new(pipe.as_os_str().as_bytes()).context("the console pipe's path")?;
    // SAFETY: the path is a valid C string for the length of the call.
    if unsafe { libc::mkfifo(c_pipe.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("creating the console pipe {}", pipe.display()));
    }

    // Opening a pipe for reading waits for a writer unless it is asked not
    // to, and libkrun only opens its end when the VM starts.
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipe)
        .context("opening the console pipe")?;
    // A write end of this process's own, never written to. With it open the
    // reader never sees the end of the file, whatever libkrun does with its
    // end, so a plain blocking read is all the thread needs.
    let keep_open = OpenOptions::new()
        .write(true)
        .open(pipe)
        .context("opening the console pipe for writing")?;
    // SAFETY: fcntl on a descriptor this function owns, with no pointers.
    unsafe {
        let flags = libc::fcntl(reader.as_raw_fd(), libc::F_GETFL);
        if flags == -1
            || libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) == -1
        {
            return Err(io::Error::last_os_error()).context("setting up the console pipe");
        }
    }

    let file = create_log(log)?;

    let writing = Arc::new(Mutex::new(()));
    let capture = Capture {
        reader: reader.as_raw_fd(),
        writing: Arc::clone(&writing),
    };
    thread::Builder::new()
        .name("console".to_owned())
        .spawn(move || {
            let _keep_open = keep_open;
            let mut log = Log::new(file);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    // Cannot happen while this process holds a write end.
                    Ok(0) => thread::sleep(Duration::from_millis(10)),
                    Ok(n) => {
                        let _held = writing.lock().unwrap_or_else(|p| p.into_inner());
                        log.append(&buf[..n], KEEP_BYTES, MAX_LOG_BYTES);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        })
        .context("starting the console thread")?;
    Ok(capture)
}

fn create_log(log: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(log)
        .with_context(|| format!("creating {}", log.display()))
}

/// The supervisor's side of the console on Windows, where the VM process
/// captures it: see the module's comment.
#[cfg(windows)]
pub struct Capture;

/// Nothing to set up on Windows, where the VM process captures the console.
#[cfg(windows)]
pub fn capture(_pipe: &Path, _log: &Path) -> Result<Capture> {
    Ok(Capture)
}

#[cfg(windows)]
impl Capture {
    /// Waits a moment for the VM process to put what the guest wrote last
    /// into the log. That process is the one that reads the pipe, so a
    /// moment is all the supervisor can give it.
    pub fn settle(&self) {
        thread::sleep(Duration::from_millis(50));
    }
}

/// Makes the pipe for libkrun to write the guest's console to, in the VM
/// process, and starts the thread that keeps the end of it in `log`.
/// Returns the pipe's write end, for libkrun.
#[cfg(windows)]
pub fn capture_in_vm(log: &Path) -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Pipes::CreatePipe;

    let file = create_log(log)?;
    let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: two places for the handles. No security attributes, so
    // neither end is inherited by a child.
    if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 64 * 1024) } == 0 {
        return Err(io::Error::last_os_error()).context("creating the console pipe");
    }
    // SAFETY: CreatePipe made both handles, and nothing else owns them.
    let (read, write) = unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        )
    };
    let mut reader = File::from(read);
    thread::Builder::new()
        .name("console".to_owned())
        .spawn(move || {
            let mut log = Log::new(file);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => log.append(&buf[..n], KEEP_BYTES, MAX_LOG_BYTES),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        })
        .context("starting the console thread")?;
    Ok(write)
}

#[cfg(unix)]
impl Capture {
    /// Waits, for a moment at most, until what the guest has written so far
    /// is in the log file. A failure report calls this before it reads the
    /// end of the console.
    pub fn settle(&self) {
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            let mut pollfd = libc::pollfd {
                fd: self.reader,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid entry, and the count says so. The descriptor
            // stays open for the life of the process.
            let waiting = unsafe { libc::poll(&mut pollfd, 1, 0) } > 0;
            if !waiting {
                // Nothing left in the pipe. Give the thread the instant it
                // needs between reading a chunk and taking the lock, then
                // wait for it to finish writing that chunk.
                thread::sleep(Duration::from_millis(2));
                drop(self.writing.lock().unwrap_or_else(|p| p.into_inner()));
                return;
            }
            if Instant::now() >= deadline {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("enclo-console-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_log_never_grows_past_its_limit_and_keeps_the_end() {
        let dir = temp_dir("rotate");
        let path = dir.join("console.log");
        let mut log = Log::new(File::create(&path).unwrap());
        // Far more than the limit, in lines that can be told apart.
        let mut all = Vec::new();
        for i in 0..2000 {
            let line = format!("line {i:05}\n");
            log.append(line.as_bytes(), 100, 400);
            all.extend_from_slice(line.as_bytes());
            let size = std::fs::metadata(&path).unwrap().len();
            assert!(size <= 400, "the file is {size} bytes after line {i}");
        }
        let kept = std::fs::read(&path).unwrap();
        assert!(kept.len() >= 100, "{}", kept.len());
        assert!(
            all.ends_with(&kept),
            "the file is not the end of the console"
        );
        assert!(kept.ends_with(b"line 01999\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_chunk_larger_than_everything_is_cut_to_its_end() {
        let dir = temp_dir("huge");
        let path = dir.join("console.log");
        let mut log = Log::new(File::create(&path).unwrap());
        let mut chunk = vec![b'x'; 10_000];
        chunk.extend_from_slice(b"the end");
        log.append(&chunk, 100, 400);
        let kept = std::fs::read(&path).unwrap();
        assert_eq!(kept.len(), 100);
        assert!(kept.ends_with(b"the end"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn what_is_written_to_the_pipe_reaches_the_log_and_stays_bounded() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let dir = temp_dir("pipe");
        let (pipe, log) = (dir.join("console.pipe"), dir.join("console.log"));
        // Something stale under the pipe's name is replaced.
        std::fs::write(&pipe, b"stale").unwrap();
        let capture = capture(&pipe, &log).unwrap();
        assert!(std::fs::metadata(&pipe).unwrap().file_type().is_fifo());
        assert_eq!(
            std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // What libkrun does: open the path for writing and write to it.
        let mut guest = File::create(&pipe).unwrap();
        guest.write_all(b"booting\n").unwrap();
        capture.settle();
        assert_eq!(std::fs::read(&log).unwrap(), b"booting\n");

        // Eight megabytes, as a guest that floods its console would send.
        let flood = vec![b'z'; 64 * 1024];
        for _ in 0..128 {
            guest.write_all(&flood).unwrap();
        }
        guest.write_all(b"\nlast words\n").unwrap();
        capture.settle();
        let size = std::fs::metadata(&log).unwrap().len();
        assert!(size <= MAX_LOG_BYTES, "the log is {size} bytes");
        assert!(std::fs::read(&log).unwrap().ends_with(b"\nlast words\n"));

        // The writer going away does not end the capture.
        drop(guest);
        let mut again = File::create(&pipe).unwrap();
        again.write_all(b"second boot\n").unwrap();
        capture.settle();
        assert!(std::fs::read(&log).unwrap().ends_with(b"second boot\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_what_is_written_to_the_pipe_reaches_the_log_and_stays_bounded() {
        let dir = temp_dir("in-vm");
        let log = dir.join("console.log");
        let mut writer = File::from(capture_in_vm(&log).unwrap());
        let mut all = Vec::new();
        for i in 0..40_000 {
            let line = format!("console line {i:06}\n");
            writer.write_all(line.as_bytes()).unwrap();
            all.extend_from_slice(line.as_bytes());
        }
        drop(writer);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let kept = std::fs::read(&log).unwrap();
            if kept.ends_with(b"console line 039999\n") {
                assert!(kept.len() as u64 <= MAX_LOG_BYTES);
                assert!(all.ends_with(&kept));
                break;
            }
            assert!(Instant::now() < deadline, "the log never caught up");
            thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
