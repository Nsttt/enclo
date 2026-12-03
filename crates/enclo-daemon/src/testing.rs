//! Helpers for the unit tests: a temporary directory that removes itself,
//! and a stand-in for a sandbox's supervisor.
//!
//! Every test that touches the disk works inside one of these and builds its
//! `Home` with `Home::at`, so no test reads `ENCLO_HOME` or goes near the
//! real `~/.enclo`.

use std::fs;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use enclo_ctl::{Frame, files, read_frame, write_json};
use enclo_sys::{UnixListener, UnixStream};
use serde_json::Value;

use crate::lock::Lock;

static NEXT: AtomicU32 = AtomicU32::new(0);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        // Short on Windows, where a socket path in it must fit in 108
        // bytes and nothing binds one from inside its directory.
        let stem = if cfg!(windows) {
            format!("e{}", std::process::id())
        } else {
            format!("enclo-cli-test-{name}-{}", std::process::id())
        };
        TempDir::under(&std::env::temp_dir(), &stem)
    }

    /// One with a short path, under `/tmp`, for a socket whose path has to
    /// fit in `sockaddr_un` without the fork that a long one needs.
    pub fn short(name: &str) -> TempDir {
        // Windows has no /tmp, and its temporary directory is short enough.
        let parent = if cfg!(unix) {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        TempDir::under(&parent, &format!("ecl-{name}-{}", std::process::id()))
    }

    fn under(parent: &Path, stem: &str) -> TempDir {
        let path = parent.join(format!("{stem}-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        // Whatever the umask of whoever runs the tests: a home that others
        // can write to is refused, and many tests make this their home.
        enclo_sys::fs::set_mode(&path, 0o700).unwrap();
        // The macOS temporary directory is reached through a symlink. Tests
        // compare paths, so use the real one.
        let path = path.canonicalize().unwrap();
        // Windows writes a canonical path with `\\?\`, which a socket
        // path cannot have.
        #[cfg(windows)]
        let path = path
            .to_str()
            .and_then(|text| text.strip_prefix(r"\\?\"))
            .map_or_else(|| path.clone(), PathBuf::from);
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// A listener bound at `path`, however long the path is. A long one is
/// bound by a child that changes into its directory, as `ctl::connect`
/// connects to one.
pub fn bind_anywhere(path: &Path) -> UnixListener {
    if let Ok(listener) = UnixListener::bind(path) {
        return listener;
    }
    bind_from_inside(path)
}

/// Windows has no fork, and no path too long a test makes.
#[cfg(windows)]
fn bind_from_inside(path: &Path) -> UnixListener {
    panic!("{} is too long for a socket", path.display())
}

#[cfg(unix)]
fn bind_from_inside(path: &Path) -> UnixListener {
    let dir = fs::File::open(path.parent().unwrap()).unwrap();
    let name = path.file_name().unwrap().as_bytes();
    // SAFETY: socket takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    // SAFETY: a descriptor just made.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: all-zero bytes are a valid sockaddr_un.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(name) {
        *slot = *byte as libc::c_char;
    }
    let length = (std::mem::size_of::<libc::sa_family_t>() + name.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    let dir_fd = dir.as_raw_fd();
    // SAFETY: the child calls fchdir, bind and _exit only.
    unsafe {
        let pid = libc::fork();
        assert!(pid >= 0);
        if pid == 0 {
            if libc::fchdir(dir_fd) != 0 {
                libc::_exit(1);
            }
            let done = libc::bind(fd, (&address as *const libc::sockaddr_un).cast(), length);
            libc::_exit(if done == 0 { 0 } else { 2 });
        }
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        assert_eq!(libc::listen(fd, 128), 0);
    }
    UnixListener::from(socket)
}

/// What a stand-in supervisor answers to one request: the frames to send,
/// a reply and any events, and whether to go away afterwards as a real one
/// does after a shutdown, letting go of the lock and the socket.
pub struct Answer {
    pub frames: Vec<Value>,
    pub exit: bool,
}

impl Answer {
    pub fn reply(frame: Value) -> Answer {
        Answer {
            frames: vec![frame],
            exit: false,
        }
    }

    pub fn then_exit(mut self) -> Answer {
        self.exit = true;
        self
    }
}

pub type Script = Arc<dyn Fn(&Value) -> Answer + Send + Sync>;

/// A stand-in for `enclo-shim serve`: a thread that holds the sandbox's
/// lock, listens on `ctl.sock` in a run directory, and answers each request
/// as its script says. Every request it got is kept in `seen`.
pub struct StandIn {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub seen: Arc<Mutex<Vec<Value>>>,
}

impl StandIn {
    pub fn start(run_dir: &Path, lock: Option<Lock>, script: Script) -> StandIn {
        fs::create_dir_all(run_dir).unwrap();
        let socket = run_dir.join(files::CTL_SOCKET);
        let _ = fs::remove_file(&socket);
        let listener = bind_anywhere(&socket);
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stopping, record) = (Arc::clone(&stop), Arc::clone(&seen));
        let thread = thread::spawn(move || {
            let held = lock;
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let (script, record, stopping) = (
                            Arc::clone(&script),
                            Arc::clone(&record),
                            Arc::clone(&stopping),
                        );
                        thread::spawn(move || answer(conn, &script, &record, &stopping));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(e) => panic!("the stand-in's accept failed: {e}"),
                }
            }
            // The order a real supervisor ends in: the socket goes, then
            // the process, and the lock with it.
            let _ = fs::remove_file(&socket);
            drop(listener);
            drop(held);
        });
        StandIn {
            stop,
            thread: Some(thread),
            seen,
        }
    }

    /// The requests it got, by their `op`.
    pub fn ops(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|request| request["op"].as_str().unwrap_or("?").to_owned())
            .collect()
    }

    /// Waits for it to have gone away by itself, after an answer that said
    /// so.
    pub fn wait_gone(&mut self) {
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wait_gone();
    }
}

fn answer(mut conn: UnixStream, script: &Script, seen: &Mutex<Vec<Value>>, stop: &AtomicBool) {
    conn.set_nonblocking(false).unwrap();
    let Ok(Frame::Json(request)) = read_frame(&mut conn) else {
        return;
    };
    seen.lock().unwrap().push(request.clone());
    let answer = script(&request);
    for frame in &answer.frames {
        if write_json(&mut conn, frame).is_err() {
            return;
        }
    }
    if answer.exit {
        stop.store(true, Ordering::SeqCst);
        return;
    }
    // Held open until the client is done, as a real supervisor holds a
    // connection that waits for an event. A request sent on it, as a thaw
    // is sent on its freeze's connection, is answered by the script too.
    let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
    while let Ok(frame) = read_frame(&mut conn) {
        match frame {
            Frame::Eof => break,
            Frame::Json(request) => {
                seen.lock().unwrap().push(request.clone());
                for frame in &script(&request).frames {
                    if write_json(&mut conn, frame).is_err() {
                        return;
                    }
                }
            }
            Frame::Data { .. } => {}
        }
    }
}
