//! The userspace network stack inside the shim.
//!
//! The guest's virtio-net device is one end of a Unix socket pair. This crate
//! owns the other end and is the guest's gateway, resolver, and only
//! neighbor. Guest TCP connections end here, and the shim opens real sockets
//! on the guest's behalf.
//!
//! Milestone 0 scope: IPv4 only. TCP is relayed. DNS over UDP to the gateway
//! is forwarded to fixed resolvers. No other UDP is relayed, and ICMP echo is
//! not answered. The only policy is the choice between [`Egress::Public`] and
//! [`Egress::Open`]. There are no rules, no pin table, no TLS inspection, and
//! no limits yet. The loop is a plain thread around `poll(2)`, not tokio.

mod egress;
mod link;
mod stack;
#[cfg(test)]
mod tests;

pub use egress::{Egress, is_public};
pub use stack::{Handle, StackConfig, StatsSnapshot, spawn, vm_socket_pair};
