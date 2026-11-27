//! `enclo`: the command a person or an agent harness uses to work with
//! sandboxes.
//!
//! A sandbox here is a private writable disk. Each command boots a microVM on
//! that disk with `enclo-shim run`, runs, and shuts the VM down. Files and
//! installed packages persist between commands because the disk does. Running
//! processes do not. There is no daemon: everything a sandbox is lives in one
//! directory under `ENCLO_HOME`, and a file lock keeps two commands off the
//! same disk.
//!
//! The crate is a library with a thin binary on top, so the command line and
//! the MCP server call the same plain functions:
//!
//! - [`home`] finds `ENCLO_HOME` and the installed shim and guest images.
//! - [`id`] makes and checks sandbox ids.
//! - [`store`] creates, lists and removes sandboxes.
//! - [`lock`] is the one-command-at-a-time lock.
//! - [`exec`] starts a command, waits for it, reads its output and result.
//! - [`output`] reads output files in bounded pieces.
//! - [`files`] and [`clock`] are small helpers.
//! - [`doctor`] checks that this machine can run a sandbox.
//! - [`cli`] parses arguments and implements the subcommands.
//! - [`mcp`] is the MCP server a harness talks to, [`tools`] are the tools
//!   it offers, and [`transfer`] and [`base64`] move files in and out of a
//!   sandbox for them.
//! - [`setup`] registers that server with Claude Code and Codex.
//!
//! What it leaves out: confinement of the shim, any API over a socket, and
//! keeping a VM alive between commands. Those belong to the daemon in the
//! design, which is not built.

pub mod base64;
pub mod cli;
pub mod clock;
pub mod doctor;
pub mod exec;
pub mod files;
pub mod home;
pub mod id;
pub mod lock;
pub mod mcp;
pub mod output;
pub mod setup;
pub mod store;
pub mod tools;
pub mod transfer;

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
pub(crate) mod testing;
