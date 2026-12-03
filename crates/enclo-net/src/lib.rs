//! The userspace network stack inside the shim.
//!
//! The guest's virtio-net device is one end of a Unix socket pair. This crate
//! owns the other end and is the guest's gateway, resolver, and only
//! neighbor. Guest TCP connections end here, and the shim opens real sockets
//! on the guest's behalf.
//!
//! Milestone 1 scope: IPv4 only. TCP is relayed. DNS over UDP to the gateway
//! is forwarded to fixed resolvers, with the system's as the fallback, and
//! answers that point into a refused range become `NXDOMAIN`. No other UDP is
//! relayed, and ICMP echo is not answered. The policies are the three
//! built-in ones, [`Policy`], under a [`Floor`]. There are no rule lists, no
//! pin table, no TLS inspection, and no limits yet. The loop is a plain
//! thread around `poll(2)`, `WSAPoll` on Windows, not tokio.

pub mod dns;
mod egress;
mod host;
mod link;
mod stack;
#[cfg(test)]
mod tests;

pub use egress::{
    Egress, Floor, METADATA_RANGE, Policy, Refusal, Requester, UnknownPolicy, is_public,
};
pub use host::networks as host_networks;
pub use stack::{Handle, StackConfig, StatsSnapshot, spawn, spawn_listening, vm_socket_pair};
