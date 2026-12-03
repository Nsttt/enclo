//! The `/v1` API of the enclo daemon, as the clients and the daemon share
//! it.
//!
//! - [`types`] and [`query`] are the bodies and query strings, and
//!   [`openapi`] the document generated from them, checked in as
//!   `openapi.json`.
//! - [`client`] is a blocking client of the API on a Unix socket, over the
//!   bit of HTTP/1.1 in [`http`], and [`connect`] finds the local daemon
//!   and starts it when nothing answers.
//! - [`error`] attaches a code to an error, and [`unix`] reaches a socket
//!   at a path of any length.
//!
//! What it leaves out: the routes' implementation, which is
//! `enclo_daemon::server`, and every transport but the local socket.

pub mod client;
pub mod connect;
pub mod context;
pub mod error;
pub mod http;
pub mod openapi;
pub mod query;
pub mod transport;
pub mod types;
#[cfg(unix)]
pub mod unix;
/// The same functions on Windows, by the full path. See that file.
#[cfg(windows)]
#[path = "unix_windows.rs"]
pub mod unix;

/// The version of the API's paths.
pub const API: &str = "v1";
