//! The daemon role of `enclo`, and the sandboxes of one machine that it
//! runs.
//!
//! A sandbox here is a private writable disk and, while it is up, a microVM
//! on it. The first command boots the VM, with `enclo-shim serve` as its
//! supervisor, and the VM stays up: later commands start at once and run
//! side by side, files, packages and background processes persist, and the
//! VM powers off when it is stopped or has had nothing to do for its idle
//! timeout. Everything a sandbox is lives in one directory under
//! `ENCLO_HOME`, its supervisor listens only on a socket in that directory,
//! and a file lock keeps two VMs off the same disk.
//!
//! The modules below are plain functions over those directories:
//!
//! - [`home`] finds `ENCLO_HOME` and the installed shim and guest images.
//! - [`id`] makes and checks sandbox ids.
//! - [`store`] creates, lists and removes sandboxes.
//! - [`lock`] is the lock that says a VM is up.
//! - [`vm`] reaches a sandbox's supervisor, boots one, and stops it, and
//!   [`ctl`] is the connection to its control socket.
//! - [`exec`] starts a command, waits for it, reads its output and result,
//!   and ends it.
//! - [`output`] reads output files in bounded pieces.
//! - [`push`] and [`pull`] move a tree in and out as tar, and [`transfer`]
//!   and [`base64`] move one file with commands alone.
//! - [`config`] is the file of defaults a person sets with `enclo config`.
//! - [`error`] attaches codes to errors, [`units`] reads durations, and
//!   [`files`], [`ignore`] and [`clock`] are small helpers.
//!
//! The daemon is built on them:
//!
//! - [`daemon`] runs it: the lock, the socket, the peer check, the
//!   reconciler's tick and the idle exit.
//! - [`server`] is `/v1` over HTTP, and [`service`] what each route does,
//!   with `state.db` beside the sandbox directories.
//! - [`capacity`] admits a boot against the host's budgets.
//! - [`images`] and [`policy`] say which root images and network policies
//!   a create may name.
//! - [`views`] turns the API's bodies back into the types above, for the
//!   clients.
//!
//! What it leaves out: confinement of the shim, and every transport but the
//! per-user socket.

pub mod base64;
pub mod capacity;
pub mod clock;
pub mod config;
pub mod ctl;
pub mod daemon;
pub mod exec;
pub mod files;
pub mod home;
pub mod id;
pub mod ignore;
pub mod images;
pub mod lock;
pub mod output;
pub mod policy;
pub mod pull;
pub mod push;
pub mod rootfs;
pub mod server;
pub mod service;
pub mod store;
pub mod transfer;
pub mod units;
pub mod views;
pub mod vm;
pub mod worktree;

pub use enclo_api::error;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
