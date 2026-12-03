# Roadmap

Seven milestones lead to 1.0. Each has an exit test that someone outside the
project could run. No dates. The order matters more than the calendar, and the
first milestone can change everything after it.

The order follows the product goal, in the owner's words: "build a product we
can give to users that has an easy setup they can connect their harness to. By
default spin them up locally, but allowing them to deploy a system on their
remote machines and making their remote machine target it." Local is the
default, so milestone 1 is local. Deploy is milestone 2.

| Milestone | What it delivers | Platform |
| --- | --- | --- |
| 0 | The boot path, proven. Done | macOS arm64, Linux x86-64 |
| 1 | Local sandboxes from a release | macOS arm64 |
| 2 | `enclo deploy` to a Linux host over SSH, contexts, the Linux release and Linux confinement | Adds Linux x86-64 |
| 3 | What makes it manageable: projects, tokens, metrics, `enclo remote expose` | Both |
| 4 | Network policy that holds | Both |
| 5 | State that lasts | Both |
| 6 | 1.0 | Adds Linux arm64 at full test level |

One thing exists that is not in this table. An interim `enclo` command lets
a harness use sandboxes today, without a daemon. It is not a milestone, and
[the interim command](#the-interim-command) describes it.

## Milestone 0: prove the boot path

The design rests on a few assumptions about the VMM library that nobody has
tested in this shape. Test them before writing a daemon.

Build a throwaway `enclo-shim` that boots one VM from three block devices with
the agent as init, and an agent that answers one exec over vsock.

Questions it must answer:

- Does the VMM's root disk call boot a block device root with our init, or
  does the VMM's own init get in the way?
- Does the stock kernel in the guest kernel library include EROFS, overlayfs,
  and ext4? If not, how much work is our own build?
- Does virtio-net over a socket pair into smoltcp carry real traffic at a
  usable speed?
- How long from process start to the agent's hello, on bare metal and nested?
- Does the same code boot on Apple Silicon?
- Which system calls does a running VMM need? That list becomes the seccomp
  filter.

**Exit test.** `enclo-shim run ./spec.json` boots Alpine from an EROFS image
with a writable overlay, runs `uname -a` through the agent, fetches a public
URL, and exits cleanly, on Linux x86-64 and on macOS arm64.

If the answers are bad, the fallback is in the [decision log](09-decisions.md):
a different VMM behind the same `enclo-vmm` trait.

### Status

The exit test passes on macOS arm64 and on Linux x86-64, both on bare metal.
It also passes on Linux arm64, so far only in a VM under nested
virtualization on Apple Silicon. `make m0` runs it from a clean checkout, and
[Building from source](../building.md) lists the prerequisites for each.
Nothing found threatens the design, and the fallback VMM is not needed.
Milestone 0 is no longer the only code that runs.
[The interim command](#the-interim-command) says what was added.

Two bare-metal machines produced the numbers in the table below, both with
the VMM's 1.19 release and a guest kernel from the Linux 6.12 series, in a
release build. `scripts/m0-bench.py` reproduces every one of them.

- **macOS arm64.** An Apple M4 Max with macOS 26, the VMM at 1.19.4 and the
  guest kernel library at 5.5.0, whose guest kernel is Linux 6.12.91. An M1
  Max with macOS 27.0.1 and Homebrew's builds of the VMM at 1.19.8 and the
  guest kernel library at 5.6.4 passes the exit test too.
- **Linux x86-64.** A Xeon E3-1245 v5 from 2015, bare metal, Debian 13 with a
  6.17 kernel, the VMM at 1.19.8 built from source, the guest kernel library
  at 5.6.4 and `erofs-utils` 1.8.6. Twenty more boots on 27 November 2026
  gave a median of 176.0 ms and 181.6 ms at the 90th percentile, which
  repeats the figure in the table.

A third host, a Linux arm64 VM under nested virtualization on Apple Silicon,
ran the exit test and the boot benchmark. Its boot time is a nested one, so
it has a row of its own in the table and a section of its own,
[the Linux arm64 run](#the-linux-arm64-run).

| Question | Answer | Detail |
| --- | --- | --- |
| Does the VMM's root disk call boot a block root with our init? | Yes, on both. The VMM's own init still runs first, then execs ours as PID 1 | [Sandbox runtime](02-sandbox-runtime.md#boot-path) |
| Does the stock kernel in the guest kernel library have EROFS, overlayfs, ext4? | Yes, all three built in, seen in running arm64 and x86-64 guests. No kernel build needed. EROFS has LZ4 only and needs 4 KiB blocks. The x86-64 kernel lacks squashfs and ext4 ACLs | [Storage](03-storage.md#what-the-guest-kernel-supports) |
| Does virtio-net over a socket pair into smoltcp carry real traffic? | Yes. On macOS, 1.4 GB/s each way to a server on the host, and about three quarters of the host's own rate on a 395 MB download over the internet. 350 MB/s down and 260 MB/s up on the older Linux machine, with the kernel's stock limit on socket buffers | [Networking](04-networking.md#measured) |
| How long from process start to the agent's hello? | 91 ms median on the M4 Max, 101 ms at the 90th percentile. 176 ms median on the Xeon, 183 ms at the 90th percentile. 50 boots each, both on bare metal | [Sandbox runtime](02-sandbox-runtime.md#boot-time-budget) |
| And under nested virtualization? | One kind is measured. On a Linux arm64 VM run by Virtualization.framework on an Apple M4 Max, 1392.8 ms median and 1414.2 ms at the 90th percentile, over 20 boots. That is about fifteen times the 91 ms the same machine takes natively. KVM inside KVM on x86-64 is not measured | [The Linux arm64 run](#the-linux-arm64-run) |
| Does the same code boot on Apple Silicon? | Yes, once the binary is signed with the hypervisor entitlement | [Operations](06-operations.md#macos-on-apple-silicon) |
| Which system calls does a running VMM need? | 52 from the point where a filter can go on, and 31 of those once the guest is up | [Security](07-security.md#shim-confinement) |

Three things came out differently from what these documents assumed. Each is
recorded in the [decision log](09-decisions.md), entries D13 to D20.

- The shim's exit status carries no information. The VMM ends the process
  with status 0 when the guest stops, including when the guest died during
  boot.
- The VMM's call that returns a shutdown event descriptor only exists on its
  macOS arm64 builds. A clean stop goes through the agent on every platform.
- A destination the policy refuses by address can be refused at the SYN, so
  the guest sees a connection refused, not one that opens and then resets.

### The Linux run

The code that passed on macOS booted on Linux x86-64 after one change. The
rest of what the run found is about failures that were hard to read. Entries
D21 to D23 in the decision log have the reasoning.

- **Finding the guest kernel library.** The VMM opens the guest kernel
  library by name while it runs. On macOS a runtime search path on the shim
  covers that. On Linux the same linker flag writes a kind of path the loader
  does not use for a library that another library opens, so the boot failed
  with "Couldn't find or load libkrunfw.so.5". The shim now asks for the
  older kind of path on Linux.
- **A memory size that does not boot.** On x86-64, a guest with 3290 to 3328
  MiB of memory restarts before it prints anything, because the VMM places
  the last of that memory over its devices. `enclo-vmm` refuses the range.
- **No KVM.** The VMM aborts the process when it cannot open `/dev/kvm`. The
  shim opens the device first and reports the error.
- **Eleven devices.** This one was read in the VMM's source while preparing
  the run, not hit. An x86-64 guest has eleven interrupt lines for virtio
  devices and a sandbox with a network uses nine. That leaves two for volumes
  and host mounts. arm64 has 128. [Storage](03-storage.md#volumes) says what
  this means for volumes.

`scripts/remote-run.sh` did the run. It copies the working tree to another
machine over SSH, runs a command there, and brings the reports back, so a
second architecture is one command away from the machine the code is written
on. `scripts/install-libkrun.sh` installs the VMM where no package exists.

### The Linux arm64 run

A Linux arm64 host booted a guest for the first time on 27 November 2026,
and it was not a bare-metal host. It was an Ubuntu 24.04.4 VM with a 6.8
kernel, 4 vCPUs and 8 GB, run by Apple's Virtualization.framework with
nested virtualization on an Apple M4 Max under macOS 27.2.1. `/dev/kvm`
exists in that VM. It had the VMM at 1.19.8 built by
`scripts/install-libkrun.sh`, the published aarch64 binary of the guest
kernel library at 5.6.4, and Ubuntu's `erofs-utils` 1.7.1. `make m0` passed
the exit test and `make test` passed its 49 tests. The shim carries
`DT_RPATH` to the library directory there, as it does on x86-64. No
bare-metal Linux arm64 machine has run any of this.

`scripts/m0-bench.py boot --runs 20`, on that VM with nothing else running,
gave the first boot time under nested virtualization. From the start of the
VM process, the agent's hello came after a median of 1392.8 ms, with
1414.2 ms at the 90th percentile, and the guest was ready after a median of
1486.7 ms. [Sandbox runtime](02-sandbox-runtime.md#boot-time-budget) has
the steps.

That is about 1.4 seconds against a target of 150 ms. The same M4 Max boots
the same guest natively through Hypervisor.framework in 91 ms, so nesting
cost about fifteen times there. The figure covers one kind of nesting, a KVM
guest inside a Virtualization.framework VM on Apple Silicon. KVM inside KVM
on x86-64, which is what a rented x86 server gives, is not measured, and
this figure does not predict it. It does show that a nested host can miss
the 150 ms target by more than a second. A user who deploys to a virtual
machine cannot count on the bare-metal figures until their kind of nesting
has been measured.

On the same day the project was built and run on six distributions, all on
Linux arm64 and all inside that VM. Ubuntu 24.04 is the VM itself. The other
five each ran in their own container, started by nerdctl as root with
`--device /dev/kvm`. All six passed the exit test and the 49 tests. The
table says nothing about x86-64, where Debian 13 is the only distribution
that has run, and nothing about bare metal.

| Distribution | glibc | `erofs-utils` | VMM and guest kernel library | What it took beyond the building guide's steps |
| --- | --- | --- | --- | --- |
| Fedora 43 | 2.42 | 1.9.4 | Fedora's packages, 1.19.8 and 5.6.2 | Nothing. `dnf install libkrun-devel erofs-utils e2fsprogs gcc make curl` was enough, with no `install-libkrun.sh` and no `LIBKRUN_LIB_DIR`. Fedora's build of the VMM has the block and network device functions. The install pulls about 130 packages, 633 MiB on a minimal system, because Fedora builds the VMM with GPU and sound support |
| Debian 13 | 2.41 | 1.8.6 | `install-libkrun.sh`, 1.19.8 and 5.6.4 | Nothing. The Rust target is `aarch64-unknown-linux-musl`, which the building guide's target line picks from `uname -m` |
| Ubuntu 24.04, the VM itself | 2.39 | 1.7.1 | `install-libkrun.sh`, 1.19.8 and 5.6.4 | Nothing. The same Rust target, and the building guide's apt line worked as written |
| openSUSE Tumbleweed | 2.44 | 1.9.4 | openSUSE's packages, 1.19.7 and 5.5.0 | `zypper install libkrun-devel erofs-utils e2fsprogs gcc make curl`. openSUSE installs `mkfs.erofs` in `/usr/sbin` and keeps that off a regular user's `PATH`, so `guest/build.sh` looks there and in `/sbin` too. That lookup was checked as a non-root user |
| Debian 12 | 2.36 | 1.5 packaged, which is too old. 1.8.6 built from source | `install-libkrun.sh`, 1.19.8 and 5.6.4 | `erofs-utils` built from source. bookworm-backports has no newer package and the Debian 13 package does not install. The rest works with Debian 12's gcc 12.2 and libclang 14 |
| Ubuntu 22.04 | 2.35 | 1.4 packaged, which is too old. 1.8.6 and 1.9.4 built from source | `install-libkrun.sh`, 1.19.8 and 5.6.4 | `erofs-utils` built from source. The rest works with gcc 11.4 and libclang 14 |

A source build of `erofs-utils` needs zlib. Without it `mkfs.erofs` builds
and then cannot read a `.tar.gz`, and `guest/build.sh` refuses such a binary
and says why.

The five containers booted while other builds ran in the same VM, so their
boot times do not compare with each other or with the figure above. Medians
of ten boots ranged from 1.30 to 1.62 s.

Those five are also the first guests booted from inside a container. A guest
boots there when the container is started with the KVM device and the
process is root. Inside the containers the device's group ID was 994 with no
group name, so the building guide's step of joining the `kvm` group does not
carry over to a container as written. Nobody tested a non-root user against
that, with one exception. On Fedora the package install changed `/dev/kvm`
inside the container to mode 0666, through Fedora's udev and tmpfiles rules,
and an unprivileged user with no extra groups then booted the guest.
Per-sandbox cgroups inside a container are still untested.

Not tested:

- Bare-metal Linux arm64.
- x86-64 on any distribution other than Debian 13.
- KVM nested inside KVM on x86-64, and any rented server.
- A non-root user on most distributions, and inside a container on all but
  Fedora.
- `scripts/install-libkrun.sh` on Fedora and openSUSE, where the
  distribution's packages were used.
- Intel Macs, which are not supported: the VMM on macOS runs on Apple
  Silicon only.
- Windows on arm64, and Windows x86-64 on bare metal or under anything but
  the one machine below. Native Windows x86-64, D43, ran on one Windows 11
  Pro machine with the Windows Hypervisor Platform: `enclo doctor` passed,
  a sandbox booted in under a second and ran commands, pushed, pulled and
  stopped, and the MCP server answered a harness on stdio. It has not had
  a release yet.

### Still owed

1. A boot time for KVM inside KVM on x86-64. Measured on 1 December 2026
   on one host, a Proxmox VM on a Xeon E3-1245 v5: hello at a median of
   767.7 ms against 176 ms on the same processor without nesting.
   [Sandbox runtime](02-sandbox-runtime.md#boot-time-budget) has the
   table. A rented server from a provider is still not measured.
2. A guest booted on a bare-metal Linux arm64 host. Every Linux arm64 boot
   so far ran in a VM under nested virtualization.
3. The network benchmark on a Linux host with larger socket buffers, to
   compare like with like. See [Networking](04-networking.md#measured).

[Milestone 2](#milestone-2-deploy) takes the first two, because deploy
installs on rented machines, many of them virtual. Linux arm64 is not a
deploy target. Whether a guest booted in a VM under nested virtualization is
enough to make it one is the owner's call, listed under
[awaiting the owner](#awaiting-the-owner). Until the owner decides, the
bare-metal run is what is owed.

Every boot time and throughput figure above was measured with the network
stack inside the process that runs the VM. The two-process shim was measured
again on 1 December 2026 against the last commit before the split: about
6 ms more to hello on an M1 Max, the same throughput, and no difference
beyond run-to-run noise under KVM inside KVM on x86-64.
[Sandbox runtime](02-sandbox-runtime.md#boot-time-budget) and
[Networking](04-networking.md#measured) have the figures.

### The interim command

Since 27 November 2026 the repository holds more than milestone 0. It has
an `enclo` command, in `crates/enclo-cli`, that an agent harness can use.
It is not milestone 1. D32 in the [decision log](09-decisions.md) records
why it was built first. Since 1 December 2026 the per-user daemon of
milestone 1 stands behind it, D35, and [The daemon](#the-daemon) below says
what that changed. The rest of this section describes the command as it
was before.

A sandbox is a private disk under `~/.enclo`. Since version 0.2.0, D34 in
the decision log, its first command boots a microVM on that disk and the VM
stays up, with a supervisor process beside it, until it is stopped or has
had no command for 15 minutes. Files and packages always persist, and
processes persist while the sandbox is up. Version 0.1.0 booted a VM for
every command and kept no process.

What it does:

- `enclo setup` registers the MCP server with Claude Code and Codex through
  each harness's own command. `enclo mcp` is that server, on stdio, with
  nine tools: run, create, write_file, read_file, push, list, remove, stop
  and shutdown.
- `enclo new`, `exec`, `run`, `push`, `pull`, `kill`, `stop`, `ls`, `rm`,
  `prune`, `config` and `doctor` work from a terminal, each with `--json`.
- Several commands run in one sandbox at once. A sandbox can have a name,
  can be copied while it runs, and new harness sessions can start from a
  configured base.
- The guest is Alpine Linux 3.24.4, by default with 2 vCPUs, 2048 MiB of
  memory and a 64 GiB sparse disk. A fresh sandbox takes about 5.5 MB on
  the host.
- The network is milestone 0's `public` mode, or no network device.
- A cold command costs about 0.25 s on Apple silicon with the boot, and a
  warm one about 5 ms.

What it does not do:

- There is no admission control: each running sandbox holds its memory
  until it idles out.
- The guest is Alpine only, no host directory is shared with it, and Docker
  does not run inside it.
- On Linux the install is `make install` from source. On an Apple Silicon
  Mac it is a Homebrew cask, which D33 describes. That cask is not the
  release of milestone 1: it bundles no VMM library and no CI builds it.
- It has no daemon, API, context, deploy or confinement of the VM process.
  The two-process shim of D28 is built, as a supervisor per sandbox.
  Milestones 1 and 2 still build the rest.

Version 0.2.0 was checked on 28 November 2026 on the same M1 Max: the unit
tests pass, and `make e2e` passes the serve smoke test, 372 CLI checks and
178 MCP checks on real VMs, leaving no process behind. Its Linux host code
is compiled and linted and has not run, and no harness session has used
it yet. D34 lists what else was not tried.

The runs below are of version 0.1.0.

It was verified by hand on 27 November 2026, on one Apple M1 Max with macOS
27.0.1:

- `make test` passes its 245 unit tests, `make m0` passes, and `make e2e`
  passes 339 checks across `scripts/e2e-cli.sh` and `scripts/e2e-mcp.py`,
  which boot real VMs. One of those checks is a command that outlasts the
  server's 45 second wait and is collected by its exec ID.
- After `make install` into a fresh directory, `enclo doctor` printed three
  ok lines. Its boot check reported a sandbox that booted in 140 ms and ran
  a command, 212 ms in all.
- A real Claude Code session, version 2.1.332, was asked to install git and
  python3 in a sandbox, clone a public repository, run its unit tests, and
  write and read back a file holding quotes and a dollar sign. It did all of
  it through the tools in 9 turns and 41 seconds. A real Codex CLI session,
  version 0.172.0, did the same task with the same results.
- Both of those sessions got the server on the harness's command line, not
  from `enclo setup`. Setup ran against the real `claude` and `codex`
  commands with their configuration directories pointed at temporary ones.
  The entry appeared in each harness's list and was gone after
  `enclo setup --remove`. A second Claude Code session then used the server
  as setup had registered it. The matching Codex session could not sign in
  from a temporary directory, so for Codex the registered entry and a
  working session were checked separately. Setup has not been run against
  anyone's real configuration.
- `codex exec`, the non-interactive mode, refused the tools until they were
  pre-approved with `default_tools_approval_mode = "approve"` in Codex's
  configuration. An interactive Codex session was not tried.

The Homebrew install of D33 was verified on 28 November 2026. With the code
of release 0.1.0, `make test` passes 247 unit tests and `make e2e` passes
the same 339 checks. `brew install nsttt/enclo/enclo` from the public tap
was run on that M1 Max and on an M4 Max with macOS 27.2.1 that had never
built the project. On both, `enclo doctor` printed three ok lines and
`enclo run` installed a package from the network in a sandbox. On the M1
Max the installed command also answered MCP tool calls and registered
itself as `/opt/homebrew/bin/enclo` with `claude` and `codex` pointed at
temporary configuration directories. No harness session has used the
Homebrew install, and it was uninstalled from both Macs afterwards.

Every run above was on macOS arm64. On Linux the command ran in one place,
an Ubuntu 24.04 arm64 VM under nested virtualization on Apple Silicon, the
same kind of host as the Linux arm64 run of milestone 0. There the unit
tests and `make m0` pass, and `make e2e` passes 329 checks, ten fewer
because the full-volume checks need macOS. No harness session ran there, and
Linux x86-64 has not run the command.

That VM showed one cost that bare metal does not. A sandbox with the default
2048 MiB took about 15 seconds to boot there, against 1.7 seconds at 1024
MiB and 0.2 seconds on the Mac. Kernel start to agent took 842 ms at 1024
MiB, 7,289 at 1280, 9,583 at 1536, 10,516 at 2048 and 15,889 at 3072. The
cause is not known. `enclo doctor` notes a slow boot, and the environment
variable `ENCLO_MEMORY_MIB` sets the default size. The shim gives a guest 30
seconds to boot, and one boot in that VM went past it, so a command there
can fail on a slow moment of the host. A user who deploys to a rented
virtual machine should expect this until it is measured on one.

The harness task is the one in milestone 1's exit test, and passing
it here does not pass that test. Nothing came from a release, setup did not
connect the harness, and the Claude Code session was over in 41 seconds,
where that test needs a suite that runs past 60.

### The daemon

On 1 December 2026 the daemon and clients items of milestone 1 were built
for macOS arm64, D35 in the decision log. `enclo daemon` is the per-user
daemon: started on demand under a lock, idle exit, the peer's user ID
checked, `state.db` with its migrations, the reconciler with adoption of
running supervisors and `host_restarted`, admission against capacity
computed at start, a time to live the supervisor enforces with no daemon
running, and the handoff from an older daemon to a newer client. The CLI
and `enclo mcp` are its clients, and `enclo status`, `enclo node` and
`enclo uninstall` exist. The sandboxes are those of the interim command.
Images, network policies, the release, contexts and every Linux item are
still to come. [What is built](05-control-plane-api.md#what-is-built) lists
how the API differs from its design.

## Milestone 1: local, from a release

The first thing built is the first thing a user touches. A person installs a
release on an Apple Silicon Mac, runs `enclo setup`, and their harness has
sandboxes. This milestone is macOS arm64 only. Everything Linux waits for
milestone 2, where deploy needs it anyway.

It is the biggest item on this page. It holds a rewrite of the shim, a daemon
that starts and stops by itself, the image builder, the clients,
`enclo setup`, and release engineering for a platform that milestone 0 only
ran from a checkout. Tokens, WebSocket streams, CIDR rules and all Linux
confinement wait for later milestones so that it grows no further. The
[risks](#risks) table says what is done about its size.

### Before the daemon

Three things are settled first, each with a time limit, because the rest of
the milestone depends on the answers.

1. **The Seatbelt spike.** Boot the VMM's 1.19 release in the VM process
   under a deny-default Seatbelt profile, with the network end held by the
   parent, and record every denial. Done on macOS 27.0.1, twice. The first
   run used `sandbox-exec` and the milestone 0 shim. The second used a
   profile the shim applies to itself after it loads the VMM and before the
   VM exists, with the two-process shim, where the VM process holds no IP
   socket. The guest booted and worked, and the system logged no denial.
   The
   [security document](07-security.md#the-second-run-the-profile-the-shim-applies-itself)
   has both runs and their limits, and `scripts/seatbelt-spike.sh` repeats
   the second. The profile ships, and a sandbox does not boot when it fails
   to apply. One part is still owed: macOS 26, which no Mac available to
   the project runs. Seatbelt is an unsupported private interface that an
   OS update can break.
2. **OCI flattening.** The first of the [open questions](#open-questions) is
   on the path of the user's second command, because `enclo setup` pulls and
   flattens the default image. Milestone 0 built one layer with no whiteouts.
   Run `mkfs.erofs` in tar mode against the exact default image and check
   several layers, whiteouts, hard links, extended attributes, ACLs and
   layers compressed with zstd. Do it for the arm64 manifest, which a Mac
   boots, and for the x86-64 one, which milestone 2 boots and whose guest
   kernel has no ext4 ACLs.
3. **A release on a second Mac.** Milestone 0 only ran binaries built and
   signed on the machine that ran them. Build the shim in CI with an ad-hoc
   signature and the hypervisor entitlement, bundle the VMM and the guest
   kernel library with their install names changed and their signatures
   redone, and boot a guest on a Mac that has never built the project. Other
   projects built on the VMM ship binaries signed this way. The cask release
   of D33, signed ad hoc by hand and with no bundled libraries, ran on a
   second Mac. The CI build with bundled libraries has not been tried.

### The work

In the order it gets built. After the second item, `enclo run` boots the
bundled Alpine image from a source checkout.
[The interim command](#the-interim-command) already approximates the
sandboxes, exec and files, and clients items without a daemon, and it
touches none of the shim rewrite, the daemon, images, the network item or
the release.

- **The shim, as two processes.** A supervisor owns the network stack, the
  policy, DNS, secrets, the control socket and the agent socket. A VM process
  holds the VMM and nothing else. This inverts milestone 0, where the `vm`
  process holds the stack and `run` only starts it, so it is a rewrite of the
  shim. The supervisor enforces the hard time to live itself, drains the
  console log through a pipe with a size cap, and outlives the VMM's `_exit`
  to report how the guest ended. On macOS the split contains nothing unless
  the Seatbelt profile ships. Boot time and throughput are measured again.
  D28 in the [decision log](09-decisions.md).
- **The daemon, per user and on demand.** `enclo daemon` with SQLite, the
  reconciler, and shim adoption, on a Unix socket in `~/.enclo`. Any client
  starts it under a lock when the socket does not answer, and it exits when
  idle. Authorization is file permissions plus the peer's user ID. There is
  no service, token, certificate or TCP port, and one implicit project. A
  reboot leaves rows with no shim, and they become `failed` with reason
  `host_restarted`. Time to live counts wall time across sleep, and the agent
  sets the guest clock again when the host wakes. Capacity is computed from
  the machine at start. A client that finds an older daemon asks it to exit
  and starts its own version, which adopts the running sandboxes. D24.
- **Sandboxes.** Create, list, stop, start, remove. Time to live and idle
  timeout. One fixed writable-disk size, with other sizes refused, because
  the release ships one template and no `mke2fs`.
- **Exec and files.** `run`, and exec as a resource whose output a client
  reads by offset over plain HTTP. The files API, with tar in and out. No
  host mounts, per D31.
- **Images.** OCI pull and EROFS build with the cache, using the bundled
  `mkfs.erofs`. `enclo image ls` and `enclo image rm`, because the garbage
  collector is milestone 5 and a laptop's disk fills. Guests on a Mac are
  arm64, so an image with no arm64 manifest fails with an error that says
  so.
- **Network.** Policies `none`, `public`, and `open`, the floor, and the DNS
  gateway with rebinding protection. The floor's host entry is computed at
  each dial from the current interfaces and covers on-link subnets, because
  a laptop changes networks under a running sandbox. The stack dials IPv4
  only. When the fixed public DNS upstreams cannot be reached, the gateway
  falls back to the system resolvers with the rebinding filter still
  applied, and doctor says which resolver is in use. `open` exists only when
  the config file enables it, and the MCP server cannot choose it.
- **The clients.** One `enclo` binary holds the CLI, the daemon and the MCP
  server. `enclo-shim` stays a separate binary. `enclo mcp` speaks stdio,
  holds no address and no secret, and answers `initialize` and `tools/list`
  without touching the daemon. Its `run` tool returns an exec ID with the
  output so far after a bounded wait, and accepts that ID to continue.
  `enclo setup` runs the doctor checks, pulls the default image, and
  registers `enclo mcp` through each harness's own command. `enclo doctor`
  holds the checks setup needs and no more. `enclo status`, `enclo node` and
  `enclo uninstall`. D30.
- **The release.** A self-contained tree for macOS arm64: `enclo`,
  `enclo-shim`, the project's own builds of the VMM and the guest kernel
  library, the system image, a small Alpine root image for doctor and smoke
  tests, a pinned `mkfs.erofs`, and a writable-disk template. The shim finds
  its libraries by a path relative to itself. There is no upstream macOS
  binary of the guest kernel library, so release CI builds a Linux kernel.
  The CLI checks a release against a signed checksum manifest, with the
  public key compiled in. The Homebrew formula installs under its own
  `libexec`, because Homebrew's formula for the VMM owns the same file names
  in its `lib` directory. On first use the versioned shim, libraries and
  system image are copied to `~/.enclo/dist/<version>/`, so a later
  `brew upgrade` cannot remove files a running sandbox pinned. A one-page
  quickstart. D29, and [Operations](06-operations.md#install).

Not in this milestone: tokens, roles, TLS and the TCP listener, which arrive
in milestone 3. Linux in every form, contexts other than `local`, WebSocket
attach, PTY and stdin, which are milestone 2. CIDR rules, which join the
other rule types in milestone 4.

**Exit test.** A person who has never seen Enclo sits at an Apple Silicon Mac
with Homebrew and a harness. They run the install command and `enclo setup`,
open a new harness session, and have it clone a public repository and run its
tests in a sandbox. It works with no third command, no sudo, no password, no
token and no hand-edited file. The test runs once with Claude Code and once
with Codex.

Checked during and after that run:

- No tool call waits on a download.
- The test suite runs longer than the 60 seconds Codex CLI gives a tool call
  by default, and still finishes, because the harness continues the exec by
  its ID.
- No Enclo process holds a listening TCP socket.
- From inside the sandbox a public URL loads, and `127.0.0.1`, the Mac's LAN
  address and the default gateway are refused. Milestone 0 code already
  refuses those three, so they say nothing about the host entry of the
  floor. The test also gives the Mac an on-link address outside the private
  ranges and checks that it is refused.
- Killing the daemon does not interrupt the tests. The next tool call starts
  a daemon that adopts the running sandbox.
- A minute of system sleep does not lose the sandbox, and its clock is right
  afterwards.
- A sandbox left behind with the daemon killed is gone after its time to
  live.
- Once the last sandbox is removed and the idle period has passed, no daemon
  runs.
- `brew upgrade` to a newer release leaves a running sandbox running and
  lets a stopped one start.
- On a Mac where the shim has lost its entitlement, `enclo setup` repairs it
  or prints the one command that does.
- `enclo uninstall` leaves no Enclo process, no `~/.enclo` and no harness
  entry.

## Milestone 2: deploy

One command moves sandboxes to a Linux machine the user owns, and the harness
configuration does not change. This is also the milestone where Linux
becomes a release platform, with the confinement these documents describe.

- **`enclo deploy <ssh-destination>`.** It installs the release as a systemd
  service on a Linux x86-64 host with KVM, over SSH, and makes that host the
  current context. A read-only preflight comes first and stops with the
  reason when `/dev/kvm` is missing. The local CLI sends the Linux release
  over the SSH connection, checked against the signed manifest, so the host
  needs no outbound access to install. The remote `enclo doctor` gates the
  deploy, and a smoke test on the bundled Alpine image ends it. Deploy pulls
  the default image on the host, so the first tool call there does not wait
  on a download. Running deploy again upgrades in place. The options are
  `--name`, `--no-use`, `--dry-run`, `--artifact`, `--no-key`, `--fence`,
  `--grant <user>`, which adds a user to the `enclo` group, and `--remove`
  with `--purge`. D26.
- **Contexts and the SSH transport.** A context is a named place sandboxes
  run: `local`, or a deployed host. `enclo use`, `enclo context` and
  `ENCLO_CONTEXT` choose one, and `enclo mcp` resolves it once at start. The
  client reaches the deployed daemon's Unix socket through SSH, by running
  the hidden `enclo dial-stdio` on the host, with a dedicated key that can
  run that command and nothing else. The host opens no listening port and
  issues no token or certificate. A context that cannot be reached is an
  error, and nothing falls back to local by itself. D25.
- **The system daemon.** The `enclod` unit with `KillMode=process`,
  `Delegate=yes` and `User=enclo`, on a Unix socket for the `enclo` group. A
  user who cannot open that socket gets an error with the fix. A per-user
  daemon is never started beside a system one. A harness on the deployed
  host itself connects with `enclo setup` there.
- **The Linux release.** The x86-64 tarball with the project's builds of
  the VMM and the guest kernel library, `install.sh`, and Linux local mode
  with a per-user daemon.
- **Linux confinement.** `no_new_privs`, Landlock, and seccomp. The seccomp
  deny-list is enforced from the first Linux release. It denies the VM
  process IP sockets, which is what makes the two-process shim contain the
  network on Linux. The allow-list measured in milestone 0 is enforced once
  it has a test suite behind it. A cgroup per sandbox under the system unit.
  A per-user daemon has no cgroups, and doctor says so. `enclo host fence`
  applies the fence in its own nftables table.
- **Streams.** WebSocket attach for exec, PTY and stdin.
- **Versions.** The version check on `GET /v1/node` extends to deployed
  hosts. A client supports a daemon one minor version back and names the
  contexts that are behind. An upgrade test in CI from the first deploy
  release: deploy version N, start sandboxes, deploy N+1, verify they
  survive and stay controllable.
- **What a change of context exposes.** The guest architecture goes from
  arm64 to x86-64 under the same harness configuration, so every tool result
  and `enclo status` names the context and the architecture. An x86-64 host
  refuses guest memory from 3073 to 3328 MiB, a size the Mac accepts.
  Admission returns that as an API error, and no computed default lands in
  the range.
- **What milestone 0 still owes.** A boot time for KVM inside KVM on x86-64,
  which is what a rented x86 server gives. The one nested figure so far is
  about 1.4 seconds, from a Linux arm64 VM on Apple Silicon. And a guest
  booted on a bare-metal Linux arm64 host, before arm64 becomes a deploy
  target. Linux arm64 has booted a guest only in that VM.
- **A tested list of hosts.** Providers and plans that expose `/dev/kvm`,
  each checked by deploying to it, before deploy is advertised.

**Exit test.** From the Mac of milestone 1, `enclo deploy root@<host>`
against a fresh Debian 13 x86-64 machine with KVM finishes with no prompt
except SSH's own, and its smoke test prints `x86_64`. A new harness session,
with no change to its configuration, runs the same repository's tests on
that host.

Checked during and after that run:

- `enclo sandbox list` shows the sandbox on the host, and
  `enclo --context local sandbox list` does not.
- From a sandbox on the deployed host, a connection to that host's own
  public address is refused, port 22 included.
- The host has no new listening port, and the daemon does not run as root.
- The deploy key reaches the API and gets no shell.
- Upgrading the local CLI and running deploy again does not interrupt a
  running sandbox. Restarting `enclod` mid-run does not interrupt the tests.
- A deploy to a machine without `/dev/kvm` stops within ten seconds, writes
  nothing and says why.
- `enclo use local` brings new sessions back to the Mac.
- A non-root user logged in on the host runs `enclo setup` and gets an error
  that names the fix, and no second daemon starts. After
  `enclo deploy --grant <user>`, the same command connects a harness there
  to the system daemon.
- `enclo deploy --remove <name> --purge` leaves no file, user, unit, key line
  or firewall rule that deploy created.
- On a Linux x86-64 machine with KVM that was never deployed to,
  `install.sh` and `enclo setup` pass milestone 1's exit test, less the
  clauses about sleep and Homebrew.

## Milestone 3: manageable

The milestone that makes it something another person can run.

- Projects, roles, quotas, and tokens.
- `enclo remote expose`, an opt-in TCP listener with TLS and a token, for
  clients that cannot use SSH. It is never a default.
- `enclo apply` and `enclo diff`.
- Metrics, the dashboard, alert rules, structured logs, events.
- `enclo backup`.
- TypeScript and Python SDKs.
- A documentation site with a quickstart, an operator guide, and API
  reference.
- deb and rpm packages, only if someone asks.

A container image with a documented docker compose file is a candidate for
this milestone, as a second deploy path. Nothing of it is built before then.
It would need no root installer and no glibc baseline, and a URL plus a
token works from CI. Recreating the container ends every sandbox in it,
which breaks the upgrade rule on that path, and it needs a network listener,
so it waits for the tokens above. Of three open points about it, one is
answered. A guest boots inside a container when the container is started
with the KVM device and the process is root, which five distributions'
containers showed on Linux arm64, inside a VM under nested virtualization.
Opening `/dev/kvm` as a non-root container user worked once, on Fedora,
where the package install set the device to mode 0666. Elsewhere it depends
on a group ID, and nobody tried it. Nobody has tried per-sandbox cgroups
inside a container.
[The Linux arm64 run](#the-linux-arm64-run) has what was seen, and D26 has
the full account.

**Exit test.** Someone who has never seen the project completes the local
quickstart on a Mac, runs `enclo deploy` against a fresh Linux host, and has
a working sandbox there and a Grafana dashboard in fifteen minutes. A client
that cannot use SSH reaches the same host with a URL and a token from
`enclo remote expose`, and can do nothing its role does not allow.

## Milestone 4: network policy that holds

- CIDR rules.
- Domain rules with address pinning and the SNI check.
- TLS inspection with a per-sandbox CA.
- Secret brokering.
- Published ports with authenticated preview URLs.
- Egress limits and byte budgets.
- The decision log and `enclo net log`.
- IPv6 destinations, once the stack can classify them, on-link global
  prefixes included. Until then it dials IPv4 only.
- A test suite of bypass attempts that runs in CI: hard-coded addresses, DNS
  rebinding, domain fronting, DNS over HTTPS, IPv6 literals, oversized frames.

**Exit test.** The bypass suite passes. A sandbox with an inspected rule for
one API can call that API with a brokered key and cannot send the key, or
anything else, to any other host.

## Milestone 5: state that lasts

- Volumes.
- Disk snapshots and templates.
- Warm pools.
- The garbage collector and `enclo storage` commands.
- Pause and resume, once a release of the VMM has the handle API.
- Opt-in host mounts, which D31 keeps out of milestones 1 and 2.

**Exit test.** A template with a project's dependencies installed starts a
ready sandbox in under 300 ms on bare metal, fifty times in a row, and the
image store stays under its configured size for a week of churn.

## Milestone 6: 1.0

- API freeze under `/v1` and a written compatibility promise.
- An independent security review, with findings fixed or documented.
- Per-sandbox user IDs for shims, and confinement for the supervisor on
  macOS, which the Seatbelt profile of the VM process does not cover.
- OIDC login and a read-mostly web console.
- Linux arm64 hosts at the same test level as Linux x86-64. macOS arm64 has
  been tested since milestone 1.
- A governance document and a second maintainer.

**Exit test.** The review is published. Two unrelated people run it in anger
for a month and their bug reports are boring.

## After 1.0

Ordered by how often people are likely to ask.

1. Multi-host: a controller that schedules across nodes.
2. Live snapshots and fork, when the VMM supports them upstream.
3. GPU passthrough.
4. A network namespace per shim through a small privileged helper.
5. Windows hosts through WHP, which D43 brought forward: they run, and a
   release is owed.

## Risks

| Risk | Likelihood | What we do |
| --- | --- | --- |
| The VMM cannot boot the layout we want | Low. It boots on macOS arm64 and on Linux x86-64, both on bare metal, and on Linux arm64 in a VM under nested virtualization on Apple Silicon. No bare-metal Linux arm64 machine has run it | Boot it on a bare-metal Linux arm64 host before arm64 becomes a deploy target, in milestone 2 or later. Milestone 6 needs it at the latest. The VMM sits behind one crate |
| A deployed host that is itself a VM boots guests far slower than the targets | Unknown for KVM inside KVM on x86-64, which is not measured. The one nested host measured, a Linux arm64 VM on Apple Silicon, took 1392.8 ms to the agent's hello against a 150 ms target | Milestone 2 measures KVM inside KVM, which milestone 0 still owes. Until then the boot figures in these documents are bare-metal figures and say so |
| The VMM's C API keeps changing | High. Main already differs from 1.19 | Pin a release. One crate touches it. Releases carry the project's own build, so a Homebrew upgrade of the VMM cannot change the library under the shim |
| We end up maintaining a fork of the guest kernel library's kernel | Low. The stock kernel has every filesystem we need | Accept it if a later feature needs one. Keep the config small and rebase on upstream releases |
| The project becomes the distributor of the VMM and the guest kernel library | Certain from milestone 1, if the owner confirms bundling | A release CI job that builds a Linux kernel, since upstream publishes no macOS binary of the guest kernel library. A source bundle with each release. Upstream security fixes tracked and shipped. A licence check by someone qualified before the first public artifact |
| TLS inspection breaks real tools | High | Inspection is per rule and off by default. The decision log says why a connection failed |
| An escape is found in the VMM | Low per year, high impact. The impact is higher on a laptop, which holds the user's keys and a way into every deployed host | On Linux, shim confinement and the fence. On macOS neither exists, and until a Seatbelt profile ships an escape lands in the user's account. Fast patch releases. `--outdated` reporting |
| An OS update breaks the Seatbelt profile | Unknown. The profile ships and has run on macOS 27.0.1 only. Seatbelt is an unsupported private interface | A sandbox does not boot when its profile fails to apply, and says why. The release workflow runs the shim's test of the profile on GitHub's macOS runner, and each macOS release is tested before users get it |
| A release does not run on a Mac other than the one that built it | Unknown. Milestone 0 never tried it. Other projects ship binaries signed the same way | Try it on a second Mac before the daemon work. Homebrew is the macOS channel in milestone 1 |
| CI cannot boot a VM | Unknown. Hosted Apple Silicon runners may not be able to, which is unverified | Plan for a self-hosted Mac in milestone 1 and a KVM machine in milestone 2 |
| Milestone 1 is too large | High. It holds the shim rewrite, the daemon, the image builder and release engineering, with one maintainer | macOS only. Linux waits for milestone 2. Doctor holds only what setup needs. The order inside gives a working `enclo run` after the second item |
| `mkfs.erofs` in tar mode cannot flatten the default image | Unknown. Milestone 0 built one layer with no whiteouts | Answer it before the daemon work. The bundled Alpine image keeps doctor and the smoke tests working without the flattener |
| The shim rewrite costs boot time or throughput | Unknown. Every milestone 0 figure was measured with the stack inside the VM process | Measure again in milestone 1 with `scripts/m0-bench.py`, on both machines by milestone 2 |
| A harness ends a tool call before the work finishes | Certain under Codex CLI's defaults, which are 60 seconds for a tool call and 10 seconds for a server to start | `run` returns an exec ID after a bounded wait. `enclo mcp` answers `initialize` and `tools/list` without the daemon. Setup pulls the default image before the first call |
| Starting the daemon on demand fails on the user's first command | Medium. Two clients race, a crash leaves a stale socket, a deep home directory passes the socket path limit, an older daemon is still up after an upgrade | A lock around the start, a short socket path under `~/.enclo`, a version check on connect, and a test for each case |
| Local mode alone gives little reason to choose Enclo over Microsandbox | Medium until milestone 2 | Say what local mode adds: private networks denied by default, sandboxes that outlive the harness, the same API as a deployed host. Deploy and contexts are the difference, and they are the next milestone |
| The host a user deploys to has no `/dev/kvm` | High on cheap rented servers. Hetzner Cloud's documentation says nested virtualization is not possible on its cloud servers | The preflight stops in seconds, changes nothing, and names the provider setting where one exists. A tested list of hosts before deploy is advertised |
| The local CLI and a deployed host drift apart | High. Homebrew upgrades the local side without asking | The one-minor-back rule, tested in CI from the first deploy release. The client names the contexts that are behind and prints the command |
| A deploy bug damages a machine that holds other things | Low, high impact. Deploy runs as root | A manifest of everything deploy created, a refusal to write where it created nothing, `--dry-run`, and tests against a host with existing files, a user already named `enclo`, and existing firewall rules |
| SSH is the only way to reach a deployed host | Certain until milestone 3 | `enclo remote expose` in milestone 3, for clients that cannot use SSH |
| Users expect their project directory inside the sandbox | High. Likely the most requested feature | D31 says why not. Tar through the files API in milestones 1 and 2. Opt-in host mounts in milestone 5 |
| No hard resource limits on macOS | Certain. There are no cgroups there | Admission, the VM's own size, and a capped console log. Doctor says what is not limited |
| Laptop sleep breaks timers, the guest clock or open connections | Unknown. Untested | Milestone 1's exit test puts the Mac to sleep under a running sandbox |
| `enclo setup` stops working when a harness changes its command for adding an MCP server | Medium | Setup detects the failure and prints the entry to add by hand. `enclo setup --print` does only that |
| Scope grows into a platform | High | The non-goals list. No scheduling across hosts until 1.0 |
| One maintainer | Certain at the start | The exit tests of milestones 1 and 3 are about a stranger succeeding. Milestone 6 requires a second maintainer |

## Open questions

These need an answer before the milestone that depends on them.

1. Is `mkfs.erofs` in tar mode good enough for all OCI layer quirks, or do we
   need our own flattening step in front of it? Answered: our own, two
   passes in front of it, D37. Tar mode knows nothing of one layer hiding
   another. Whiteouts in a real image are still untested; every image
   pulled so far had none.
2. Should the daemon-to-shim protocol be gRPC over the Unix socket after all,
   for the tooling? Milestone 1.
3. Do we expose the Microsandbox or E2B SDK shapes as compatibility layers, or
   only resemble them? Milestone 3.
4. Where does the per-sandbox CA key live if a shim restarts? Today a shim
   never restarts without its guest, so memory is enough. Milestone 4.
5. Can warm pools be made safe when sandboxes differ in policy and secrets?
   Probably by applying those at claim time. Milestone 5.
6. Does the network stack stay a plain thread around `poll(2)`, as in the
   milestone 0 spike, or move onto tokio with the rest of the supervisor? The
   spike is fast enough either way. Milestone 1.
7. The VMM's init runs before ours and costs a virtual filesystem device. Is
   it worth turning off through the VMM's API and replacing with our own
   entry point, to drop a step from the boot? Milestone 5, with warm pools.
8. Does the VMM boot under a deny-default Seatbelt profile, and on which
   macOS versions? It does on macOS 27.0.1, with the profile the shim
   applies to itself and the two-process shim. macOS 26 is not tried: no
   Mac with it was available. Milestone 1.
9. What are boot time and throughput with the network stack in the
   supervisor? Answered for the interim shim of D34 on an M1 Max: about
   142 ms to ready and 930 MB/s each way, the same as with the stack in
   the VM process. Milestone 1 measures its own.
10. Which size is the one writable-disk size? The example request in the API
    document asks for 8 GiB and the only template measured in milestone 0
    is 1 GiB. The interim command uses a 64 GiB sparse one since version
    0.2.0, D34, and a fresh sandbox on it takes about 5.5 MB on the host.
    Milestone 1.
11. What does a client do when the daemon is newer than it is? Answered
    by D35: it uses the daemon as it is, since `/v1` only adds fields. The
    one-minor-back rule covers the other direction.
12. Can a hosted Apple Silicon CI runner boot a VM? Unverified. If not, the
    VM tests need a self-hosted Mac. Milestone 1.
13. Does one Linux tarball run across the distributions we name, given the
    glibc version each ships? Unverified. A build from source passed the
    exit test on each of them on Linux arm64, in one VM under nested
    virtualization and in containers inside it, with glibc as old as 2.35
    on Ubuntu 22.04. That says nothing about one binary carried between
    them. [The Linux arm64 run](#the-linux-arm64-run) has the versions.
    Milestone 2.
14. How does deploy get root on a host where sudo asks for a password?
    `scripts/remote-run.sh` asks for a terminal for this. Milestone 2.
15. How many API connections can share one SSH connection before sshd
    refuses a new session? Unverified. Several harness sessions with long
    `run` calls would find the limit. Milestone 2.
16. Does a fence rule that matches a cgroup stay valid after the unit's
    cgroup is recreated? Unverified. Either way the rules have to be applied
    again when the service starts, and the daemon is not root, so what
    applies them is not designed. Milestone 2.
17. When do writable disks come in other sizes, and how: a template per
    size, a bundled `mke2fs`, or growing the filesystem in the guest?
    Milestone 3.
18. Does a guest boot inside a container, with `/dev/kvm` opened by a
    non-root user and a cgroup per sandbox? In part. It boots as root when
    the container is started with the KVM device, seen on Linux arm64 in
    five distributions' containers. A non-root user booted one once, on
    Fedora, where the package install set the device to mode 0666. No other
    non-root case was tried, and a cgroup per sandbox never was. Milestone
    3, before the container image is more than a candidate.
19. How does the supervisor notice that the host slept, on each platform, so
    it can send the agent the time? Not designed, and no test has put a host
    to sleep under a running guest. Milestone 1.
20. How long does the DNS gateway stay on the system resolvers before it
    tries the configured upstreams again? Milestone 1.
21. What does reading the interface list at every dial cost? The floor's
    `host` entry needs it. Not measured. Milestone 1.
22. Does a sandbox under `open` that dials a local address raise the macOS
    local network prompt, or fail, when the daemon's first client was a
    desktop harness? Untried. Milestone 1.
23. Can Landlock or the seccomp filter keep an escaped VM process on Linux
    from connecting to the daemon's API socket? The process runs as the
    daemon's user and keeps Unix sockets. Unverified. If neither can, the
    daemon needs another way to tell a shim from a client. Milestone 2.
24. Does a system daemon on a deployed host get the DNS fallback to the
    system resolvers? As designed it does not. Milestone 2.
25. How do published ports fit a per-user daemon, which opens no TCP port?
    Milestone 4.

### Awaiting the owner

The documents assume an answer to each of these. None is a decision yet.

1. Which machine does "making their remote machine target it" mean? Assumed:
   the harness on the laptop points at the deployed host. A harness on the
   deployed host itself works at no extra cost. A third machine or a CI job
   needs a command that enrols a second client on an existing deployment,
   and none is planned yet.
2. Does macOS ship if no Seatbelt profile can ship? The profile now ships,
   so this matters only if a macOS release breaks it, or if it fails on
   macOS 26, which is untried. Assumed yes, with the gap stated in the
   security document, in the quickstart and by `enclo doctor`.
3. Is milestone 1 macOS only? Assumed yes.
4. Do releases bundle the project's own builds of the VMM and the guest
   kernel library? Assumed yes. That brings the source duties of shipping a
   Linux kernel, and it needs a licence check by someone qualified before
   the first public artifact.
5. Can a sandbox mount a host directory? Assumed no in milestones 1 and 2.
6. What is the default image? Assumed a public Debian-based image pinned by
   digest in the release.
7. Ad-hoc signing or a Developer ID? Assumed ad hoc for milestone 1. The
   answer comes before the design of setup's repair step, because signing
   the shim again ad hoc would replace a Developer ID signature.
8. Where is the designed release hosted? The cask of D33 already uses the
   tap `nsttt/enclo` and the name `enclo`, and its release is hosted on the
   tap. Users who install it have those on their machines and in their
   harness configuration, so changing one later means a migration.
9. Does a guest booted in a VM under nested virtualization make Linux arm64
   a deploy target? Assumed no. The only Linux arm64 boots ran in a VM on
   Apple Silicon, and these documents count a bare-metal run as still owed.

## Project practices

- **License.** MIT. Contributions under the Developer Certificate of
  Origin, with no contributor license agreement. A release also carries the
  VMM, the guest kernel library and `mkfs.erofs` under their own licences.
  The guest kernel library contains a Linux kernel, and its README requires
  a binary distribution to be accompanied by the kernel's source, so each
  release has a source bundle. Nobody qualified has checked this yet.
- **Releases.** Semantic versioning. Before 1.0, minor versions may break the
  API and the changelog says how. Patch releases are for fixes only. Each
  release is self-contained and comes with a signed checksum manifest.
- **Decisions.** Anything that changes a document in this directory goes
  through a pull request that edits the document. The
  [decision log](09-decisions.md) records the reasoning.
- **Testing.** Unit tests everywhere. An integration suite that boots real
  VMs, on an Apple Silicon Mac from milestone 1 and on a Linux KVM machine
  from milestone 2. CI therefore needs machines that can boot VMs. Hosted
  Apple Silicon runners may not be able to, which is unverified, so the plan
  is a self-hosted Mac. Upgrade tests from milestone 2. The bypass suite
  from milestone 4.
- **Support.** The two most recent minor versions get security fixes.
