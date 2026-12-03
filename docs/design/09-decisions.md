# Decision log

Each entry records one choice, what we weighed, and what would make us change
our minds. Entries are numbered and never deleted. A reversed decision gets a
new entry that points back.

## D1. Build on a VMM linked as a library

**Decision.** Use a VMM linked as a library, pinned to a release, behind our
own trait.

**Considered.** Firecracker has the best security record and a snapshot API.
It needs a tap device per VM, has no macOS support, and no virtio-fs. Cloud
Hypervisor is similar. QEMU does everything and has the largest attack surface
and slowest boot. Writing a VMM on rust-vmm crates is a project of its own.

**Why.** The VMM is a library, boots fast, runs on Linux and Apple Silicon,
takes a socket for networking so no root is needed, and is already the base of
Podman's and Microsandbox's microVMs.

**Cost.** Less audit history than Firecracker. A C API that is changing. No
snapshots in the 1.19 release.

**Revisit if.** Milestone 0 fails, or live snapshots become a hard requirement
before upstream has them.

## D2. One shim process per sandbox

**Decision.** Each sandbox is its own host process that links the VMM. D28
makes that two processes from the shim binary, and only one of them runs
the VMM.

**Considered.** Running every VM as a thread in the daemon. It is simpler and
uses less memory per sandbox.

**Why.** The VMM's documentation says the VMM and guest share a security
context, so the VMM must be confined per sandbox, and the kernel confines
processes. A crash stays local. The daemon can restart and upgrade under
running sandboxes.

**Cost.** About 30 MiB of overhead per sandbox, 33 MiB measured on Linux
x86-64 for an idle 1 GiB guest, and a private protocol between daemon and
shim.

## D3. Userspace networking in the shim

**Decision.** Terminate all guest traffic in a smoltcp stack inside the shim
and dial out with ordinary sockets. D28 says which of the shim's two processes
holds the stack: the supervisor, apart from the process that runs the VMM.

**Considered.** A tap device per VM with nftables rules. It is faster and gives
the guest a real network. It needs root or a privileged helper, and policy
would be split between nftables and a proxy. The VMM's TSI mode needs nothing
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

**Cost.** Something to install, and on a deployed host something to keep
running. D24 removes that cost for single-machine use. There the clients
start the daemon and it exits when idle, so nothing is kept running.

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

**Why.** The VMM, smoltcp, rustls, and the OCI client crates are Rust. The
agent must be small and static. The shim parses hostile input from the guest
and from the network, and memory safety there is worth a great deal.

**Cost.** Slower to prototype than Go. A smaller pool of contributors.

## D13. The VMM's init starts ours

**Decision.** Keep the VMM's built-in init as the first process in the guest.
It mounts the system image and execs `enclo-agent` in place, with
`KRUN_INIT_PID1=1`, so the agent ends up as PID 1.

**Considered.** The VMM's option to turn off its built-in init, with our own
entry point served from the virtual root. That removes a step and the
environment variables it leaves behind, and it means writing the
mount-and-switch logic ourselves.

**Why.** Milestone 0 showed the built-in path works with a block device root
and a read-only EROFS image, and reaches the agent's hello in 91 ms. The
assumption in the first draft of these documents, that the kernel would run
the agent directly, was wrong, but nothing depended on it.

**Cost.** The system image must contain `/dev`, `/proc`, `/sys` and `/run`.
The agent starts with mounts and an environment it did not choose. Init
arguments travel on the kernel command line, so they cannot hold spaces or
quotes.

**Revisit if.** Boot time becomes the thing to cut, or a VMM release
changes what its init does on the way.

## D14. A shim's exit status means nothing

**Decision.** Nothing reads meaning into the exit status of `enclo-shim`. The
daemon learns how a sandbox ended from what the shim said over the control
socket before it exited.

**Why.** The VMM ends the process with `_exit` and status 0 when the guest
stops, for any reason. Milestone 0 saw this with a guest whose root would not
mount and with one whose init was missing. Both looked like success. The status
is also not ours to trust in principle. The guest decides when the VM stops,
and the guest is the adversary.

**Consequence.** A shim that disappears without having reported `stopping` is
`failed`. Milestone 0 has no daemon, so `enclo-shim run` supervises a child
`enclo-shim vm` and judges the run by the report the child leaves. D28 keeps
a supervising process for good and gives it the agent link, so it outlives
the VMM's `_exit` and reports how the guest ended.

## D15. A clean stop goes through the agent

**Decision.** Stopping a sandbox means asking the agent to power off. If the
agent does not answer within the grace period, the daemon kills the shim.
With the two processes of D28, what gets killed is the VM process, and the
supervisor makes the same stop itself at the hard time to live.

**Considered.** The VMM's shutdown eventfd, which the first draft of the
runtime document listed.

**Why.** The VMM creates that eventfd only on macOS arm64, and documents it as
part of its EFI variant. It is not available on Linux, and by D27 both
platforms are targets. The agent path is the same code on every platform, and
it lets the agent unmount the writable disk before the guest goes away.

**Cost.** A guest that has killed or replaced the agent cannot be stopped
cleanly. It gets killed, and its disk is left as a crashed machine would leave
it. ext4's journal covers that.

## D16. EROFS images use 4 KiB blocks and LZ4

**Decision.** Every EROFS image is built with a 4096 byte block size and LZ4
or LZ4HC compression, whatever the build host's defaults are.

**Why.** `mkfs.erofs` defaults to the host page size, which is 16 KiB on Apple
Silicon, and the guest kernel cannot mount a block larger than its 4 KiB page.
The stock kernel from the guest kernel library has no other EROFS
decompressor built in.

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

**Why.** With one implementation, and a VMM release that can neither pause
nor resume, a trait would have one method and one implementer. What the trait
was meant to guarantee already holds. No VMM type crosses the crate
boundary.

**Revisit if.** We pin a VMM release with the handle API, or milestone 0
on Linux sends us to the fallback VMM.

## D19. The network stack is a thread around poll(2), for now

**Decision.** The milestone 0 stack runs smoltcp, the relays and the DNS
forwarder on one thread that sleeps in `poll(2)`. It does not use tokio.

**Considered.** tokio from the start, since the architecture names it as the
shim's runtime.

**Why.** smoltcp is synchronous and wants to be polled by whoever owns the
device. One loop that owns everything has no locks and no wake-up to lose, and
it moved 1.4 GB/s in each direction. That figure was measured with the stack
and the VMM in one process. D28 separates them, and the measurement is owed
again. TLS inspection with rustls will want an async runtime around it, and
that is the point to decide.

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

## D21. The shim carries the path to the VMM and the guest kernel library

**Superseded by D29.** A release records a path relative to the shim and
bundles both libraries. This entry stays as the record of what milestone 0
did, and a build from source against libraries installed on the machine still
works this way.

**Decision.** The shim binary records, at build time, the directories that
hold the VMM and the guest kernel library. On Linux it records them as
`DT_RPATH`, by linking with `--disable-new-dtags`.

**Considered.** Telling the operator to run `ldconfig` or set
`LD_LIBRARY_PATH`, which is what the VMM's README does. Opening the guest
kernel library ourselves by full path before the VMM asks for it.

**Why.** The VMM opens the guest kernel library by bare name while it runs.
Linkers on Linux write a search path as `DT_RUNPATH` by default, and the
loader uses that only for the binary's own dependencies, not for what a
dependency opens. With it, the first Linux boot failed with
"Couldn't find or load libkrunfw.so.5" while the library sat in the
directory the binary named. `DT_RPATH` covers both cases. A shim that finds
its libraries without host configuration is one thing fewer to get wrong on
install, and a per-sandbox process is a bad place for an environment
variable to matter.

**Cost.** `DT_RPATH` is the older mechanism and the one toolchains steer away
from. It also beats `LD_LIBRARY_PATH`, so an operator cannot swap the library
without relinking.

**Revisit if.** The package installs both libraries into the system library
directory, where no search path is needed. Then drop it.

## D22. Refuse what the VMM would fail on without saying why

**Decision.** `enclo-vmm` checks a VM configuration before it calls the VMM,
for the cases where the VMM's own failure is an abort or a silent reboot. So
far: `/dev/kvm` cannot be opened, the memory size is 3073 to 3328 MiB on
x86-64, and the init arguments and environment are too large for the kernel
command line.

**Why.** Each of these is hard to read. Without KVM, the VMM panics inside a
C entry point and the process aborts. A memory size just under 3328 MiB puts
guest memory over the devices on x86-64, and the guest restarts with an empty
console. We saw that one. Going by the source of the VMM's 1.19.8 release, a
command line past 2048 bytes loses its tail on x86-64, devices included, and
aborts the VMM on arm64. The daemon will turn these into API errors, and it
can only do that if the shim returns one.

**Cost.** The checks restate the VMM's internals and will go stale. The
memory range is wider than what fails today, to allow for a larger kernel
image, so 3073 to 3289 MiB is refused although it boots.

**Revisit if.** The VMM fixes the memory layout or returns errors for these.
The memory check names the release it was measured against.

## D23. Other architectures are tested on a second machine

**Decision.** A guest has the architecture of its host, so the second
architecture is tested on a second machine. `scripts/remote-run.sh` copies
the working tree there over SSH, runs a command, and brings the reports back.

**Considered.** Emulating the other architecture on the development machine.
QEMU can emulate a processor with virtualization extensions, and KVM runs
inside that.

**Why.** Emulation would answer whether the code boots and nothing about
time, which is half of what milestone 0 asks. A remote run gives real boot
times and a real system call trace, and the loop is short enough to use
while editing. A copy and the exit test take about three seconds when
nothing needs rebuilding.

**Cost.** It needs a machine. CI needs a KVM runner for Linux x86-64 from
milestone 2 anyway, and one for Linux arm64 once a bare-metal host of that
architecture has booted a guest. So far Linux arm64 has booted one only in a
VM under nested virtualization on Apple Silicon.

**Revisit if.** Nested virtualization becomes common on the machines
contributors have, so the second architecture can run in a local VM.

## D24. Local use is the same daemon, per user, started on demand

**Decision.** Sandboxes run on the user's own machine by default, under the
daemon and `/v1` API that D7 chose. Locally the daemon runs per user and
listens on a Unix socket in `~/.enclo`. Any client that finds no daemon starts
one, and the daemon exits when it is idle. A local machine has no service, no
token, no certificate and no TCP port. Authorization is file permissions plus
the peer's user ID.

One `enclo` binary holds the CLI, the daemon and the MCP server. `enclod`
stays as the name of the daemon role and of the systemd unit on a deployed
host. `enclo-shim` stays a separate binary.

A per-user daemon is never started beside a system one. On a host that has a
system daemon, a user who cannot open its socket gets an error that names the
fix.

D7's decision stands. This entry removes its cost for single-machine use.

**Considered.** An embedded library that boots VMs from the caller's process,
which is the Microsandbox model D7 weighed. A launchd agent or a systemd user
service that keeps a local daemon running. Separate `enclod` and `enclo`
binaries.

**Why.** Local and remote use run one code path, so what a harness does on a
laptop is what it does against a deployed host. A sandbox outlives the harness
that asked for it, which a VM booted from the caller's process cannot. State
and admission have one writer, so two harness sessions cannot both commit the
same memory. The shim process per sandbox exists either way, by D2, so the
library model would save the daemon and nothing else.

A service manager entry is one more thing to install, to remove and to
explain, and it keeps a daemon running on a laptop that is doing nothing with
it. A client that starts the daemon from its own executable cannot pick up a
mismatched sibling, and one file is less to install and sign than two.

**Cost.** Starting on demand has failure modes a service manager does not
have. Two clients race to start the daemon. A crash leaves a stale socket. An
older daemon is still running after an upgrade. A deep home directory pushes
the socket path past the limit, which is 104 bytes on macOS. Each one shows up
as a hang or an error on the user's first command, and each needs a test.

Nothing restarts a crashed local daemon until the next client call. A timer
that lives only in the daemon would let a sandbox outlive its time to live, so
the supervisor of D28 enforces the hard time to live itself.

Every process that runs as the user can open the socket and is an
administrator of that user's sandboxes. That includes a harness's own shell
tool when the harness does not confine it. Local use protects the machine from
code in a sandbox. It does not protect sandboxes from the harness.

A per-user daemon sets no cgroup limits. On Linux those come with the system
install of D26.

**Revisit if.** Harnesses start to confine the MCP servers they launch, so
`enclo mcp` can no longer start a daemon or open the socket. A user-level
service is the fallback.

## D25. The first remote transport is SSH to the daemon's Unix socket

**Decision.** The daemon on a deployed host listens on a Unix socket and on
nothing else. A client reaches it by running `enclo dial-stdio` on the host
through `ssh`. That command copies its standard input and output to the
socket. The HTTP requests are the ones a local socket gets. Encryption and
host authentication are SSH's. Authorization on the host is the socket's file
permissions and the Unix user the SSH login maps to.

Deploy makes a dedicated key for the client. Its line in `authorized_keys`
forces that one command, so the credential a harness uses reaches the API and
gets no shell.

Milestones 1 and 2 have no tokens, roles, TLS or TCP listener. Those arrive
in milestone 3 as `enclo remote expose`, an opt-in way to reach a host for
clients that cannot use SSH.

**Considered.** TLS with bearer tokens on a TCP port, which is what these
documents first described. Using the user's own SSH identity for every call,
with no dedicated key.

**Why.** Someone who can deploy to a host already has SSH to it. Riding that
connection means no port to open, no certificate to issue or pin, and no token
to create, copy and store. The API and the socket permissions are the ones
local use has, so milestones 1 and 2 have one authorization model. Docker's
CLI reaches `ssh://` hosts the same way, by running a dial-stdio command on
the remote.

The user's own identity is a poor fit for a harness. A password login, a key
whose passphrase is not in the agent, or a hardware key that wants a touch
makes tool calls fail once the shared connection expires. A forced-command
key needs no agent and no prompt, and it is narrower than a credential that
may be a root shell.

**Cost.** A client that cannot run `ssh` or hold a key cannot reach a deployed
host until `enclo remote expose` exists. That covers CI and hosted agent
loops.

A second client machine has no command that enrolls it. The key is made on the
machine that ran deploy, and running deploy from a second machine would change
the host to that machine's release. These documents assume the laptop's
harness pointing at the deployed host is the main case. A harness on the
deployed host itself works at no extra cost. Whether a third machine or CI is
what the owner means by a remote machine targeting the system is not
confirmed, and the [roadmap](08-roadmap.md#open-questions) lists it as
awaiting the owner.

The deploy key is an unencrypted file on the client. It gets no shell, but
whoever copies it can create sandboxes on the host, so a guest escape on a
laptop reaches the API of every host deployed from it. This path has no role
narrower than the socket's user. The `runner` role waits for tokens.

The transport depends on sshd honoring forced commands and on an
`authorized_keys` file that deploy may edit. What an SSH channel per API
connection costs in time is not measured. sshd also limits sessions per
connection. The default is ten as far as we know, which is unverified, so
many concurrent calls on one shared connection may be refused.

**Revisit if.** A harness people use cannot run `ssh`. Then
`enclo remote expose` moves earlier.

## D26. `enclo deploy` over SSH is the first deploy path

**Decision.** `enclo deploy <ssh-destination>` installs the release as a
systemd service on a Linux host with KVM, over SSH, and makes that host the
current context. The unit is `enclod`. It runs as the unprivileged `enclo`
user and listens on a Unix socket only. Deploy needs root or sudo on the host
once, for the service user, the unit and the `kvm` group.
`enclo deploy --grant <user>` adds a user to the `enclo` group, so that user
can open the socket.

A container image with a documented docker compose file is a later deploy
path. It is not built now. It is a candidate for milestone 3.

**Considered.** The container image with compose. It buys four things. There
is no root installer to maintain. The image carries the VMM and the guest
kernel library, so there is no glibc baseline to hold. It suits hosts that
run everything in containers. A URL plus a token works from CI or a third
machine.

It costs two. Recreating the container ends every sandbox in it, which breaks
the rule that an upgrade never touches running sandboxes on that path. And it
needs a network listener, so tokens come with it. TLS is kept off the user by
binding to 127.0.0.1 by default and reaching the port through an SSH port
forward, a mesh VPN address or a reverse proxy, each of which the user sets
up.

Of three open points about it, one is answered. A guest boots inside a
container when the container is started with the KVM device and the process
is root. That held on Linux arm64 in the containers of five distributions,
run by nerdctl in a VM under nested virtualization on Apple Silicon. Opening
`/dev/kvm` as a non-root container user is mostly untested. The device's
group ID inside those containers was 994 with no group name, so joining the
`kvm` group by name does not carry over. On Fedora the package install set
the device to mode 0666 in the container, and an unprivileged user with no
extra groups booted the guest. No other non-root case was tried. Per-sandbox
cgroups inside a container have not been tried. None of those containers was
the image this entry describes, since each built the project from source.
The [roadmap](08-roadmap.md#the-linux-arm64-run) has the run.

We also weighed deb and rpm packages. They need a build and a repository per
distribution, and they leave the user to point a client at the host by hand.

**Why.** The goal is a system a user deploys on a machine they own and then
targets, and one command does both. SSH is the access a person with a server
already has. The release travels from the client over that connection, so the
host needs no outbound access to install and gets the client's own version.
The unit runs with `KillMode=process`, so restarting the daemon leaves shims
alive and an upgrade does not touch running sandboxes. Milestone 0 already
drove a Linux host this way. `scripts/remote-run.sh` copies a tree to another
machine over SSH, runs a command and brings the reports back, as D23 records.

**Cost.** An installer that runs as root on a machine that may hold other
things. A bug in install or removal is a bug with root.

The Linux release has a glibc baseline, and which distributions one build
covers is not verified. The host needs systemd, cgroup v2 and `/dev/kvm`, and
many rented servers have no `/dev/kvm`. Hetzner Cloud's documentation says
nested virtualization is not possible on its cloud servers. AWS and Google
Cloud offer it on some instance types, and only when it is switched on.

Boot time under nested virtualization is measured for one kind of nesting,
and not the kind a rented x86 server gives. A Linux arm64 VM run by
Virtualization.framework on an Apple M4 Max reached the agent's hello in a
median of 1392.8 ms, about fifteen times the 91 ms the same machine takes
without nesting, against a target of 150 ms. KVM inside KVM on x86-64 is
still unmeasured. So a user who deploys to a virtual machine may get boots
far slower than the bare-metal figures, and how much slower on a rented
x86-64 VM is not known.

systemd's manual advises against `KillMode=process`, because processes then
escape the service manager. Here that escape is what keeps sandboxes alive
across a daemon restart.

**Revisit if.** Users turn up whose hosts give them no root, or run everything
in containers. The compose path is the answer once its two untested points
have been tried, a non-root user beyond the one Fedora case and per-sandbox
cgroups.

## D27. macOS on Apple Silicon is a shipped target

**Decision.** macOS on Apple Silicon is a shipped target and the platform of
milestone 1. Linux x86-64 with KVM is the deploy target and arrives in
milestone 2. Linux arm64 is not a deploy target. It has booted a guest only
in a VM under nested virtualization on Apple Silicon, and a bare-metal run
is still owed. Whether the VM run is enough is the owner's call, and the
[roadmap](08-roadmap.md#awaiting-the-owner) lists it.

None of seccomp, Landlock, cgroups or the fence exists on macOS. Milestone 1
opens with a time-boxed spike that boots the VMM under a deny-default
Seatbelt profile. Its first run passed on macOS 27.0.1, and the
[security document](07-security.md#the-first-run-of-the-seatbelt-spike) has
the result. Until a profile ships, these documents say plainly that a guest
escape on macOS lands in the user's account.

**Considered.** Keeping macOS as a development platform and shipping first on
Linux. Holding the macOS release until a Seatbelt profile works.

**Why.** Local use is the default, by D24, and the first machine a user has is
their own. The VMM runs on Apple Silicon through Hypervisor.framework, and
milestone 0 passed its exit test there with a median boot of 91 ms. Other
projects already reach a user's Mac through Homebrew with the hypervisor
entitlement. krunkit signs ad hoc at build time and Homebrew's core tap
distributes the result. Microsandbox's tap installs a prebuilt binary that
carries the entitlement, and reports describe its signature as ad hoc. Enclo
itself has only run binaries signed on the machine that built them.

Seatbelt cannot gate the release. It is an unsupported private interface that
an OS update can break, and Apple's developer support has said its profile
language is not documented for third-party use.

**Cost.** On a Mac the VM boundary is the only one until a profile ships.
The [security document](07-security.md) calls the VMM the largest inherited
risk, and a laptop holds SSH keys, cloud credentials and browser sessions.
After a deploy it also holds a key to each deployed host.

macOS has no hard CPU or I/O limit for a sandbox. The guest's memory size and
disk size are the caps, and admission in the daemon is the only budget.

Guests are arm64 on a Mac and x86-64 on the deploy target. An image published
for one architecture does not resolve in the other context, and a command that
passed locally can fail on the host for that reason.

Laptop sleep is untested. Time to live, idle timers, the guest clock and open
connections all cross a suspend. Linux users wait for milestone 2.

The documents assume two things the owner has not confirmed: that macOS ships
with the gap stated if the spike fails, and that milestone 1 is macOS only.
The [roadmap](08-roadmap.md#open-questions) lists both as awaiting the owner.

**Revisit if.** The spike fails and the owner does not accept the stated gap.

## D28. A sandbox is two processes

**Decision.** Each sandbox is two processes from the `enclo-shim` binary. The
supervisor owns the network stack, the policy engine, the DNS gateway,
secrets, the control socket and the agent socket. The VM process runs the VMM
and nothing else. It gets its network as one end of a socket pair that the
supervisor hands it when it starts.

This changes D2, where one process per sandbox linked the VMM and did
everything, and D3, whose stack now lives in the supervisor.

It inverts the roles of milestone 0. There `enclo-shim vm` holds the stack,
the agent listener and the agent session, and `enclo-shim run` only starts it
and reads its report.

The supervisor drains the guest console through a pipe with a size cap, on
both platforms.

**Considered.** One process that holds the VMM and the stack, as D2 decided
and as milestone 0 runs.

**Why.** What the split contains depends on the platform. On Linux, seccomp
can deny the VM process IP sockets, so a guest that escapes the VMM lands in a
process that holds no secrets and cannot open an IP socket. Its remaining path
to the network is the supervisor's frame parser, the one the guest already
talks to. On macOS the split contains nothing unless a Seatbelt profile ships,
as D27 says. Without one, an escaped VM process can open sockets itself and
read the user's files.

On both platforms the supervisor outlives the VMM's `_exit`, which D14
describes. It reports how the guest ended. It enforces the hard time to live
when no daemon is running, which D24 needs. It can cap the console log, which
the VMM today opens by path and writes without a limit.

The long-running shim is written in milestone 1 whatever its shape, so the
split costs least now.

**Cost.** A second long-lived process per sandbox. Its memory is not
measured, and D2's 33 MiB is for one process.

It is a rewrite of the shim. The stack, the agent listener and the session
code move from one subcommand to the other, and one end of the socket pair
now crosses into a new process.

Every figure measured with the stack inside the VM process has to be measured
again. That is 1.4 GB/s each way on macOS, 350 MB/s down and 260 MB/s up on
Linux x86-64, and the boots of 91 ms and 176 ms. In milestone 0 both ends of
the socket pair sit in one process. After the split every frame passes
between two.

Both processes come from one binary, so the supervisor's file also links
the VMM and on macOS carries the hypervisor entitlement. On Linux the
supervisor still opens IP sockets, so the fence still decides what a
compromised supervisor can reach.

**Revisit if.** The repeated measurements show the split costs enough
throughput or boot time to matter to real workloads.

## D29. Releases bundle the VMM and the guest kernel library and find them relative to the shim

**Decision.** A release is self-contained. It holds `enclo`, `enclo-shim`, the
project's own builds of the VMM and the guest kernel library, the system
image, a small Alpine root image that doctor and the smoke tests boot, a
pinned `mkfs.erofs` and a writable-disk template. The shim finds its
libraries by a path relative to itself, `@loader_path/../lib` on macOS and
`$ORIGIN/../lib` as `DT_RPATH` on Linux.

This supersedes D21's absolute paths. It is a new decision. D21's "Revisit if"
names a different case, a package that installs both libraries into the system
library directory.

On macOS the release installs under the Homebrew formula's `libexec`, because
Homebrew's own formulae for the VMM and the guest kernel library own the
same file names in its library directory. On first use the versioned shim,
the libraries and the system image are copied to `~/.enclo/dist/<version>/`,
so a later `brew upgrade` cannot remove files a running sandbox pinned.

A release tarball is checked against a signed checksum manifest. The public
key is compiled into the CLI.

Milestones 1 and 2 have one writable-disk size. The release ships one template
and no `mke2fs`, so a request for another size is refused.

**Considered.** A Homebrew formula that depends on Homebrew's build of the
VMM, which is what krunkit does. It bundles nothing and builds no kernel.
Homebrew upgrades the VMM without a pin, and D1 lists a changing C API as a
cost, so the VMM under Enclo would change on someone else's schedule. It also
does nothing for a Linux host without Homebrew, and milestone 0 had to build
the VMM from source on its Debian machine.

Keeping D21's absolute paths. A directory recorded on the build machine means
nothing on the user's machine.

A hash of the tarball compiled into the CLI. The Linux tarball contains the
Linux CLI, and a binary cannot hold the hash of the archive that contains it.

For disk sizes, a template per size, a bundled `mke2fs`, or growing the
filesystem from inside the guest. Each is more to ship or build than
milestones 1 and 2 need.

**Why.** Install is one step, and nothing is built or downloaded after it. The
VMM stays pinned, as D1 decided. The lookup is the one D21 found: the VMM
opens the guest kernel library by bare name, and a search path on the shim
covers that on both platforms. Microsandbox ships this layout on macOS, a
binary with a relative search path and the guest kernel library beside it.

There is no upstream macOS binary of the guest kernel library. The 5.6.4
release has none among its files, so release CI builds the library, and that
means building a Linux kernel.

**Cost.** The project becomes a distributor of the VMM and the guest kernel
library. It tracks their security fixes, holds a glibc baseline on Linux,
and runs a kernel build in release CI. The guest kernel library's README
says that compiling a Linux kernel natively on macOS "is not an easy feat".

The guest kernel library contains a Linux kernel. Its README says a binary
distribution has to be accompanied by the source of that kernel and of the
library, so each release needs a source bundle. Nobody qualified has checked
the licenses, and that check is due before the first public artifact. The
owner has not confirmed bundling with these duties, and the
[roadmap](08-roadmap.md#open-questions) lists it as awaiting the owner.

On macOS the project's build of the VMM has to set the library's install name,
which replaces its signature, so CI signs it again. Nobody has run that step.
Milestone 0 only ran binaries built and signed on the same Mac, so a release
that loads its bundled libraries on another Mac is unverified. Whether
releases are signed ad hoc or with a Developer ID also awaits the owner.

A sandbox gets the one disk size, whatever its workload needs.

**Revisit if.** Upstream publishes a macOS build of the guest kernel library,
which removes the kernel build. Or the VMM's C API settles and distributions
carry the versions we pin, so depending on them costs less than bundling. On
27 November 2026 Fedora 43 and openSUSE Tumbleweed packaged both libraries,
and neither had the pinned pair of versions.
[Operations](06-operations.md#what-a-release-holds) has what each carried.

## D30. The harness connects through a stdio command that holds no address and no secret

**Decision.** A harness connects to Enclo by starting `enclo mcp`, a stdio
command on its own machine. `enclo setup` registers that command through the
harness's own command, `claude mcp add` or `codex mcp add`. Harness
configuration holds no address, no certificate and no token.

A context is a named place sandboxes run: the local machine, or a deployed
host. The current context decides where sandboxes run, and `enclo mcp`
resolves it once, when it starts.

The `run` tool waits a bounded time and then returns an exec ID with the
output so far. It accepts that ID to continue. `enclo mcp` answers
`initialize` and `tools/list` without touching the daemon. The API gains a
plain HTTP endpoint that reads exec output by offset. WebSocket attach, PTY
and stdin arrive in milestone 2.

**Considered.** MCP over streamable HTTP served by the daemon, with a `runner`
token. That puts a URL and a token in the harness's configuration, and every
deploy or switch of context means editing it.

Resolving the context on every tool call. `enclo use` in another terminal
would then move a running task to another machine and another CPU
architecture, away from the files it already made.

A `run` tool that waits for the command to end. Codex CLI ends a tool call
after 60 seconds by default and gives a server 10 seconds to start. A test
suite can run longer than that. Raising the limit means editing the harness's
config file, which `enclo setup` does not do.

Writing each harness's config file directly. The format of that file is the
harness's to change, and its own command is the supported way in.

**Why.** `enclo deploy` and `enclo use` change where sandboxes run and never
need a harness edit. Claude Code and Codex CLI each register a stdio server
with one `mcp add` command, and each starts such a server outside its command
sandbox, so `enclo mcp` can open the socket and start the daemon. A session
that keeps its context keeps its sandbox IDs on one host. An exec with an ID
survives a tool timeout, a daemon restart and a dropped SSH connection, and
the model picks it up again by offset.

**Cost.** Following a change of context takes a new harness session or an MCP
reconnect. A long command costs the model extra tool calls.

The socket and SSH paths have no `runner` role. `enclo mcp` limits itself to
sandboxes that carry its session label and to the default network policy.
That is a convention in the client. A harness with an unconfined shell tool
can run `enclo` itself. The role arrives with tokens in milestone 3.

Setup depends on each harness keeping its `mcp add` interface, so it falls
back to printing the entry. A harness on a machine with no `enclo` binary
cannot connect until `enclo remote expose`. One harness configuration runs
arm64 guests on a Mac and x86-64 guests on a deployed host, so every tool
result has to name the context.

**Revisit if.** A harness that matters cannot start a stdio server. Streamable
HTTP with a token is the opt-in answer, alongside `enclo remote expose`.

## D31. No host mounts in the first two milestones

**Decision.** Milestones 1 and 2 have no host mounts. Files go in and out as
tar through the files API.

**Considered.** Mounting the user's project directory into a local sandbox,
which is what someone running sandboxes on their own machine expects. A
read-only mount behind an explicit flag.

**Why.** A mount cannot work on a deployed host, because the directory is on
the laptop. Local and remote contexts would then behave differently under one
harness configuration, which D30 exists to prevent. The VMM's README warns
that virtio-fs does not confine the guest to the shared directory. On Linux
the shim's Landlock rules were meant to contain that, and macOS has nothing
like Landlock behind it, as D27 records.

**Cost.** Each task copies its files in and its results out. People will ask
for mounts. The owner has not confirmed this decision, and the
[roadmap](08-roadmap.md#open-questions) lists it as awaiting the owner.

**Revisit if.** Copying as tar is too slow for real repositories. Opt-in host
mounts stay on the list for milestone 5, and a read-only mount for a local
context is the first form to try.

## D32. An interim `enclo` command boots a VM per command, with no daemon

**Decision.** Ahead of milestone 1 the repository has an `enclo` command and
an MCP server that work without a daemon. A sandbox is a private disk under
`~/.enclo`. Each command boots a microVM on that disk with the milestone 0
shim, runs, and shuts the VM down. Files and installed packages persist
between commands. Processes do not.

`enclo setup` registers `enclo mcp` with Claude Code and Codex through each
harness's own command, as D30 decided. `enclo new`, `exec`, `run`, `ls`,
`rm` and `doctor` work from a terminal. A sandbox runs one command at a
time and refuses a second.

This is an interim shape and not milestone 1. It reverses no entry in this
log. The daemon of D24, the two-process shim of D28 and the release of D29
are still the plan. The [roadmap](08-roadmap.md#the-interim-command) says
what the command does today and how it was checked.

**Considered.** Waiting for the daemon of milestone 1. That milestone holds
the shim rewrite, the daemon, the image builder and release engineering, and
the roadmap rates the risk that it is too large as high. Until all of it
lands, a harness could run nothing.

A daemon-first minimal build: the per-user daemon of D24 with create and exec
and nothing else. Processes would outlive a call, and the code would sit
closer to the design. It needs more before a harness makes its first call.
The milestone 0 shim boots, runs the commands in its spec and exits, so a
shim that stays up has to be written first, and then a daemon that starts on
demand under a lock and adopts what is running.

**Why.** The owner wants harnesses to be able to use Enclo now.

A boot is cheap enough to pay on every command. On an Apple M1 Max,
`enclo doctor` reported a sandbox that booted in 140 ms and ran a command,
212 ms in all, and `enclo exec` with a short command took 0.2 s end to end.

What a harness sees keeps the design's names. The harness entry is the stdio
command `enclo mcp`, registered the way D30 says. The tools are the six the
design lists, plus `stop`. `run` waits at most 45 seconds and continues by
exec ID, as D30 decided. A harness configuration made today is therefore
meant to keep working when the daemon arrives, with the same entry and the
same tool calls. The terminal commands `enclo new` and `enclo exec` are not
names the design has.

**Cost.** No process outlives its command. A dev server or a watcher cannot
be left running between calls, which the designed sandboxes allow.

A command that times out or is stopped loses what it wrote in its last
seconds, because the VM is ended with the disk mounted. The sandbox stays
usable.

There is no time to live and no idle timeout. Each harness session that uses
a tool leaves a sandbox behind, and nothing removes one but `enclo rm`, so
they accumulate.

There is no policy beyond one egress mode. A sandbox has milestone 0's
`public` mode or no network device, and nothing else can be chosen.

Every caller is an administrator. There is no daemon to check a peer, so any
process of the user can run `enclo` against any sandbox.

The guest is Alpine only, no host directory is shared, and the install was
`make install` from source until D33 added a Homebrew cask.

Milestone 1 replaces part of this work: sandboxes kept as directories with a
lock file, the exec path that boots once per command, and file tools that
pass content as command arguments because the agent protocol has no stdin.

The carry-over of a harness configuration is untested, since no daemon
exists. The entry holds the absolute path of today's binary, which is
`~/.enclo/bin/enclo` after a build from source and `/opt/homebrew/bin/enclo`
after a Homebrew install. A release that installs `enclo` somewhere else
needs `enclo setup` run again.

**Revisit if.** The daemon exists. `enclo mcp` and the CLI then move onto its
API, and a new entry closes this one.

## D33. The interim command ships as a Homebrew cask that bundles nothing

**Decision.** The interim command of D32 installs on an Apple Silicon Mac
with `brew install nsttt/enclo/enclo`. The tap holds a cask, and the cask
installs one tarball that `scripts/release.sh` builds: the `enclo` command,
the shim signed ad hoc with the hypervisor entitlement, the system image and
`mkimage.sh`.

The tarball holds no part of the VMM or of Alpine. The cask depends on
Homebrew's `libkrun`, `erofs-utils` and `e2fsprogs`. Its install step runs
`mkimage.sh all`, which downloads Alpine's minirootfs from Alpine, checks it
against a pinned checksum, and builds the root image and the sandbox disk
template beside the shim. `guest/build.sh` builds those two images with the
same script, and the root image an install built was byte for byte the one a
build from source made.

`enclo` finds a runtime at `../libexec/enclo` from the real path of its own
binary. That comes after `ENCLO_DIST` and before `~/.enclo/dist/current`, so
a packaged `enclo` runs the shim it shipped with. Sandboxes run from
Homebrew's directory, and nothing is copied to `~/.enclo/dist`.

This is not the release of D29, which is still the plan for milestone 1.

**Considered.** A formula that installs the same tarball. Homebrew treats a
formula with no bottle as a build from source and checks the developer tools
first. On the development Mac, with Homebrew 7.0.12, macOS 27.0.1 and
Xcode 26.3, it refused with "Your Xcode (26.3) at /Applications/Xcode.app is
too outdated". A cask installs with no such check.

A formula with bottles built in CI. Homebrew's documentation sends prebuilt
software to casks, and a bottle would have to hold the sandbox disk
template, which is 8 GiB of mostly holes. Not tried.

Shipping the Alpine root image inside the tarball. It is 5.5 MB and would
save the download. It would also make each release a redistribution of
Alpine's packages, some of them under the GPL, with the duties D29 lists for
the guest kernel library.

Bundling the VMM and the guest kernel library, as D29 decides. That needs a
kernel build in CI, which does not exist.

**Why.** The owner wants an install a user can run in one command. Homebrew
has the VMM at 1.19.8 and the guest kernel library at 5.6.4, the versions
milestone 0 was tested with.

**Cost.** Homebrew upgrades the VMM without a pin, which is the reason D29
gives for bundling.

The release is signed ad hoc and Apple has not notarized it. Homebrew gives
every file a cask downloads the quarantine attribute, and macOS refuses to
run such a file unless it is notarized, so the cask's first step removes the
attribute from the release's files. Homebrew's own documentation calls that
a bypass and does not accept it in its official taps. A user trusts the tap
and the checksum in the cask, as with a formula from any tap.

A developer builds the release by hand on a Mac. No CI builds it and nothing
signs the checksum.

This tarball is the project's first public artifact. It holds no part of
the VMM, the guest kernel library or Alpine, so the licence check D29
promises was not done for it. That check is still due before the first
release that bundles them.

The install needs Alpine's download server. If that server is down, the
install fails.

It has run on two Macs. On 28 November 2026 the release was installed from
the tap on the M1 Max that built it, with macOS 27.0.1, and on an M4 Max
with macOS 27.2.1 and Homebrew 7.0.16 that had never built the project. On
both, `enclo doctor` passed, the shim still carried the hypervisor
entitlement, and a sandbox installed a package from the network. So a shim
signed ad hoc on one Mac does run on a second, which was an open question.
D29's version of that question is still open, because its release also
bundles the libraries. No other Mac and no earlier macOS has run it.

`brew upgrade` replaces the directory sandboxes run from. What that does to
a command that is running at the time is untested. Since D34 a sandbox
stays up between commands, so the advice is `enclo stop --all` before an
upgrade; a VM that is up keeps the runtime it booted with until it stops.

**Revisit if.** The owner has a Developer ID. The release is then signed and
notarized, and the cask drops the step that removes the quarantine
attribute. Also when milestone 1's release exists, which replaces this one.

## D34. Interim sandboxes stay up between commands, with a supervisor per sandbox and no daemon

**Decision.** In version 0.2.0 a sandbox's first command boots its VM and
the VM stays up. Files, packages and processes persist while it is up, and
it shuts down cleanly after 15 minutes with no command running. Commands
run side by side, files move in and out as tar streams, sandboxes have
names, defaults live in `enclo config`, and new disks are 64 GiB.

This changes the interim command of D32. It does not reverse D24, D28 or
D29: the daemon, its API and the release layout are still the plan. Part of
D28 is now built. A running sandbox is two processes: the supervisor
`enclo-shim serve`, which runs the agent session, the network stack and the
console and records every result, and the VM process `enclo-shim vm`, which
runs the VMM and nothing else. A VM that hangs or dies can be killed and
its commands still get a result.

**The listener.** Each running sandbox has a control socket,
`run/ctl.sock`, mode 0600, bound by relative name so a long home path still
fits. The supervisor checks the peer's uid against its own on every
connection and closes a mismatch. A frame is a big-endian length, a kind
byte and a payload: `J` for one JSON object, `D` for raw stream bytes. This
is an interim protocol against 01 §Three protocols, and the daemon's API is
expected to replace it. Every request carries `"v": 1`. The `status` and
`shutdown` requests, and the `ok`, `code` and `message` reply fields, are
frozen: fields may be added and none removed, so a newer `enclo` can always
ask an older supervisor what it is and stop it.

**Starting and finding a VM.** There is no start command: a command that
finds the sandbox stopped boots it. Whoever takes the sandbox's free lock is
the one starter, so callers that arrive together share one boot. A stale
socket from a killed supervisor is removed by the next starter, and the lock
says whether a VM is up, since the kernel frees it when both processes are
gone. `enclo ls` reads the state from the lock and `run/vm.json` without
opening a connection: stopped, starting, running with its command count,
stopping, or busy for a lock held by a copy or a removal.

**Several commands.** Up to 32 commands run at once in one sandbox; the
33rd is `quota_exceeded`. Each runs in its own process group, and a command
ends when its first process exits. A background process it left keeps
running, and what it prints later is discarded unless redirected.

**Two kinds of stop.** At the command line `enclo kill` ends a command and
leaves the sandbox up, and `enclo stop` shuts the sandbox down. In the MCP
tools `stop` keeps its 0.1.0 meaning, ending a command, and a new tool,
`shutdown`, powers off. The names differ because a model that called
`stop` in 0.1.0 meant "end my command", and keeping that meaning costs a
harness nothing.

**The shutdown sequence.** Every shutdown goes the same way, whether asked
for, from the idle timer, a signal or a removed home. Running commands get
SIGTERM, then SIGKILL after a grace of 5 s (0 for `rm` and `run`). The agent
syncs and unmounts the disk, or remounts it read-only when unmount fails,
and says whether that worked. The supervisor waits for that answer at most
grace plus 20 s, then 10 s for the VM process, then kills it. The worst case
is 35 s with the default grace, and the disk is clean in every case that
does not end in that kill. A supervisor that is killed leaves the VM
process 30 s to notice and power off on its own. A command's timeout ends
that command and never the VM.

**Idle.** A sandbox is idle when no command runs and no stream or freeze is
held. The default is 15 minutes, against the 20 minutes the design names
for the daemon, because nothing else bounds how many VMs a user leaves up.
`--idle-timeout 0` means never. A server that is still serving does not
count as activity, since enclo cannot see inside one. Host sleep does not
advance the timer, and the supervisor sets the guest clock when it finds the
two clocks more than 2 s apart. There is no time to live.

**Agent capabilities.** The agent announces `exec.multi`, `exec.signal`,
`exec.stdin`, `poweroff.grace`, `fs.freeze`, `clock` and `fs.tar`. The
protocol version stays 1. A new shim refuses a guest image that lacks a
capability it needs before the disk is mounted, and says to reinstall. A
sandbox made by 0.1.0 boots on the new runtime with its disk as it is.

**Config.** `$ENCLO_HOME/config.json`, mode 0600, holds five keys:
`sandbox.defaults.cpus`, `sandbox.defaults.memory`,
`sandbox.defaults.idle_timeout`, `session.base` and `prune.older_than`. A
flag wins over `ENCLO_CPUS`, `ENCLO_MEMORY_MIB` and
`ENCLO_IDLE_TIMEOUT_SECS`, which win over the file, which wins over the
built-in defaults. No MCP tool writes the file. `session.base` names a
sandbox that every new harness session starts as a copy of, running or not,
and `prune.older_than` sets the age of the start-up prune. `enclo setup`
carries the three variables into the harness registration when they are
set.

**Error codes.** Every failure carries one of the codes of 05 §Conventions.
`conflict`, `not_found`, `invalid_argument`, `unavailable`, `quota_exceeded`
and `internal` keep their meanings. `not_supported`, `insufficient_storage`,
`image_not_found` and `unsafe_path` are added, the last for an archive
member the extractor refused. `host_full` and `policy_denied` stay reserved.
`--json` on every command gives the code as `error_code`.

**Disk.** New sandboxes get a 64 GiB sparse disk, the interim answer to
open question 10. mke2fs would give that size a 512 MiB journal, which the
guest fills in on the host as it writes, so the journal is fixed at 64 MiB,
what an 8 GiB disk gets. The upper filesystem is mounted with
`noinit_itable`, so the inode tables are not zeroed in the background. An
empty disk takes 5,568 KiB on the host, and a running sandbox that did
nothing for 20 minutes, with an idle timeout of 30, took 5,744 KiB, the
same as after 5 minutes and after it stopped, measured on an M1 Max. Sandboxes made
before keep their disk and its size, and so do their copies. An install
rebuilds the template only when it is missing or of the wrong length, which
needs no network.

**Names and prune.** A name is a lowercase letter, then up to 31 lowercase
letters, digits and hyphens, not ending in a hyphen, and not `current` or
`all`. Names have no underscore, so a name is never an id. `enclo prune`
and the MCP server's start-up prune remove only unnamed sandboxes that
`enclo run`, `enclo doctor` or the MCP server made, unused for 14 days, and
never the session base, `current` or one that is running. A name is the
interim form of the design's `persistent` flag: what has one is kept.

**Considered.** The daemon of D24 first. It would also keep sandboxes up,
and it needs a start-on-demand daemon, its API and adoption of running VMs
before any of this works. A supervisor per sandbox gives the same lifetime
to the same harness calls, and the daemon can adopt the supervisors later
since each already answers on its own socket.

**Cost.** A running sandbox holds its memory until it idles out, and there
is no admission control: a user can start more VMs than the machine has
memory for. `enclo stop --all` is the remedy.

Each sandbox keeps a console log, capped, and a supervisor log under
`run/`.

On macOS the supervisor and the VM process run as the user with no
sandbox profile, as in 0.1.0, but they now live for minutes instead of one
command.

The MCP tools have no `pull`. Nothing a model asks for writes files to the
user's machine; `enclo pull` is for a person at a terminal.

Two workspace crates were added, `enclo-ctl` for the control protocol and
`enclo-tar` for the tar streams and the extractor.

**What was run and what was not.** On an Apple M1 Max with macOS 27.0.1:
`make e2e` passed with the serve smoke test, 372 CLI checks and 178 MCP
checks, ending with no process of either temporary home left. A cold
command takes about 0.25 s, a warm one 5 ms, a 70 MiB push 0.27 s and its
pull 0.15 s, boot to ready about 142 ms, and the network about 930 MB/s each
way, the same as before the shim split. A reinstall while a sandbox was up
kept it running on the supervisor it had, with its processes, and it then
stopped cleanly. That the next boot uses the new runtime follows from
the boot reading the dist each time, and no run checked it.

Not run: the Linux host code, which is compiled and linted for
aarch64-unknown-linux-musl only, among it the `SO_PEERCRED` peer check, the
`/proc` listing of a process group, `cp --reflink` of a frozen disk and the
`POLLHUP` rule for a client that went away. Host sleep with a sandbox up was
not tried, so the clock resync has been tested only with an injected clock.
A real `brew upgrade` from 0.1.0 to 0.2.0 was not tried. The low-disk
shutdown was tested with an injected free-space figure.

Two real harness sessions used 0.2.0 on 28 November 2026, each given the
server on its command line with a temporary `ENCLO_HOME`, so nothing was
registered in its configuration. Claude Code 2.1.332 installed python3,
started `python3 -m http.server` with nohup in one call, fetched it in a
later call, ran two commands at once, shut the sandbox down and found the
server gone and python3 still installed after the next boot, in 67 s.
Codex CLI 0.172.0 did the same server, shutdown and check in 28 s. The
Claude Code session found that `localhost` in the guest resolves to `::1`
first, so a server that listens on IPv4 only is reached at `127.0.0.1`,
and busybox `wget` does not fall back.

The first three work packages of the plan each had a separate tester
and code reviewer, and the fourth a code reviewer. Packages 5 to 10 were
built and checked by one engineer, with no separate review; see the
branch's commit messages.

**Revisit if.** The daemon exists. It takes over starting and adopting
supervisors, its API replaces the control socket for clients, and a new
entry closes this one.

## D35. The daemon drives the interim runtime, and every client moves onto `/v1`

**Decision.** The per-user daemon of D24 exists. `enclo daemon` serves
`/v1` as HTTP/1.1 with JSON on `~/.enclo/run/enclod.sock`, and the CLI and
`enclo mcp` are its clients. A client that finds nothing answering takes
`run/enclod.lock`, starts `enclo daemon --home <home>` in a session of its
own, and waits for `GET /v1/node`. The daemon exits after ten minutes with
no request and no sandbox up, `ENCLO_DAEMON_IDLE_EXIT_SECS` to change it.

The daemon runs sandboxes the way the interim command of D34 did. A
sandbox is still a directory under `~/.enclo/sandboxes` with its disk, its
`meta.json` and its lock, and its VM is still an `enclo-shim serve`
supervisor reached on its control socket with the protocol of `enclo-ctl`.
That code moved from `enclo-cli` into `enclo-daemon` unchanged.
`state.db` sits beside the directories and holds what they do not: labels,
the time to live, the image and policy, and the last state seen with its
reason. The reconciler adopts every directory with no row, which is how
sandboxes the interim command left running come under the daemon, running.

Further choices this makes:

- **The time to live.** A sandbox with no name gets 24 hours unless it asks
  for another, and one with a name gets none unless it asks. A name is the
  form the design's `persistent` flag already had in D34, so a person's
  named sandboxes do not disappear, and the ones tools make for one use do.
  A sandbox adopted from before the daemon counts its time from adoption.
  The supervisor holds the deadline, from the sandbox's `expires` file at
  boot and from a `deadline` control request after a change, and stops the
  VM at it by the wall clock with reason `expired`, daemon or no daemon. The
  next reconciler pass removes it.
- **Admission.** Budgets come from the machine at start: four vCPUs a core,
  and the machine's memory, by what each running guest was given.
  `ENCLO_MEMORY_OVERCOMMIT` scales the memory. Only a boot is admitted: a
  stopped sandbox is a disk and holds nothing. Boots under way hold a
  reservation. A refused boot is `host_full`.
- **Create does not always boot.** `POST /v1/sandboxes` boots and waits, as
  05 says, unless `?start=false`. `enclo new` and the MCP `create` tool ask
  for that and keep their D34 behaviour: the first command boots.
- **A client older than the daemon** uses it as it is. Fields are added to
  `/v1` and never repurposed, so an older client reads a newer daemon's
  answers and ignores what it does not know. A client newer than the
  daemon asks it to exit and starts its own version, as 05 says. This
  answers open question 11 of the roadmap.
- **Routes beyond the list in 05**: `POST /v1/sandboxes/prune`, which
  removes the unnamed sandboxes tools made and nobody used for a number of
  days, with a list of ids to keep; `POST /v1/node/exit`, for the handoff
  to a newer client and for `enclo uninstall`; and `GET .../execs` to list a
  sandbox's execs. Output is read with `until_exit` to wait for the end
  instead of the next bytes, which is what the MCP `run` tool does.
- **Two read modes for output.** By default `output` returns the first
  `max_bytes` from the offset, which is what a terminal follows. With
  `ends=true` it keeps the start and the end of a longer stretch and
  counts the middle, which is what a tool result needs. Output does not
  wrap, since each stream keeps its first 16 MiB and counts the rest, so no
  gap marker is needed.
- **Ids stay those of D34**: `sb_` and eight characters, and an exec's id is
  its number in the sandbox. Idempotency keys and pagination are not built.
- **The client is written by hand**: about 250 lines of HTTP/1.1 on a Unix
  socket, one request per connection, so `enclo mcp` and the CLI start
  without an async runtime. The daemon uses axum and tokio, and the OpenAPI
  document is generated from the Rust types with utoipa.
- **`enclo uninstall` takes out harness entries only for the default
  home.** With `ENCLO_HOME` set it leaves them and says so, because a test's
  home must never edit the user's harness configuration.

**Considered.** Rewriting the sandbox runtime inside the daemon, with
in-memory supervision and a ring buffer as 02 draws it. It would have thrown
away the D34 code that `make e2e` already checks, and the supervisors
interim installs leave running would not be adoptable.

A daemon default for the time to live that applies to every sandbox,
named or not, as 05 reads. It would remove a person's `enclo new --name
dev` a day after it was made.

Booting on `enclo new`. It is what 05 says of create, but every `enclo new`
in a script would hold a VM for its idle timeout, and admission would refuse
boots that the interim command made in turn.

**Why.** Every user-visible behaviour of D34 survives, and the e2e suites
that check it pass through the daemon. The parts only a daemon can do,
state, admission, the time to live and adoption, sit on top.

**Cost.** `state.db` and the directories can disagree between two passes of
the reconciler, five seconds apart. The interim layout is the daemon's
storage, so the image builder and volumes have to fit around it.

The daemon finds a push's exec, for the MCP `push` tool to report while
the copy goes on, by looking for a new running exec once the upload has
started. Two pushes started at the same moment in one sandbox could each
report the other's number.

The peer check refuses another user's connection. No test has run as a
second user.

**What was run and what was not.** On an Apple M1 Max with macOS 27, on
1 December 2026: 523 unit tests, among them every route served on a real
socket against a home with stand-in images, and `make e2e`, which passed
the serve smoke test (74 checks), `scripts/e2e-cli.sh` (394) and
`scripts/e2e-mcp.py` (185), every command and tool going through the
daemon. The CLI suite checks that the daemon starts on demand with a
socket of mode 0600, that six clients racing to start it get one, that it
exits by itself when idle, that no enclo process listens on TCP, that
killing it under a running command interrupts nothing and the next one
finds the sandbox running, that an older daemon is replaced by a newer
client which adopts what runs, and that a sandbox past its time to live
stops with no daemon and is removed by the next. The MCP suite checks that
`initialize` and `tools/list` start no daemon and the first tool call does.
On Linux x86-64, on `enclo-dev`, the unit tests of the five crates of this
work passed, the peer check and the host's boot time included. No VM was
booted there.

Not run: a connection from a second user, a real reboot for
`host_restarted`, a host that slept with a sandbox up, and a harness session
through the daemon.

**Revisit if.** Supervision moves into the daemon, which ends the interim
layout. Also when the system daemon of milestone 2 needs a time to live
policy that names cannot opt out of.

## D36. The VM process applies its own Seatbelt profile, and does not boot without it

**Decision.** On macOS the VM process of every sandbox applies a
deny-default Seatbelt profile to itself, through
`sandbox_init_with_parameters`, after it has loaded libkrun and the guest
kernel library and before libkrun creates the VM. The profile allows the
sandbox's three disk images, its two libraries, its run directory and Unix
sockets there, and Apple's `system.sb`. It has no rule for IP and none for
starting processes. If the profile does not apply, the process ends with the
reason and the sandbox does not boot. There is no switch that turns it off.
The supervisor is not confined.

**Considered.** Applying the profile with `sandbox-exec`, as the first run of
the spike did. Apple has deprecated that wrapper, and it would put a second
program on the path to every boot. Shipping without a profile until Apple
documents one. A profile on the supervisor too: it holds the IP sockets and
would need rules for every destination the policy allows, which Seatbelt can
only express as broad network rules, so it buys less and is not tried.
Booting anyway when the profile fails, with a warning. Then a release that
says its sandboxes are confined would run unconfined on a macOS that broke
the interface, and only a user who reads the log would know.

**Why.** Without it nothing on macOS stands between a guest that escapes the
VM and the user's account. With it the escaped process cannot read the
user's files or keys, reach the network or the daemon's socket, or start a
program, and the two-process split contains the network on macOS as it does
on Linux. The runs in the
[security document](07-security.md#the-second-run-the-profile-the-shim-applies-itself)
showed no cost to boot time and no denial during a guest's work. Chromium
applies its profiles the same way.

**Cost.** Seatbelt is an unsupported private interface. A macOS update that
changes it stops every sandbox on that Mac from booting until a release
fixes the profile, and the release workflow can only check that the profile
applies on GitHub's runner, not that a guest boots under it. It has run on
macOS 27.0.1 only, and macOS 26 is untried. The system does not log every
denial, so "no denials logged" is weaker evidence than it sounds. The
supervisor's parsers remain a path into the user's account.

**Revisit if.** Apple documents a supported way to confine a process that
uses Hypervisor.framework, or a macOS release breaks the interface.


## D37. Images are flattened by our own two passes in front of `mkfs.erofs`

**Decision.** `enclo-image` pulls an OCI image and builds its root image in
four steps: it resolves the reference to the manifest for the host's guest
architecture, downloads the config and layer blobs with their sizes and
digests checked, flattens the layers into one tar stream, and pipes that
into `mkfs.erofs --tar=f -b4096 -zlz4hc -T0`. The flattening is ours. A
first pass reads every layer's headers and works out which member is left at
each path once whiteouts, opaque directories and a file in place of a
directory are applied. A second pass copies those members record for
record, so modes, owners, times and extended attributes in pax records come
through as they were, `security.capability` among them. POSIX ACLs are
dropped, and a hard link whose target a later layer replaced or removed
becomes a copy of what it pointed to.

A sandbox's `meta.json` names its image, its root image and the image's
environment. Every command starts with that environment, in front of
enclo's defaults and its own, so `PATH` is the image's. Its working
directory stays `/root`: a sandbox is a workspace, and the API cannot tell
a default `/root` from one a caller asked for. A copy keeps its source's
image, since its disk is an overlay on it. Leaving `image` out, or naming
`alpine`, still means the release's bundled Alpine, which needs no
registry, so the default image is the bundled one and `enclo setup` pulls
nothing.

The registry client is `ureq` on rustls, a blocking client: a pull runs on
a thread of the daemon's blocking pool and needs no async client. gzip
layers go through `flate2` and zstd layers through `ruzstd`, which is pure
Rust, so a release bundles no C zstd. Builds of one manifest digest take a
file lock, so concurrent pulls of one image build it once.

**Considered.** `mkfs.erofs` reading the layers itself. Its tar mode reads
one stream and knows nothing of layers: it has `--ovlfs-strip` and `--aufs`
for whiteouts within a stream, not for one layer hiding another. Unpacking
the layers into a directory and building from that, which needs root or a
user namespace to keep owners, and a copy of every file. A Rust EROFS
writer, which 03-storage leaves for later behind the same interface.

**Why.** Two passes over the blobs cost a second read of compressed layers,
which is fast next to the download and the build, and keep nothing in
memory but each layer's headers. Copying records whole is what keeps
extended attributes, which a rewrite through a tar library that drops them,
as `enclo-tar` does, would lose. Dropping ACLs answers the gap 03-storage
names: the x86-64 guest kernel has no ext4 ACLs, so overlayfs could not
copy up a file that carries one.

**Cost.** A whiteout in a real image is not tested: python:3.12-alpine,
python:3.12-slim, node:22-bookworm-slim and alpine:3.21 have none, so the
rules rest on unit tests. A file that carries an ACL loses it. A pull needs
`mkfs.erofs` from erofs-utils on the host until the release carries a
pinned one: Homebrew's on a Mac, the distribution's on Linux. Images are
public only. An image's `WorkingDir`, `User`, `Entrypoint` and `Cmd` are
recorded and not applied. Nothing collects images nobody uses but
`enclo image rm`.

**Revisit if.** An image fails to build or to boot because of a layer quirk
the unit tests do not cover. Or a pinned `mkfs.erofs` ships, which removes
the host dependency.

## D38. Contexts reach a host with one `ssh` per request over a shared connection

**Decision.** A context is `local` or a deployed host, named in
`~/.enclo/contexts.json` with its SSH destination, port, key and, where
needed, the command to run there. The command a request uses is the first
of `--context`, `ENCLO_CONTEXT`, the file's `current`, and `local`, and
`enclo mcp` resolves it once and keeps it for its session. A remote context
sends each HTTP request through a new `ssh -T <destination> enclo
dial-stdio`, and every one of those shares one connection through
OpenSSH's ControlMaster, with its control socket in `~/.enclo/run/ssh/`
and kept for a minute after the last request. `dial-stdio` on the host
copies its standard input and output to this machine's daemon: the system
daemon's `/run/enclo/enclod.sock` when the host has one, else the user's
own, started as a local client would. A client never starts a per-user
daemon beside a system one, and someone who may not open the system socket
is told to join the `enclo` group. A context that does not answer is an
error with what `ssh` said, and nothing falls back to `local`.

**Considered.** One long-lived `ssh` per client carrying many requests,
which needs a multiplexing protocol of our own on top of HTTP/1.1. The
contexts in `~/.enclo/config.toml`, as 05-control-plane-api says, which
does not exist yet; `config.json` validates its keys strictly and holds
settings, not a list of hosts.

**Why.** A request per `ssh` keeps the client's HTTP code the same for a
socket and a host, and HTTP/1.1 closes after one exchange anyway.
ControlMaster makes the per-request cost an SSH channel, not a login. The
first call to a host through a jump host took 1.8 s from this Mac, and
later ones well under that.

**Cost.** Every request starts an `ssh` process. A host that is reached
only through a jump host needs it in `~/.ssh/config`, since a context has
no field for SSH options; the tests used `ENCLO_SSH` with a wrapper. The
control socket's path has to fit the 104 bytes of a Unix socket path on
macOS, which a deep `ENCLO_HOME` can exceed.

**Revisit if.** The per-request cost shows in a harness session, or
contexts need SSH options of their own.

## D39. `enclo deploy` installs the system daemon over the user's own SSH

**Decision.** `enclo deploy <ssh-destination>` does what D26 describes,
built this way. A read-only preflight refuses a host that is not Linux
x86-64, has no `/dev/kvm`, does not run systemd, has glibc older than
2.34, or gives the login neither root nor sudo without a password. The
Linux release, `--artifact` or downloaded for the client's version, is
checked on the client against its signed manifest with the key compiled
into the client, then sent with `cat` over SSH. As root, the host gets the
`enclo` system user and group, the `enclo` user in the group of
`/dev/kvm`, the release in `/opt/enclo/<version>`, `/usr/local/bin/enclo`,
`/var/lib/enclo` as the daemon's home, and `enclod.service`, restarted
on every deploy. The unit runs `enclo daemon --system` as `enclo` with
`KillMode=process`, `Delegate=yes` and `RuntimeDirectory=enclo`, so the
socket is `/run/enclo/enclod.sock`, mode 0660 for the group. The login
user, unless root, and each `--grant` join the group. A key made in
`~/.enclo/keys/<name>` goes into the login user's `authorized_keys` with
`restrict,command="/usr/local/bin/enclo dial-stdio"`. Then `enclo doctor`
runs on the host as `enclo`, the context is saved and made current, and a
sandbox made through it has to print `x86_64`.

A system daemon lets in any peer that can open its socket, never exits
when idle, and refuses `POST /v1/node/exit`. A client on a host whose
`/run/enclo` exists never starts a per-user daemon: it uses the system
socket, or says to join the group when it may not open it, which is also
what it says when it may not even look inside `/run/enclo`.

Until the release carries a pinned `mkfs.erofs`, the install step adds the
distribution's erofs-utils when it is missing, so the host can pull
images. `--remove` stops and removes the unit, the release, the link,
`/run/enclo` and the key line, and `--purge` also the data, the user,
the group and erofs-utils when deploy installed it.

**Considered.** Running the install from the release's own `install.sh`
on the host, which would split the steps between two programs. Shipping
the release through a URL the host downloads, which needs outbound access
on the host and a published release first.

**Why.** One program on the client knows the whole sequence and can say
which step failed. Checking the signature on the client means an artifact
nobody signed never reaches the host. A forced-command key gives the
harness the daemon and nothing else, with no prompt.

**Cost.** Sudo without a password, once. A host behind a jump host needs
it in `~/.ssh/config`. The erofs-utils step needs the host's package
manager to reach its mirror; when it cannot, deploy says so and goes on.
A release built by hand signs with a key of its own, so a client deploys
it only when built to trust that key, which is what `ENCLO_RELEASE_PUBLIC_KEY`
with both halves given to `scripts/release.sh` is for.

## D40. The default root image is Wolfi, built with apko from a pinned package list

**Decision.** The root image a release carries, and that every sandbox
boots unless it names another image, is [Wolfi](https://wolfi.dev) in
place of the Alpine minirootfs. It is still `share/enclo/rootfs.erofs`, and
`wolfi` and `default` name it. `alpine` no longer does: it is Docker Hub's
`alpine`, pulled like any reference, as D37 pulls them. This reverses the
Alpine root image of D29 and D37's "leaving `image` out means the bundled
Alpine".

The image is built from two files. `guest/wolfi.yaml` names the packages,
Wolfi's repository and its signing key, and is the one people edit.
`guest/wolfi.lock` holds every package those names pull in, at an exact
version, for aarch64 and x86-64, and `guest/mkimage.sh lock` writes it with
`apko lock`, along with a hash of `wolfi.yaml` that the build checks.
`guest/mkimage.sh wolfi` runs `apko build-minirootfs` with each locked
package asked for at its exact version, which apko's solver either meets
or refuses, and apko checks each package's signature against Wolfi's key.
The tar it writes goes through `mkimage.sh rootfs` into EROFS with the
settings every root image gets. A release carries the built image, so an
install downloads nothing and needs neither apko nor Wolfi's server.
`share/licenses/wolfi/PACKAGES` lists every package with its version and
licence, read from the image's own package database.

The packages are `wolfi-base`, which is busybox, `apk-tools`, glibc and the
CA certificates, and two groups on top. Networking: `wget`, `curl`,
`iproute2`, `bind-tools` and `netcat-openbsd`, because Wolfi's busybox has
no `wget`, `ip`, `nc` or `nslookup`, which Alpine's had and the end to end
tests use. Development: `git`, `bash`, `coreutils`, `openssh-client`,
`make` and `jq`. That is 87 packages and 57 MiB on aarch64, against 8 MiB
for `wolfi-base` alone and 5.5 MB for Alpine.

**Considered.** Pulling `cgr.dev/chainguard/wolfi-base` as an ordinary
image on first use. It needs no build tooling, but the first sandbox would
wait on a registry, `enclo doctor` could not boot without one, and every
create would resolve the tag over the network. Shipping the pulled image,
pinned by digest. Its eleven layers need D37's flattener at build time,
Chainguard's free registry does not promise to keep old digests, and the
package set would be Chainguard's choice, not ours. Keeping Alpine and
adding Wolfi beside it for new sandboxes, so that sandboxes made on Alpine
keep working. It means two bundled roots and a marker in every sandbox's
metadata, for sandboxes that are cheap to make again.

**Why.** Wolfi uses glibc, so the prebuilt Linux binaries that agents
download from release pages and installers run as they are, where on
Alpine's musl they did not. Its packages follow upstream releases and
security fixes closely, and its repository is the one a sandbox's `apk add`
installs from. apko builds a root filesystem from a list of packages with no
container runtime and no root, on macOS and on Linux, so the list is ours
to choose and review in a diff, and the lock makes a build repeatable until
the lock is changed on purpose. Measured on an M4 Max, a sandbox on the
57 MiB image booted in 196 ms by `enclo doctor`, as it did on Alpine: the
image is read-only, shared and read on demand.

**Cost.** A sandbox boots the root image of the release that runs it, so
one made on Alpine finds Alpine's `/bin` and `/lib` on its disk hiding
Wolfi's, and cannot start `sh`. `enclo pull` still copies its files out,
since the agent reads them itself. Such sandboxes have to be made again.
Building the image needs apko: Homebrew's on macOS, and on Linux the
release binary `scripts/install-apko.sh` installs with a pinned checksum.
It needs Wolfi's repository to still serve the locked versions; when it
stops, the lock has to move forward. The image is about 52 MiB larger than
Alpine's, and the release carries it. The licence duties of D29 now cover
more GPL packages, which `PACKAGES` lists.
The Linux build of the image has not run yet: only macOS arm64 has built
and booted it.

**Revisit if.** Wolfi's repository drops versions faster than releases
move the lock, the image grows enough to matter for the release download,
or a sandbox needs a package set per project, which would make the list a
setting rather than a file in the repository.

## D41. The root image holds the tools agents use, runs commands as `user`, and is downloaded on first use

**Decision.** The default image is no longer small on purpose. On top of
D40's Wolfi base it holds what an agent's work usually needs: Node.js,
Python, Go, Rust, Java with Kotlin, Ruby, PHP, Elixir, .NET, R, C and C++
toolchains, Docker with Compose and BuildKit, Chromium, ffmpeg, git and gh,
and the Claude Code, Codex, OpenCode and Cursor command lines. What Wolfi
does not package is pinned in `guest/extras.lock` by URL and SHA-256, and
files of enclo's own go on top from `guest/rootfs`. Commands run as `user`,
uid 1000, with passwordless sudo and the `docker` group, in `/home/user`,
with the environment `/etc/enclo/env` sets. The image names that user in
`/etc/enclo/user`, so an OCI image, which names none, still runs as root.
Docker starts at every boot from `/etc/enclo/boot`, which the agent runs
in the background.

The image is about 4 GB, so a release carries `rootfs.json` in its place:
the image's SHA-256 and size, and the parts it is published in, which are
the image compressed with zstd, 2.8 GB, cut under GitHub's 2 GiB limit for
an asset. The signed manifest covers the pin. The daemon downloads the
parts the first time a sandbox needs the image, resuming a cut download,
checks every part and the image, and keeps it in `~/.enclo/data/rootfs/` by
its checksum. A boot waits up to 30 seconds for it, then fails with how far
the download is and a retry flag, which the CLI waits through and an agent
can try again on. `enclo image pull default` and `enclo doctor` wait for
all of it. This reverses D29's "nothing is downloaded at install time" for
the root image, and D40's "a release carries the built image".

To run Docker, the agent changed in three ways. It makes every mount
private, because runc's pivot_root refuses a root on a shared mount. It
gives commands a mount namespace whose root is the sandbox's root, instead
of a chroot, because `docker exec` joins a container's namespace and lands
at that namespace's root. And it binds `/var/lib/docker` from the
sandbox's disk past the overlay, because the kernel refuses an overlay
whose upper directory is on another overlay. Docker uses its nftables
firewall, since the guest kernel has no iptables compatibility layer.

**Considered.** A small image with a menu of profiles to install on first
boot: every sandbox would pay the install, and one with no network could
not. Shipping the image in the release: every install and every upgrade
would move 2.8 GB even when the image did not change. Publishing it to a
registry as an OCI artifact: no size limit per blob, but a pull of the
default would need a registry and a token service, and the parts on the
release need neither. Running commands as root, as before: simpler, and
the VM is the boundary either way, but tools such as npm, pip and Claude
Code warn or refuse as root, and an agent's scripts expect a home that is
not `/root`. `DOCKER_RAMDISK`, which skips runc's pivot_root: `docker
exec` then landed in the agent's system image.

**Why.** An agent that has to install a toolchain before its first build
spends minutes and tokens on it in every new sandbox, and one with no
network cannot. Docker is how many projects run their services and tests.
A download on first use costs the same bytes once, where a release that
carries the image costs them at every upgrade. The pin makes the
download as trusted as the release.

**Cost.** The first sandbox waits for a 2.8 GB download, and takes about
4 GB on disk. The image's packages and tools are a larger surface to keep
current: `guest/mkimage.sh lock` and `guest/extras.sh lock` move them, and
each release moves them to whatever was locked. Docker's daemon holds
about 117 MiB of a sandbox's memory while idle. Sandboxes made before this
run their commands as `user` now, and what they kept in `/root` needs
`sudo`. The image carries Claude Code and the Cursor agent, whose licences
are their vendors' own; their terms were checked before a release
published the image. macOS arm64 has built and booted the image, and CI
has built the x86-64 one, which booted under WSL2 on Windows 11 once
erofs-utils 1.9 built it: the 1.7.1 Ubuntu packages writes an image of
this size that the kernel cannot read all of, as `docs/building.md` says.

**Revisit if.** The download is a problem for the people who install enclo,
which would mean layered images that share a base; a vendor's terms rule
out carrying its tool; or Docker's memory matters, which would mean
starting it on first use of its socket.

## D42. libkrun 2 and libkrunfw 6, and the kernel starts the agent

**Decision.** enclo builds against libkrun 2, the object API on libkrun's
main branch, pinned to a commit of 2026-11-30 because 2.0 has no release
yet, and libkrunfw 6.0.0, whose guest kernel is Linux 7.3.6 with TSIv4.
libkrun 2 refuses any other libkrunfw ABI, so the two move together. The
release bundles `libkrun.2.dylib` and `libkrunfw.6.dylib`, or
`libkrun.so.2` and `libkrunfw.so.6`, and `scripts/build-vmm.sh` is the
only supported source of them: Homebrew and the distributions package
libkrun 1, whose API is a different one.

The guest kernel now mounts the system image as its root, from
`root=/dev/vda rootfstype=erofs ro` on its command line, and starts the
agent as PID 1 with `init=/enclo-agent`. libkrun's init is gone from the
boot, and the agent does the little of its work that enclo used: the
pseudo-filesystems, `/dev/fd`, and loopback.

**Considered.** libkrun 2's own init, through `libkrun_init`: it can still
remount a block device as root and exec the agent in place, but it needs a
virtio-fs root of its own with an overlay for its files, and a third
library in the release, for work the agent does in twenty lines. Staying
on libkrun 1.19: it works, but it is the end of that line, and libkrun's
Windows backend, on Windows Hypervisor Platform, is only in 2.

**Why.** libkrun 2 is where the project goes, including Windows hosts,
which enclo wants. A kernel that starts the agent directly is one fewer
program between the VMM and enclo, the same boot on every host, and needs
nothing from libkrun but devices.

**Cost.** A pinned commit of a branch whose API "may change further before
the first stable release", which libkrun's README says, so moving the pin
can mean changing `enclo-vmm`. The build needs the musl Rust target for
libkrun's own init, which enclo does not run. The x86-64 memory range D22
refuses was measured on 1.19.8 and has not been measured again. Sandboxes
made before this boot as they did, since nothing on their disks changes.

**Revisit if.** libkrun 2.0 is released, which means pinning the release;
or its API changes under the pin.

## D43. Windows hosts run natively on the Windows Hypervisor Platform

**Decision.** enclo runs on Windows x86-64 itself, not inside WSL, with the
same programs and the same guest as everywhere else. libkrun 2's Windows
backend runs the VM on the Windows Hypervisor Platform, and the guest
kernel is the very x86-64 kernel Linux hosts boot: libkrunfw publishes no
Windows build, and its Windows kernel config is an older kernel without
the EROFS compression enclo's images use, so `scripts/build-vmm.ps1` takes
the kernel out of libkrunfw's Linux library, checks it by SHA-256, and
wraps it in a `libkrunfw.dll` of its own. The guest images are the Linux
x86-64 release's, and a Windows release is that tree's `share/enclo` with
Windows binaries and its own signed manifest.

What differs is the host's plumbing, and `enclo-sys` holds it, one API
for both:

- Every socket is still AF_UNIX, which Windows has had since 10 1803:
  the daemon's, each sandbox's control socket, the agent's and the
  network link. The daemon hands each connection to tokio as a TCP
  stream over the same socket, after checking that its peer's token is
  this user's. A connection a client only shut for sending is a hang up
  there, since Windows cannot tell the two apart.
- `WSAPoll` stands in for `poll`, `LockFileEx` for `flock`, named Job
  objects for process groups, Ctrl events for the stop signals, and the
  supervisor's process handle for the lifeline pipe.
- A lock cannot be handed down, so the supervisor and its VM process each
  lock a byte of the sandbox's lock file of their own, and the daemon's
  whole-file lock conflicts with either.
- libkrun takes no socket for the network or the console: the VMM dials
  the stack's socket by its path, and the VM process reads the console
  from a pipe of its own and keeps `console.log` itself.
- A detached process is started with `CreateProcessW` and a list of the
  three handles it may inherit, since Windows otherwise hands a child
  every inheritable handle of its parent, an SSH session's or an agent
  harness's pipes among them.
- The VM process confines itself in a Job object that allows one process
  and no access to the desktop. That is all: no Windows mechanism a
  process can apply to itself holds it to its own files without changing
  their ACLs.

libkrun is built with `scripts/libkrun-windows-hangup.patch`, which makes
its Windows poller report a socket's close the way epoll does. Without it
the guest never heard that the supervisor had died.

**Considered.** WSL2: it works today, enclo's Linux release runs there
with nested KVM, but it is a Linux machine the user has to set up and
whose files are a network share away from Windows. Named pipes for the
daemon and the control sockets: what Windows programs usually use, but
every socket here is a stream that std, poll and the agent link already
treat as one, and AF_UNIX keeps one code path. AppContainer for the VM
process: it would hold it to its files, but each of them, and the run
directory, would need an ACL entry for the container first.

**Why.** An agent harness on Windows should get sandboxes the way one on
a Mac does, from one install and with no Linux machine of the user's own
in between.

**Cost.** Windows has no fork, so a socket path must fit in 108 bytes,
which a home under the user's profile does and a deep `ENCLO_HOME` may
not. The home's privacy rests on the profile's ACL, which enclo does not
check. The VM process can still open this user's files and the network.
A patch to libkrun until it is upstream. Booting is tested by hand on
Windows 11, since GitHub's Windows runners have no hypervisor.

**Revisit if.** libkrun takes the hangup fix, or publishes a Windows
libkrunfw with this kernel; or Windows gives a process a way to confine
itself to its files.
