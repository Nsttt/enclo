//! What enclo needs from the operating system that std leaves out, with one
//! API on Unix and on Windows.
//!
//! - [`UnixStream`] and [`UnixListener`]: std's on Unix, and on Windows
//!   uds_windows's, which have the same methods over the AF_UNIX sockets
//!   Windows has had since Windows 10 1803.
//! - [`poll`]: `poll(2)` on Unix and `WSAPoll` on Windows, over anything
//!   [`AsRawSock`] names. On Windows that is sockets only, AF_UNIX ones
//!   included, and never a pipe or a file.
//! - [`fs`]: file modes, which Windows does without, and what an open file
//!   says of itself: whether it was removed, and which file it is.
//! - [`sock`]: whether a socket's peer has closed or hung up.
//! - [`user`]: who the peer of an AF_UNIX socket is.
//! - [`process`]: whether a process exists, the machine's memory and boot
//!   time, and on Windows the Job objects that stand in for process groups.

pub mod fs;
pub mod poll;
pub mod process;
pub mod sock;
pub mod user;

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
pub use uds_windows::{UnixListener, UnixStream};

pub use poll::{AsRawSock, PollFd, RawSock, poll};
