//! `enclo`: the command a person or an agent harness uses to work with
//! sandboxes.
//!
//! The crate is a library with a thin binary on top, so the subcommands can
//! be tested without starting a process:
//!
//! - [`cli`] parses arguments and implements the subcommands.
//! - [`doctor`] checks that this machine can run a sandbox.
//! - [`setup`] registers the MCP server with Claude Code and Codex, and
//!   [`guide`] is what it tells an agent outside that server.
//!
//! The sandboxes themselves are `enclo_daemon`'s, and the MCP server is
//! `enclo_mcp`'s. Their modules are re-exported here under the names this
//! crate's files use.
//!
//! What it leaves out: confinement of the shim, and any API over a network.

pub mod cli;
pub mod doctor;
pub mod guide;
pub mod setup;

pub use enclo_daemon::{
    base64, clock, config, ctl, error, exec, files, home, id, ignore, lock, output, pull, push,
    store, transfer, units, vm,
};
pub use enclo_mcp::{mcp, tools};

#[cfg(test)]
pub(crate) use enclo_daemon::testing;
