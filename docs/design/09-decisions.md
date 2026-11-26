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
