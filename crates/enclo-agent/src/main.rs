//! `enclo-agent` is PID 1 inside the guest. It mounts the workload root, brings
//! up the network, and runs commands for the shim over one vsock connection.
//!
//! Milestone 0 scope: one connection, one exec at a time, no stdin, no PTY, no
//! file API. Nothing here is a security boundary. The guest is untrusted, and
//! that includes this program.
//!
//! The crate builds on every host so `cargo build` works at the workspace
//! root, but it only does anything as a static Linux binary inside a guest.
//! `guest/build.sh` cross-compiles it for the musl target.

#[cfg(target_os = "linux")]
mod exec;
#[cfg(target_os = "linux")]
mod guest;
#[cfg(target_os = "linux")]
mod sys;

fn main() {
    #[cfg(target_os = "linux")]
    guest::run();

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("enclo-agent runs as init inside a Linux guest. See guest/build.sh.");
        std::process::exit(1);
    }
}
