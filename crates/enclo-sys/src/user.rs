//! Who is at the other end of an AF_UNIX socket.
//!
//! A [`User`] is a uid on Unix and a SID on Windows, compared by value. The
//! peer's comes from `getpeereid` on macOS, `SO_PEERCRED` on Linux, and on
//! Windows from the token of the process `SIO_AF_UNIX_GETPEERPID` names.

use std::io;

use crate::poll::AsRawSock;

/// A user account: its uid on Unix, its SID on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User(#[cfg(unix)] pub u32, #[cfg(windows)] pub Vec<u8>);

/// The user this process runs as.
#[cfg(unix)]
pub fn current() -> io::Result<User> {
    // SAFETY: geteuid takes nothing and cannot fail.
    Ok(User(unsafe { libc::geteuid() }))
}

/// The user at the other end of a Unix socket.
#[cfg(target_os = "macos")]
pub fn peer(sock: &impl AsRawSock) -> io::Result<User> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid writes the two ids and keeps no pointer.
    if unsafe { libc::getpeereid(sock.as_raw_sock(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(User(uid))
}

/// The user at the other end of a Unix socket.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn peer(sock: &impl AsRawSock) -> io::Result<User> {
    // SAFETY: `ucred` is a plain C struct, and all-zero bytes are a valid
    // value of it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes to `cred` and keeps no
    // pointer.
    let rc = unsafe {
        libc::getsockopt(
            sock.as_raw_sock(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(User(cred.uid))
}

/// The user this process runs as.
#[cfg(windows)]
pub fn current() -> io::Result<User> {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the pseudo-handle of this process, which needs no closing.
    windows::user_of(unsafe { GetCurrentProcess() })
}

/// The user at the other end of an AF_UNIX socket: the user of the process
/// that connected it, as its token says.
#[cfg(windows)]
pub fn peer(sock: &impl AsRawSock) -> io::Result<User> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Networking::WinSock::{SOCKET_ERROR, WSAGetLastError, WSAIoctl};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    /// `_WSAIOR(IOC_VENDOR, 256)`, from afunix.h.
    const SIO_AF_UNIX_GETPEERPID: u32 = 0x5800_0100;
    let mut pid = 0u32;
    let mut returned = 0u32;
    // SAFETY: an output buffer of the size given, and no overlapped I/O.
    let rc = unsafe {
        WSAIoctl(
            sock.as_raw_sock() as usize,
            SIO_AF_UNIX_GETPEERPID,
            std::ptr::null(),
            0,
            (&mut pid as *mut u32).cast(),
            size_of::<u32>() as u32,
            &mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if rc == SOCKET_ERROR {
        // SAFETY: no arguments.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    // SAFETY: no pointers.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let user = windows::user_of(process);
    // SAFETY: a handle this function opened.
    unsafe { CloseHandle(process) };
    user
}

#[cfg(windows)]
mod windows {
    use std::io;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::OpenProcessToken;

    use super::User;

    /// The SID of the user a process runs as.
    pub(super) fn user_of(process: HANDLE) -> io::Result<User> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: a valid process handle and a place for the token's.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let sid = token_user(token);
        // SAFETY: a handle this function opened.
        unsafe { CloseHandle(token) };
        sid
    }

    fn token_user(token: HANDLE) -> io::Result<User> {
        let mut size = 0u32;
        // SAFETY: asks only for the size, into `size`.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size) };
        // u64 words keep the buffer aligned for TOKEN_USER.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
        // SAFETY: a buffer of at least `size` bytes.
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start of
        // the buffer, whose SID points into the same buffer.
        unsafe {
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let sid = user.User.Sid;
            let len = GetLengthSid(sid) as usize;
            Ok(User(
                std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UnixListener, UnixStream};

    #[test]
    fn the_peer_of_a_connection_is_this_user() {
        let dir = std::env::temp_dir().join(format!("enclo-sys-user-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let client = UnixStream::connect(&path).unwrap();
        let (server, _) = listener.accept().unwrap();
        let ours = current().unwrap();
        assert_eq!(peer(&server).unwrap(), ours);
        assert_eq!(peer(&client).unwrap(), ours);
        drop((client, server, listener));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
