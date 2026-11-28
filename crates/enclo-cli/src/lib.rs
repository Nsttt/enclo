//! `enclo`: the command a person or an agent harness uses to work with
//! sandboxes.
//!
//! A sandbox here is a private writable disk and, while it is up, a microVM
//! on it. The first command boots the VM, with `enclo-shim serve` as its
//! supervisor, and the VM stays up: later commands start at once and run
//! side by side, files, packages and background processes persist, and the
//! VM powers off when it is stopped or has had nothing to do for its idle
//! timeout. There is no daemon: everything a sandbox is lives in one
//! directory under `ENCLO_HOME`, its supervisor listens only on a socket in
//! that directory, and a file lock keeps two VMs off the same disk.
//!
//! The crate is a library with a thin binary on top, so the command line and
//! the MCP server call the same plain functions:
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
//! - [`error`] attaches codes to errors, [`units`] reads durations, and
//!   [`files`] and [`clock`] are small helpers.
//! - [`doctor`] checks that this machine can run a sandbox.
//! - [`cli`] parses arguments and implements the subcommands.
//! - [`mcp`] is the MCP server a harness talks to, [`tools`] are the tools
//!   it offers, and [`transfer`] and [`base64`] move files in and out of a
//!   sandbox for them.
//! - [`setup`] registers that server with Claude Code and Codex.
//!
//! What it leaves out: confinement of the shim, and any API over a network.

pub mod base64;
pub mod cli;
pub mod clock;
pub mod config;
pub mod ctl;
pub mod doctor;
pub mod error;
pub mod exec;
pub mod files;
pub mod guide;
pub mod home;
pub mod id;
pub mod ignore;
pub mod lock;
pub mod mcp;
pub mod output;
pub mod pull;
pub mod push;
pub mod setup;
pub mod store;
pub mod tools;
pub mod transfer;
pub mod units;
pub mod vm;

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
pub(crate) mod testing;
