//! Unix sockets at a path of any length.
//!
//! A Unix socket is reached by a path that must fit in `sockaddr_un`, 104
//! bytes on macOS and 108 on Linux with the terminating NUL, and a home deep
//! in the file system makes the path to a socket in it longer than that. A
//! process could change into the socket's directory and use the name alone,
//! but the working directory belongs to every thread of the process, and
//! the MCP server and the daemon have many. So for a long path the socket
//! is made here, and a forked child changes into the directory and connects
//! or binds it. The child shares the socket with the parent, so the parent
//! holds the result once the child exits. The child does nothing but those
//! two calls and `_exit`, which is all a child of a threaded process may do.
//!
//! The daemon's API socket and every sandbox's control socket go through
//! here.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

/// The longest path `sockaddr_un` takes, without its terminating NUL.
#[cfg(target_os = "macos")]
pub const MAX_SOCKET_PATH: usize = 103;
#[cfg(not(target_os = "macos"))]
pub const MAX_SOCKET_PATH: usize = 107;

/// Connects to the socket `name` in `dir`. `Ok(None)` means nothing
/// listens there: the socket is missing, or its server is gone and the
/// file was left. `timeout` bounds the connect and every later write.
pub fn connect(dir: &Path, name: &str, timeout: Duration) -> io::Result<Option<UnixStream>> {
    // Not connected yet. A stream is what std can set a timeout on.
    let socket = UnixStream::from(new_socket()?);
    // A send timeout also bounds a connect to a listener whose queue is
    // full. Set before the connect: macOS refuses it on a socket whose
    // peer has hung up.
    let _ = socket.set_write_timeout(Some(timeout.max(Duration::from_millis(1))));
    let path = dir.join(name);
    let outcome = if path.as_os_str().len() <= MAX_SOCKET_PATH {
        connect_at(socket.as_raw_fd(), path.as_os_str().as_bytes())
    } else {
        from_inside(socket.as_raw_fd(), dir, name, Call::Connect)
    };
    match outcome {
        Ok(()) => Ok(Some(socket)),
        Err(e) if is_absent(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Binds a listening socket `name` in `dir`, which must not exist, with
/// mode 0600. A path too long to name is bound from inside `dir`, the way
/// [`connect`] connects one.
pub fn bind(dir: &Path, name: &str) -> io::Result<UnixListener> {
    let fd = new_socket()?;
    let path = dir.join(name);
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        let (address, length) = address(path.as_os_str().as_bytes())?;
        // SAFETY: the pointer and the length describe `address`.
        if unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&address as *const libc::sockaddr_un).cast(),
                length,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    } else {
        from_inside(fd.as_raw_fd(), dir, name, Call::Bind)?;
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    // SAFETY: listen on a descriptor this function owns.
    if unsafe { libc::listen(fd.as_raw_fd(), 128) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixListener::from(fd))
}

/// Whether a failed connect means that nothing listens.
fn is_absent(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOENT) | Some(libc::ECONNREFUSED) | Some(libc::ENOTDIR)
    ) || e.kind() == io::ErrorKind::NotFound
}

fn new_socket() -> io::Result<OwnedFd> {
    // SAFETY: socket takes no pointers. The result is checked before it is
    // owned.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor this call just made and nobody else has.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // Close-on-exec, like every descriptor Rust opens: a supervisor started
    // by this process must not keep a client connection open.
    // SAFETY: fcntl on a descriptor this function owns.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

/// The address of a socket at `path`, which must fit.
fn address(path: &[u8]) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: all-zero bytes are a valid sockaddr_un.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.len() > MAX_SOCKET_PATH || path.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a socket path that does not fit",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(path) {
        *slot = *byte as libc::c_char;
    }
    let length = std::mem::size_of::<libc::sa_family_t>() + path.len() + 1;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    Ok((address, length as libc::socklen_t))
}

fn connect_at(fd: RawFd, path: &[u8]) -> io::Result<()> {
    let (address, length) = address(path)?;
    loop {
        // SAFETY: the pointer and the length describe `address`.
        let done =
            unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
        if done == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// What [`from_inside`] does with the socket.
#[derive(Clone, Copy)]
enum Call {
    Connect,
    Bind,
}

/// Connects or binds `fd` as `name` in `dir` from a child that changes into
/// that directory, for a path too long to name.
fn from_inside(fd: RawFd, dir: &Path, name: &str, call: Call) -> io::Result<()> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)?;
    // Everything the child uses is made before the fork.
    let (address, length) = address(name.as_bytes())?;
    let dir_fd = dir.as_raw_fd();
    // SAFETY: the child calls only fchdir, connect or bind, and _exit, which are
    // async-signal-safe, and touches no memory it did not inherit ready.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: as above. errno is read through the function std uses,
        // which allocates nothing for an error number.
        unsafe {
            if libc::fchdir(dir_fd) != 0 {
                libc::_exit(errno_or(libc::EIO));
            }
            loop {
                let target = (&address as *const libc::sockaddr_un).cast();
                let done = match call {
                    Call::Connect => libc::connect(fd, target, length),
                    Call::Bind => libc::bind(fd, target, length),
                };
                if done == 0 {
                    libc::_exit(0);
                }
                let errno = errno_or(libc::EIO);
                if errno != libc::EINTR {
                    libc::_exit(errno);
                }
            }
        }
    }
    drop(dir);
    let mut status = 0;
    loop {
        // SAFETY: waits for the child this function made, and writes only
        // `status`.
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        if waited == pid {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    if !libc::WIFEXITED(status) {
        return Err(io::Error::other(
            "the process that connects or binds the socket did not finish",
        ));
    }
    match libc::WEXITSTATUS(status) {
        0 => Ok(()),
        errno => Err(io::Error::from_raw_os_error(errno)),
    }
}

/// The current errno, or `fallback` when there is none worth a status.
fn errno_or(fallback: i32) -> i32 {
    match io::Error::last_os_error().raw_os_error() {
        Some(errno) if (1..=255).contains(&errno) => errno,
        _ => fallback,
    }
}
