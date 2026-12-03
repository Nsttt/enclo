//! AF_UNIX sockets on Windows, by their full path.

use std::io;
use std::path::Path;
use std::time::Duration;

use enclo_sys::{UnixListener, UnixStream};

/// The longest path `sockaddr_un` takes, without its terminating NUL.
pub const MAX_SOCKET_PATH: usize = 107;

/// Connects to the socket `name` in `dir`. `Ok(None)` means nothing
/// listens there: the socket is missing, or its server is gone and the
/// file was left. `timeout` bounds every later write.
pub fn connect(dir: &Path, name: &str, timeout: Duration) -> io::Result<Option<UnixStream>> {
    let path = dir.join(name);
    fits(&path)?;
    match UnixStream::connect(&path) {
        Ok(stream) => {
            stream.set_write_timeout(Some(timeout.max(Duration::from_millis(1))))?;
            Ok(Some(stream))
        }
        Err(e) if is_absent(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Binds a listening socket `name` in `dir`, which must not exist. The
/// directory's ACL, which the socket inherits, keeps other users out.
pub fn bind(dir: &Path, name: &str) -> io::Result<UnixListener> {
    let path = dir.join(name);
    fits(&path)?;
    UnixListener::bind(&path)
}

fn fits(path: &Path) -> io::Result<()> {
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is longer than the {MAX_SOCKET_PATH} characters a socket path may have. \
                 Set ENCLO_HOME to a shorter directory",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Whether a failed connect means that nothing listens: a file no server
/// has open, which Windows refuses, or no file at all, which it reports,
/// oddly, as a network that is down.
fn is_absent(e: &io::Error) -> bool {
    /// WSAENETDOWN, what a connect to a path with no socket file gives.
    const NO_SOCKET: i32 = 10050;
    /// WSAECONNREFUSED.
    const REFUSED: i32 = 10061;
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) || matches!(
        e.raw_os_error(),
        Some(2) | Some(3) | Some(NO_SOCKET) | Some(REFUSED)
    )
}
