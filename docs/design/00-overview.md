# Overview

## The problem

An agent harness needs somewhere to run the code its model writes. That place
has to be disposable, isolated from the machine that holds your data, and
reachable from wherever the harness runs.

We assume the harness starts on its user's own machine. So the first sandbox
has to run there, after an install command and a setup command, with no
service to run and no token to hold. Later the same person wants the sandboxes
on a machine that has more memory or stays on overnight, and wants to get
there without wiring the harness up again.

Today you get part of that.

Hosted services such as E2B or Modal give you a remote API and strong
isolation. Your code and your prompts run on their hardware.

Local microVM tools such as Microsandbox give you strong isolation on your own
hardware, and their setup is already short. Microsandbox boots a VM as a child
of the calling process and has no server you can host. Its remote backend is
its managed cloud. To run the same sandboxes on the box in your closet you
write the SSH glue yourself.

Self-hosting a hosted service is possible on paper. E2B's stack is open source
and expects Terraform, Nomad, Consul, and a cloud account. That is a platform
team's weekend, repeated every upgrade.

Enclo is the third option made boring, and it starts on the machine you
already have. There is one daemon and one API per host. The first host is your
own machine, where the daemon runs per user, starts when a client needs it and
exits when idle. One command, `enclo deploy`, installs the same daemon on a
Linux machine you own and points your harness at it. The SSH glue is part of
the product.

The goal, in the project owner's words, is to "build a product we can give to
users that has an easy setup they can connect their harness to. By default
spin them up locally, but allowing them to deploy a system on their remote
machines and making their remote machine target it." These documents read the
last clause as the harness on the laptop running its sandboxes on the deployed
host. A harness that runs on the deployed host itself uses the daemon there at
no extra cost. A third machine or a CI job needs a command that enrols a
second client, and none is planned yet. The
[roadmap](08-roadmap.md#open-questions) lists which reading is the main one as
a question for the owner.

## Who it is for

Four people use Enclo, and they want different things.

The **user** runs a harness on their own machine and wants the code it writes
to run somewhere other than their home directory. They operate nothing. They
run an install command and `enclo setup`, open a new harness session, and never
meet a config file, a service, a token or a port. They care that the first
sandbox works and that sandboxes they forget go away.

The **operator** installs and runs it on a host. That role starts at
`enclo deploy`. They care about one command to install, a config file they can
keep in Git, upgrades that do not kill running sandboxes, and metrics that say
when the host is full. In the default case the operator is the user, one
command later.

The **developer** wires a harness to it. They care about an SDK that reads like
the hosted ones, clear errors, and a sandbox that is ready in under a second.

The **agent** uses it through tool calls. It cares about nothing, which is the
point. It will leak sandboxes, retry on timeouts, and paste secrets into shell
commands. The design assumes that behavior.

## Goals

1. **Local by default, remote by one command.** One HTTP and JSON API under
   `/v1` serves both. Locally a per-user daemon serves it on a Unix socket in
   `~/.enclo`. Any client starts that daemon on demand and it exits when idle,
   so there is no service, token, certificate or TCP port. File permissions
   and the peer user ID decide who may call it. `enclo deploy
   <ssh-destination>` installs the release as a systemd service on a Linux
   host with KVM and makes that host the current context. The client then
   reaches the remote daemon's Unix socket through SSH. Bearer tokens and TLS
   come later, as an opt-in listener for clients that cannot use SSH.
2. **One harness configuration.** The harness always runs the stdio command
   `enclo mcp`, which `enclo setup` registers through the harness's own
   command. That entry holds no address, certificate or token. A context
   decides where sandboxes run, so moving them to another machine never means
   editing the harness.
3. **Hardware isolation.** Every sandbox is a hardware-virtualized guest with
   its own kernel, under KVM on Linux and Hypervisor.framework on Apple
   Silicon. macOS on Apple Silicon is a shipped target and the platform of
   milestone 1. Linux x86-64 with KVM is the deploy target and arrives in
   milestone 2. Linux arm64 is not a deploy target. It has booted a guest
   only in a VM under nested virtualization on Apple Silicon, and a
   bare-metal run is still owed.
4. **Operable by one person.** Locally there is nothing to operate. A deployed
   host is installed by `enclo deploy`, configured with files, upgraded in
   place, and watched through Prometheus metrics. A container image with a
   docker compose file is a later deploy path and is not built now. D26 in the
   [decision log](09-decisions.md) records what it buys, what it costs and
   what is untested.
5. **Network policy that holds.** Private networks are unreachable unless the
   operator allows them. Locally the operator is the user's own config file.
   Domain allow-lists exist and state their limits.
6. **No root for the daemon.** It needs a directory and access to the
   hypervisor, which on Linux is `/dev/kvm`. Local use needs no root at all. A
   deploy needs root once, for the service user, the systemd unit and the
   `kvm` group, and the daemon it installs runs unprivileged.
7. **Small dependencies.** SQLite for state. No cluster manager. A release
   carries its own builds of the VMM and the guest kernel library, so an
   install pulls in no other package.

## Non-goals for 1.0

- Scheduling across many hosts. The schema leaves room for it.
- Live fork and memory snapshots. The VMM has no snapshot API in its 1.19
  release, and carrying a VMM fork is a cost we refuse for now.
- GPU passthrough.
- Windows or macOS guests.
- Running as a public cloud for strangers. Operators are trusted.
- Replacing CI systems or container orchestrators.
- Confining the harness. Enclo protects the machine from code in a sandbox.
  The harness is the client. Locally, any process that runs as the user and
  can open the daemon's socket has full control of that user's sandboxes.

Two things are missing from milestones 1 and 2 on purpose and arrive later.

- Host mounts. A user will expect their project directory to appear in the
  sandbox, and it does not. Files go in and out as tar through the files API.
  D31 in the decision log says why.
- Tokens, roles, TLS and the TCP listener. They arrive in milestone 3 as
  `enclo remote expose`, an opt-in way to reach a host for clients that cannot
  use SSH.

## Design principles

**The VM is the boundary.** Everything inside the guest is hostile, including
our own agent. The host validates every message from the guest and trusts none
of them.

**Policy lives on the host.** The guest never enforces a rule that protects the
host or the network. If the guest is compromised, the policy still applies.

**A crashed daemon is a non-event.** Each sandbox has its own pair of shim
processes, a supervisor and a VM process. The daemon can restart, upgrade, or
die, and the sandboxes keep running. Locally no service manager restarts it.
The next client call starts a new one, which adopts what is running.

**Local and deployed are the same system.** The same daemon serves the same
API in both places, and the harness runs the same command. A context, which
is a named place sandboxes run, picks between them. `enclo mcp` resolves it
once at start, so a running session never changes machine under the model.

**Agents leak.** Every sandbox has a time to live and an idle timeout. Quotas
apply per project. Cleanup needs no client cooperation. A sandbox outlives the
harness session that made it, and the timers remove it, not the session's end.

**Say what is not protected.** Each security feature in these documents names
the attack it stops and the attack it does not. The largest one belongs on
this page. On macOS none of seccomp, Landlock, cgroups or the fence exists, so
nothing confines the process that runs the VM. Milestone 1 opens with a
time-boxed spike that boots the VMM under a deny-default Seatbelt profile.
Its first run passed on one Mac, and no profile is built into the shim yet.
Seatbelt is an unsupported private interface that an OS update can break.
Until a profile ships, a guest escape on macOS lands in the user's account.
The [security document](07-security.md) has the detail.

## Prior art

| Project | What we take from it | Where Enclo differs |
| --- | --- | --- |
| Microsandbox | The same VMM, OCI images, a userspace network stack, secrets that stay on the host | Sandboxes belong to a daemon and outlive the harness. The same daemon deploys to a machine you own, and the harness configuration does not change |
| E2B | The SDK shape developers already know | One daemon and SQLite instead of Nomad and Consul |
| Firecracker | The jailer idea of sandboxing the VMM itself | Our VMM gives us virtio-fs, macOS, and a library API |
| Kata Containers | A guest agent that speaks a versioned protocol | No Kubernetes, no CRI |
| containerd | One shim per workload that outlives the daemon | Shims run VMs, not containers, and each is two processes |

Microsandbox already ships the local half of this. It installs from Homebrew,
runs no daemon, has an MCP server, and is built on the same VMM. A sandbox
there lives as a child of the calling process, on one machine. It is further
along than this document.

Enclo sets out to add three things. Sandboxes outlive the harness that made
them. Private networks are denied by default, and the host enforces that
outside the guest. The same harness configuration moves to a machine you own
with one command. The first two arrive in milestone 1 and the third in
milestone 2, so until then the comparison favors Microsandbox.

None of the three is built as designed. What exists is milestone 0 and an
interim `enclo` command with an MCP server and `enclo setup`. It has no
daemon. Since D34 a sandbox's VM stays up between commands, with a
supervisor process of its own, and shuts down after 15 minutes with no
command running. Its disk outlives the harness session. It refuses private networks with
milestone 0's fixed list of ranges. The
[roadmap](08-roadmap.md#the-interim-command) says what it does and what it
lacks.

## Why this VMM

Enclo's VMM is one you link as a library. It boots in tens of milliseconds,
runs on Linux with KVM and on Apple Silicon with Hypervisor.framework, and
ships its guest kernel as a shared library, the guest kernel library. Podman
and Microsandbox already depend on it.

Its README is direct about the security model. The guest and the VMM share one
security context, and the host must isolate the VMM process with its own
mechanisms. Enclo takes that literally. The
[runtime document](02-sandbox-runtime.md) describes the two processes behind
each sandbox and how the host confines them. On a deployed Linux host it has
seccomp, Landlock and cgroups for that. On macOS it has none of them, as the
principles above say.

A release bundles the project's own builds of the VMM and the guest kernel
library, and the shim finds them by a path relative to itself. D29 in the
[decision log](09-decisions.md) records why.

The alternative was Firecracker. It has a stronger track record and a snapshot
API. It has no macOS support, no virtio-fs, and it wants a tap device per VM,
which means root or a privileged helper. Cloud Hypervisor has similar
trade-offs. The decision log records the choice in D1.

## Documents

| Document | Question it answers |
| --- | --- |
| [Architecture](01-architecture.md) | What are the parts and how do they talk? |
| [Sandbox runtime](02-sandbox-runtime.md) | How does one sandbox boot, run, and stop? |
| [Storage](03-storage.md) | Where do images, disks, and snapshots live? |
| [Networking](04-networking.md) | What can a sandbox reach, and who decides? |
| [Control plane and API](05-control-plane-api.md) | What does a client see? |
| [Operations](06-operations.md) | How do you install, deploy, upgrade, and watch it? |
| [Security](07-security.md) | What is the threat model and what is left open? |
| [Roadmap](08-roadmap.md) | What gets built in what order? |
| [Decision log](09-decisions.md) | Why this and not that? |
