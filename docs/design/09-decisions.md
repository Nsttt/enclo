# Decision log

Each entry records one choice, what we weighed, and what would make us change
our minds. Entries are numbered and never deleted. A reversed decision gets a
new entry that points back.

## D1. Build on libkrun

**Decision.** Use libkrun as the VMM, pinned to a release, behind our own
trait.

**Considered.** Firecracker has the best security record and a snapshot API.
It needs a tap device per VM, has no macOS support, and no virtio-fs. Cloud
Hypervisor is similar. QEMU does everything and has the largest attack surface
and slowest boot. Writing a VMM on rust-vmm crates is a project of its own.

**Why.** libkrun is a library, boots fast, runs on Linux and Apple Silicon,
takes a socket for networking so no root is needed, and is already the base of
Podman's and Microsandbox's microVMs.

**Cost.** Less audit history than Firecracker. A C API that is changing. No
snapshots in the 1.19 release.

**Revisit if.** Milestone 0 fails, or live snapshots become a hard requirement
before upstream has them.

## D2. One shim process per sandbox

**Decision.** Each sandbox is its own host process that links libkrun.

**Considered.** Running every VM as a thread in the daemon. It is simpler and
uses less memory per sandbox.

**Why.** libkrun says the VMM and guest share a security context, so the VMM
must be confined per sandbox, and the kernel confines processes. A crash stays
local. The daemon can restart and upgrade under running sandboxes.

**Cost.** About 30 MiB of overhead per sandbox, to be measured, and a private
protocol between daemon and shim.

## D3. Userspace networking in the shim

**Decision.** Terminate all guest traffic in a smoltcp stack inside the shim
and dial out with ordinary sockets.

**Considered.** A tap device per VM with nftables rules. It is faster and gives
the guest a real network. It needs root or a privileged helper, and policy
would be split between nftables and a proxy. libkrun's TSI mode needs nothing
at all, and proxies guest sockets from inside the VMM with no place for policy.
passt and gvproxy are existing userspace stacks that run as separate processes
and have no hooks for domain rules or secret substitution.

**Why.** The daemon stays unprivileged. One component sees every connection,
can read the server name, and can substitute secrets. Policy survives a daemon
restart because it lives with the VM.

**Cost.** Lower throughput than a tap device. We own a network stack
integration. UDP and ICMP need explicit handling.

**Revisit if.** Measured throughput blocks real workloads. The fallback is a
tap device plus the same proxy for TCP.

## D4. EROFS base image with a guest overlay

**Decision.** Flatten each OCI image into one read-only EROFS file. Give each
sandbox a small writable ext4 disk. Stack them with overlayfs in the guest.

**Considered.** virtio-fs over unpacked layers, and a full disk copy per
sandbox. The [storage document](03-storage.md#why-a-flat-erofs-image) has the
table.

**Why.** Create time does not depend on image size. Base images are shared on
disk and in the page cache. No host filesystem feature is required.

**Cost.** A build step on first pull. A dependency on guest kernel features and
on `erofs-utils`.

## D5. HTTP and JSON for the public API

**Decision.** REST-style HTTP with JSON, described by OpenAPI, with WebSocket
for streams.

**Considered.** gRPC end to end. It has better streaming and generated clients
in every language.

**Why.** Operators debug with `curl`. Browsers and reverse proxies handle it
without extra pieces. OpenAPI generators are good enough for SDKs. The private
links, where streaming efficiency matters more, use protobuf.

**Revisit if.** SDK authors keep fighting the WebSocket streams.

## D6. SQLite, single host first

**Decision.** State lives in one SQLite file on the host. No clustering before
1.0.

**Considered.** Postgres from the start, or an embedded Raft store, to make
multi-host easy later.

**Why.** The project's reason to exist is that it is easy to run. A second
service to install defeats that. The write rate is low. Every row carries a
node ID so a controller can be added without rewriting the node.

**Cost.** Multi-host will be new work, not a configuration change.

## D7. A daemon with a remote API

**Decision.** Enclo is a long-running service with authentication, not a
library that boots VMs from the caller's process.

**Considered.** The embeddable model Microsandbox uses, which needs no setup
and no daemon.

**Why.** The gap we are filling is remote access with tenancy and policy. A
library cannot hold quotas across callers, survive the caller's exit, or serve
a harness on another machine.

**Cost.** Something to install and keep running. For single-machine use the
embeddable model is better, and the overview says so.

## D8. The guest is untrusted, including our agent

**Decision.** No security property depends on code in the guest.

**Why.** The workload runs as root next to the agent and can replace it. Policy
enforcement, secret handling, and accounting all happen in the shim or the
daemon.

**Consequence.** Features that would be easy in the guest, such as an in-guest
firewall, are done on the host or not at all.

## D9. Domain rules state their limits

**Decision.** Ship three levels of domain enforcement, and document that only
TLS inspection stops domain fronting on shared edges.

**Considered.** Shipping only DNS and SNI checks and calling it an allow-list,
as several products do. Or inspecting everything by default.

**Why.** An allow-list that can be bypassed with one extra header is a false
promise. Inspecting everything breaks certificate pinning and non-HTTP
protocols. Per-rule inspection lets the operator pay the cost where the risk
is.

## D10. Secrets are brokered, not injected

**Decision.** Secret values stay on the host. The guest holds placeholders, and
the shim substitutes them in request headers for bound hosts.

**Considered.** Plain environment variables, which is what most sandboxes do.

**Why.** Agents leak environment variables. A placeholder that only works
through the proxy, to one host, removes the value of stealing it.

**Cost.** Requires inspection on those hosts. Does not cover secrets in bodies
or query strings in version one.

## D11. No request queue in version one

**Decision.** When the host is full, create fails fast with a retry hint.

**Considered.** Queueing requests until capacity frees up.

**Why.** A queue hides overload and turns it into timeouts. The harness can
decide better than we can whether to wait, shed work, or use another host.

**Revisit if.** Multi-host scheduling arrives, where a short queue smooths
placement.

## D12. Rust

**Decision.** Rust for every component.

**Why.** libkrun, smoltcp, rustls, and the OCI client crates are Rust. The
agent must be small and static. The shim parses hostile input from the guest
and from the network, and memory safety there is worth a great deal.

**Cost.** Slower to prototype than Go. A smaller pool of contributors.

## D13. libkrun's init starts ours

**Decision.** Keep libkrun's built-in init as the first process in the guest.
It mounts the system image and execs `enclo-agent` in place, with
`KRUN_INIT_PID1=1`, so the agent ends up as PID 1.

**Considered.** `krun_disable_implicit_init`, with our own entry point served
from the virtual root. That removes a step and the environment variables it
leaves behind, and it means writing the mount-and-switch logic ourselves.

**Why.** Milestone 0 showed the built-in path works with a block device root
and a read-only EROFS image, and reaches the agent's hello in 91 ms. The
assumption in the first draft of these documents, that the kernel would run
the agent directly, was wrong, but nothing depended on it.

**Cost.** The system image must contain `/dev`, `/proc`, `/sys` and `/run`.
The agent starts with mounts and an environment it did not choose. Init
arguments travel on the kernel command line, so they cannot hold spaces or
quotes.

**Revisit if.** Boot time becomes the thing to cut, or a libkrun release
changes what its init does on the way.

## D14. A shim's exit status means nothing

**Decision.** Nothing reads meaning into the exit status of `enclo-shim`. The
daemon learns how a sandbox ended from what the shim said over the control
socket before it exited.

**Why.** libkrun ends the process with `_exit` and status 0 when the guest
stops, for any reason. Milestone 0 saw this with a guest whose root would not
mount and with one whose init was missing. Both looked like success. The status
is also not ours to trust in principle. The guest decides when the VM stops,
and the guest is the adversary.

**Consequence.** A shim that disappears without having reported `stopping` is
`failed`. Until there is a daemon, `enclo-shim run` supervises a child
`enclo-shim vm` and judges the run by the report the child leaves.

## D15. A clean stop goes through the agent

**Decision.** Stopping a sandbox means asking the agent to power off. If the
agent does not answer within the grace period, the daemon kills the shim.

**Considered.** `krun_get_shutdown_eventfd`, which the first draft of the
runtime document listed.

**Why.** libkrun creates that eventfd only on macOS arm64, and documents it as
part of its EFI variant. It is not available on Linux, which is the production
target. The agent path is the same code on every platform, and it lets the
agent unmount the writable disk before the guest goes away.

**Cost.** A guest that has killed or replaced the agent cannot be stopped
cleanly. It gets killed, and its disk is left as a crashed machine would leave
it. ext4's journal covers that.

## D16. EROFS images use 4 KiB blocks and LZ4

**Decision.** Every EROFS image is built with a 4096 byte block size and LZ4
or LZ4HC compression, whatever the build host's defaults are.

**Why.** `mkfs.erofs` defaults to the host page size, which is 16 KiB on Apple
Silicon, and the guest kernel cannot mount a block larger than its 4 KiB page.
The stock libkrunfw kernel has no other EROFS decompressor built in.

**Revisit if.** We ship our own kernel for another reason. Zstandard would
then be worth measuring.

## D17. Refuse by address at the SYN

**Decision.** When the destination address alone rules a connection out, the
stack answers the guest's SYN with a reset. The handshake is completed first
only when the policy needs to see bytes, such as the TLS server name.

**Considered.** Completing every handshake before asking for a verdict, as the
networking document first described.

**Why.** A refused connection is what the guest's software expects from a
closed port, and it fails at once with a clear error. A connection that opens
and then resets looks like a flaky server and invites retries. It also costs a
socket and two buffers in the shim for traffic that was never going anywhere.

**Cost.** Two paths to a denial, and the decision log has to make clear which
one a given entry took.

## D18. No VMM trait until there is a second VMM

**Decision.** `enclo-vmm` exposes a configuration struct and one function,
`enter`. The trait in the architecture document waits.

**Why.** With one implementation, and a libkrun release that can neither pause
nor resume, a trait would have one method and one implementer. What the trait
was meant to guarantee already holds. No libkrun type crosses the crate
boundary.

**Revisit if.** We pin a libkrun release with the handle API, or milestone 0
on Linux sends us to the fallback VMM.

## D19. The network stack is a thread around poll(2), for now

**Decision.** The milestone 0 stack runs smoltcp, the relays and the DNS
forwarder on one thread that sleeps in `poll(2)`. It does not use tokio.

**Considered.** tokio from the start, since the architecture names it as the
shim's runtime.

**Why.** smoltcp is synchronous and wants to be polled by whoever owns the
device. One loop that owns everything has no locks and no wake-up to lose, and
it moved 1.4 GB/s in each direction. TLS inspection with rustls will want an
async runtime around it, and that is the point to decide.

**Cost.** Connection count scales with the size of the `poll` set. Fine for
hundreds, not for tens of thousands.

**Revisit if.** Milestone 1 puts the control socket and exec streams on tokio
and two event loops in one process start to get in each other's way.

## D20. Protocol messages are written by hand

**Decision.** The agent protocol is a set of prost structs in `enclo-proto`,
with no `.proto` file and no `protoc` in the build.

**Why.** Both ends are Rust and build from the same crate. The wire format is
ordinary protobuf, so a `.proto` file can be written from the structs when it
is needed.

**Revisit if.** Anything not built from this workspace has to speak the
protocol.
