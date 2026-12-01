//! The MCP server of `enclo`, as a library: [`mcp`] is the JSON-RPC on
//! stdio that a harness talks to, and [`tools`] are the tools it offers.
//!
//! The `enclo` binary runs it as `enclo mcp`. What it leaves out is
//! everything about a sandbox itself, which is `enclo_daemon`'s.

pub mod mcp;
pub mod tools;

#[cfg(test)]
pub(crate) mod fake;

// The paths the server's files were written against, from when they were
// one crate with the rest.
#[cfg(test)]
pub(crate) use enclo_daemon::ignore;
pub(crate) use enclo_daemon::{
    base64, config, error, exec, home, id, output, push, store, transfer, units, vm,
};
