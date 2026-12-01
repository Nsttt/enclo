# Sandbox runtime

This document covers one sandbox from boot to removal. It describes the shim,
the guest agent, the protocol between them, and the lifecycle state machine.

The state diagram is in the [lifecycle](#lifecycle) section. The create and
exec sequence diagram is in the architecture document, under
[Main flows](01-architecture.md#main-flows).

## The shim

`enclo-shim` is a single-purpose binary that runs one sandbox as two
processes. The **supervisor** owns the network stack, the policy engine, the
DNS gateway, secrets, the control socket and the agent socket. The **VM
process** links the VMM library, runs the guest, and does nothing else.
"The shim" in these documents means the pair. Where it matters which of the
two does a thing, the text names it.

The daemon starts the supervisor with one argument, the path to a sandbox
directory:

```
/var/lib/enclo/sandboxes/sbx_01HZX.../
  spec.json        what to boot and the hard deadline, written by the daemon
  rootfs.erofs     symlink to the shared read-only root image
  upper.ext4       this sandbox's writable disk
  shim.sock        control socket, daemon to supervisor
  agent.sock       vsock port mapped to a Unix socket, supervisor listens
  console.log      guest kernel and init output, capped by the supervisor
  report.json      how the sandbox ended, written by the supervisor
  shim.pid
```

That is the path under a system daemon. Under a per-user daemon the directory
is `~/.enclo/data/sandboxes/sbx_01HZX.../` and holds the same files.

On start the shim does five things in order.

1. The supervisor reads the spec, opens every file it will need, and binds
   the control socket and the agent socket.
2. It creates a socket pair for the guest's network link and a pipe for the
   guest's console, and starts the VM process with one end of each.
3. Each process applies its own confinement, which
   [the next section](#confinement) lists by platform. On Linux, neither can
   open a path outside its set after this point.
4. The supervisor starts the network stack. The VM process configures
   the VMM and boots the guest.
5. The supervisor waits for the agent's hello, then tells the daemon the
   sandbox is ready.

In the VM process, step 3 comes before step 4 because step 4 never returns.
That has a consequence milestone 0 made concrete. The VMM takes disk images
and the console log as paths and opens them itself inside the call that
starts the VM, and it connects to `agent.sock` only when the guest first
dials the vsock port. So the Landlock rules must leave those paths
reachable, and the seccomp filter must admit everything the VMM does to set
a VM up, not only what a running VM needs. That includes connecting to a
Unix socket, so the filter on the VM process can deny the IP socket families
and has to leave the Unix one. The guest kernel library is loaded earlier,
in the call that creates the VMM's context.

This arrangement inverted milestone 0, where `enclo-shim vm` bound
`agent.sock`, ran the network stack and the agent session, and entered
the VMM, all in one process. Since D34 it is built: the supervisor binds
`agent.sock` and `run/ctl.sock`, runs the session, the stack and the console
capture, and passes the VM end of the network socket pair and a lifeline
pipe to `enclo-shim vm`, which runs the VMM and nothing else. A VM process
whose supervisor dies powers off by itself within 30 s. On an M1 Max boot to
ready stayed about 142 ms and throughput about 930 MB/s each way. D28 in the
[decision log](09-decisions.md) has the reasons for the split, and D34 how
the interim command uses it.

Both processes change into the sandbox directory and use relative names from
then on. Unix socket paths are limited to about a hundred bytes, and a data
directory can be deep.

### Confinement

The VMM's README says to treat the guest and the VMM as one security
context. So the design assumes the guest controls the VM process, and what
confines that process decides what a guest escape reaches. The answer
differs by platform and by process.

| Platform | Supervisor | VM process |
| --- | --- | --- |
| Linux | `no_new_privs`. Landlock limits it to the sandbox directory and read-only access to the image store. Once it has started the VM process, a seccomp filter denies `execve`, `ptrace`, `mount` and new namespaces. It keeps IP sockets, because it dials out for the guest | `no_new_privs`. Landlock limits it to the sandbox directory, read-only access to the image store, and `/dev/kvm`. A seccomp filter denies the same calls and the IP socket families |
| macOS | Nothing | A deny-default Seatbelt profile if the rest of the spike below passes. Otherwise nothing |

On Linux the filter that denies those calls is enforced from the start. A
tighter allow-list, built from the system calls milestone 0 recorded, runs in
log mode until a test suite stands behind it.
[Security](07-security.md#shim-confinement) has the list. Denying the VM
process IP sockets is what makes the split contain the network on Linux. A
guest that takes over the VM process still has only the socket pair. Every
frame it sends is parsed by the supervisor's stack and judged by the policy
engine, so the supervisor's frame parser is the remaining path to the
network. On the minimum kernel, 5.15, Landlock has no network rules, so the
seccomp filter is the only control on sockets there. The supervisor keeps
its sockets. What limits a compromised supervisor is the
[host fence](04-networking.md#the-host-fence). All of this arrives in
milestone 2, with the Linux release.

One gap on Linux is open. The VM process keeps Unix sockets and runs as the
daemon's user, and the daemon authorizes by peer user ID. Nothing designed so
far stops an escaped VM process from connecting to the daemon's API socket.
[Security](07-security.md#shim-confinement) lists it among the weaknesses of
this layer.

On macOS none of seccomp, Landlock, cgroups or the fence exists, and both
processes run as the logged-in user, beside that user's files and keys.
Milestone 1 opens with a time-boxed spike that boots the VMM in the VM
process under a deny-default Seatbelt profile and records every denial. Its
first run passed on macOS 27.0.1 with the milestone 0 shim, and
[security](07-security.md#the-first-run-of-the-seatbelt-spike) says what
that run does and does not show. When the rest passes, the profile ships, and
a sandbox whose profile fails to apply does not boot. Seatbelt is an
unsupported private interface that an OS update can break. Until a profile
ships, a guest escape on macOS lands in the user's account. The escaped
process can open sockets of its own and read and write whatever the user
can, and the split into two processes contains nothing there. What the split
still gives on macOS is a process that survives the VMM's `_exit`, reports
how the guest ended, and enforces the time to live.

These documents assume macOS ships even if the spike fails, with the gap
stated by `enclo doctor` and in the security document. That call is the
owner's and is in the roadmap's
[open questions](08-roadmap.md#open-questions).

On a system install on Linux the daemon places both processes of a sandbox in
one cgroup before they execute. The cgroup carries the CPU, memory, process,
and I/O limits from the spec. The memory limit covers guest RAM plus the
pair's own overhead. A per-user daemon on Linux uses no cgroups, and macOS
has none. There the limits are the VM's size and admission, and a guest can
use its vCPUs fully. `enclo doctor` says which case a host is in.

### What the shim's exit tells you

Nothing. The call that starts the VM ends the process with `_exit` when the
guest stops, and the status is 0 whatever happened inside. A guest whose
init failed to start, or whose kernel panicked, looks the same from outside
as one that shut down on request. With a block device root there is not
even a channel for the workload's exit code. The VMM's init reports it
through an ioctl on the virtual filesystem root, and skips that when the
root is a disk.

So nothing reads meaning into the VM process's exit status. The supervisor
outlives it and judges the run by what the agent said before the guest
stopped. The daemon does not read the supervisor's exit status either. A
shim that is gone is `failed` unless the supervisor said the guest was
stopping, over the control socket or in `report.json`. The report is for the
case where no daemon was running when the sandbox ended.

`enclo-shim run` plays that part for one-shot runs, and `enclo-shim serve`
for a sandbox that stays up: each starts `enclo-shim vm` as a child and
writes the report or `run/last.json` itself, so a result is recorded however
the child ends. The daemon of D35 reads `run/last.json`. A row that should
have a VM and has none becomes `stopped` with the reason there for a stop
that was asked for, an idle timeout, a time to live or a shutdown from
inside, and `failed` for `vm_died`, `boot_failed` and `lost`. With no
`last.json` written since the row last changed, it becomes `failed` with
`host_restarted` when the host booted since, and `shim_exited` when not.

The console log deserves the same suspicion. In milestone 0 the VMM writes it
straight from the guest's console with no limit, so a guest can make it as
large as the disk allows and can put terminal escape sequences in it. The
design puts the supervisor in between, on both platforms. The guest's console
goes into a pipe. The supervisor drains it, writes `console.log` itself, and
stops writing to the file at a size cap. It goes on draining after that, so
a guest that keeps printing does not stall on a full pipe. The VMM takes the
console as a path and opens it itself, so the pipe has to be one it can open
by name. Whether the VMM's 1.19 release writes its console to a pipe as it
does to a file has not been tried. The supervisor reads only the last few
kilobytes when it reports a failure and strips control characters before
printing.

`_exit` also skips destructors and `atexit` handlers. So the VM process keeps
nothing that needs cleanup, and whatever has to happen after the guest stops
is the supervisor's work.

### VMM configuration

With the 1.19 release API, the boot looks like this. The VM process makes
every call.

| Call | Purpose |
| --- | --- |
| Create a context and set the VM's size | vCPUs and RAM from the spec |
| Add a disk, three times | System image, root image, writable disk. Always as raw images |
| Set the root disk to remount | Makes the VMM's init switch to the system image before it runs anything |
| Set the program to run | Names the agent as the program to run, with `KRUN_INIT_PID1=1` in its environment |
| Add a network device on a Unix stream socket | virtio-net backed by a socket pair into the supervisor's stack, with no offload features. This also disables TSI |
| Turn off the implicit vsock device, add one, and map a port | A vsock device with no socket hijacking, one port mapped to `agent.sock` |
| Set the console output | Guest console. Milestone 0 points it at `console.log`. The design points it at the supervisor's pipe |
| Start the VM | Enters the guest and never returns. Ends the process when the guest stops |

The call that returns a shutdown eventfd is not in this list. The VMM
creates that eventfd only on macOS arm64, and its header marks it as a
feature of the EFI variant. On Linux the 1.19.4 build returns an error, and
the 1.19.8 build does not have the function at all, so a shim that named it
would not link. A clean stop
goes through the agent instead, which works the same everywhere.

Before any of these calls, `enclo-vmm` checks three things that the VMM
handles badly. On Linux it opens `/dev/kvm`, because the VMM aborts the
process when it cannot. On x86-64 it refuses a memory size from 3073 to 3328
MiB. The VMM puts its devices at 3328 MiB and places guest memory after the
kernel image, so the top of a size just under that address lands on the
devices, no device answers, and the guest restarts before it prints a line.
With the VMM at 1.19.8 and the guest kernel library at 5.6.4, 3289 MiB
boots, 3290 to 3328 do not, and 3329 does. It also refuses init arguments
and environment that would not fit the kernel command line, which is more
than 16 of either or more than 1024 bytes together. D22 in the
[decision log](09-decisions.md) has the reasons.

The memory check needs care once one client can use two architectures. A
request for 3200 MiB passes the check in the local context on an Apple
Silicon Mac and is refused on an x86-64 deployed host. The daemon has to
return that refusal as an API error that names the range, and no default the
daemon computes may fall inside it.

Two VMM features stay off. TSI, the transparent socket impersonation mode,
proxies guest sockets straight to host sockets from inside the VMM. That would
bypass our policy engine. virtio-fs is off because no sandbox has a host
mount in milestones 1 and 2. Files go in and out as tar through the files
API. The VMM's README warns that virtio-fs does not confine the guest to the
shared directory, and on macOS nothing like Landlock stands behind it. D31
records the decision, and the roadmap lists it among the questions for the
owner.

All of this sits inside the `enclo-vmm` crate, which is the only code that
links the VMM.

### Boot path

Milestone 0 proved this path on macOS arm64 and on Linux x86-64. A Linux
arm64 host boots through it too, so far only in a VM under nested
virtualization on Apple Silicon. It is not quite the path these documents
first assumed, because the VMM's own init cannot be skipped in the 1.19
release without also replacing it.

1. The kernel starts with a virtual virtio-fs root that the VMM creates. It
   holds one file, the VMM's init, and empty directories to mount on.
2. That init mounts `/dev`, `/proc` and `/sys`, then mounts `vda` and moves
   into it as the new root. The device is read-only, and the kernel refuses to
   mount a read-only device read-write, so the mount options must say `ro`.
3. It mounts `/dev`, `/proc`, `/sys`, the cgroup filesystem, `/dev/pts` and
   `/dev/shm` again inside the new root, brings up loopback, and sets the
   hostname.
4. Because `KRUN_INIT_PID1=1` is set, it execs the agent in place. The agent
   is PID 1. Without that variable it would fork the agent and stay as PID 1
   itself.

The system image must contain the directories `/dev`, `/proc`, `/sys` and
`/run`, because it is read-only and nothing can create them at boot. The agent
inherits those mounts, and an environment that holds the VMM's `KRUN_*`
variables. The agent passes none of it to workloads.

Everything the VMM hands to its init travels on the kernel command line. The
shim rejects init arguments and environment entries that contain spaces or
quotes, since the guest kernel would split them.

## Guest layout

The guest sees three block devices.

| Device | Content | Mode |
| --- | --- | --- |
| `vda` | System image. A few megabytes of EROFS holding `enclo-agent` and nothing else | Read-only, shared by every sandbox |
| `vdb` | Root image built from the OCI image | Read-only, shared by every sandbox of that image |
| `vdc` | Writable ext4 disk | Private to this sandbox |

The guest boots into `vda` and runs the agent as PID 1, by the
[boot path](#boot-path) above. The agent mounts `vdb` and `vdc` under a tmpfs
on `/run`, stacks them with overlayfs, and uses the result as the workload
root. The agent itself never leaves the system image. Each command it runs is
chrooted into the workload root, with `/dev`, `/proc` and `/sys` bound in.
Named volumes arrive as further block devices and mount where the spec says.
On x86-64 there is room for two of them, as [Storage](03-storage.md#volumes)
explains.

Keeping the agent on its own image means an OCI image never needs to contain
our binary, and a workload that wrecks its root filesystem does not wreck the
thing that reports the wreck.

## The agent

`enclo-agent` is a static musl binary of a few megabytes. Its duties:

- Mount `/proc`, `/sys`, `/dev`, the overlay root, and volumes.
- Configure the network interface, the default route, and `resolv.conf` with
  the values the shim sends.
- Install the sandbox CA certificate into the image's trust store when the spec
  asks for TLS inspection.
- Sync the clock from the host on boot, after a resume from pause, and after
  the host wakes from sleep. A laptop suspends under running guests.
- Run processes in the workload root and relay stdout, stderr, signals, and
  exit codes. A PTY, stdin and window sizes arrive in milestone 2 with the
  WebSocket stream.
- Read, write, list, and remove files. Stream tar archives in and out. With
  no host mounts, tar is how a directory gets into a sandbox and back out.
- Freeze and thaw filesystems for snapshots.
- Reap zombies, because it is PID 1.
- Power off cleanly on request.

The agent has no policy role. It runs as root in a guest whose root user is the
adversary.

## Agent protocol

One vsock connection carries everything. The agent dials out to a fixed port,
the VMM maps that port to `agent.sock` on the host, and the supervisor
accepts. Dialing from the guest side means the host never has to guess when
the guest is ready. In the message list below, "shim" is the supervisor. The
VM process carries the bytes and reads none of them.

Frames are length-prefixed protobuf messages. Each frame names a stream. Stream
zero is control. Every exec and every file transfer gets its own stream with
flow control, so a process that floods stdout cannot starve a file read.

```
hello      agent -> shim   protocol version, capability list, boot timings
configure  shim -> agent   network, hostname, env, mounts, CA cert, clock
ready      agent -> shim   root mounted, network up
clock      shim -> agent   wall time, sent after the host wakes from sleep

exec.start     shim -> agent   argv, env, cwd, user, pty, stream id
exec.stdin     shim -> agent   bytes, or end of input
exec.output    agent -> shim   stdout or stderr bytes
exec.resize    shim -> agent   rows, cols
exec.signal    shim -> agent   signal number
exec.exit      agent -> shim   exit code or signal, rusage

fs.read, fs.write, fs.list, fs.stat, fs.mkdir, fs.remove, fs.tar
fs.freeze, fs.thaw
stats          agent -> shim   memory pressure, load, disk use
poweroff       shim -> agent
bye            agent -> shim   disks synced and unmounted
```

Poweroff is a small handshake. The agent kills the workload, unmounts the
overlay and both disks, and answers `bye`. Then it waits for the shim to close
the connection, or two seconds, and restarts the guest, which the VMM turns
into a process exit. In milestone 0 the wait gives the shim a moment to finish
its own work while it still has a process to do it in. The supervisor does
not depend on it, because it outlives the VM process.

The supervisor sends `clock` when it sees that the host slept. The agent sets
the guest's clock from it. How the supervisor detects a wake on each platform
is not designed yet, and no test has put a host to sleep under a running
guest.

Milestone 0 implements `hello`, `configure`, `ready`, the exec messages without
stdin, resize or signals, `poweroff`, and `bye`. Frames are prost messages
written by hand, with a four byte big-endian length in front and a one
mebibyte limit. `exec.stdin` and `exec.resize` wait for milestone 2.

Versioning rules, fixed from the first release:

- The hello carries one protocol number and a list of capability strings.
- New features are new capabilities. The shim checks the list before it sends a
  message the agent may not know.
- A shim supports the agent it shipped with. Because a sandbox pins its shim and
  its system image at creation, the two never drift.

The supervisor validates every frame. A length over the limit, an unknown
stream, or a malformed message closes the stream and counts against the
sandbox. Enough of them stop it.

## Exec sessions

An exec is a resource with an ID, not a connection. That distinction is for
agents on unreliable links, and for harnesses that cut a tool call short.

- `POST /execs` starts a process and returns an ID.
- The supervisor keeps the last megabyte of output per exec in a ring buffer.
- A plain HTTP endpoint reads that output by offset. The client passes the
  offset it last saw and gets the rest, or an explicit gap marker if the
  buffer wrapped. The call can wait a bounded time for more output or for the
  exit. The [API document](05-control-plane-api.md#reading-exec-output) has
  the path.
- `run` starts a command and waits for it, bounded by a timeout and an output
  cap. If the command ends in time, the answer holds the collected output and
  the exit code. If it does not, the answer holds the exec ID and the output
  so far, and the client goes on reading by offset.
- stdout and stderr stay separate.
- From milestone 2 a client can attach a WebSocket to stream input and
  output, detach, and attach again. Stdin and a PTY arrive with it. With a
  PTY, stdout and stderr merge, as on a real terminal.

The buffer lives in the supervisor, so reading by offset survives everything
that breaks a connection and leaves the sandbox alive. That covers a daemon
restart in the middle of a command, an SSH connection that dropped while a
laptop slept, and a harness that gave up on the call. The command keeps
running and the next read picks up where the last one stopped.

The MCP `run` tool is built on this. It waits a bounded time, returns the
exec ID with the output so far, and accepts that ID to continue. The reason
is a harness limit. Codex CLI ends a tool call after 60 seconds by default,
and a request to clone a repository and run its tests can take longer than
that. A `run` that only returned at exit would fail there, or run the tests
twice when the model retried. Codex CLI also gives an MCP server 10 seconds
to start, so `enclo mcp` answers `initialize` and `tools/list` without
touching the daemon. An unreachable context then shows up as an error on a
tool call, which the model can read. Otherwise the harness would report a
server that failed to start.

## Lifecycle

A sandbox is in exactly one state. The database holds it, and only the daemon
changes it. The diagram shows the nine states and what moves a sandbox from
one to the next. The table under it says what each state means.

```mermaid
stateDiagram-v2
    [*] --> creating: create
    creating --> running: agent ready
    creating --> failed: failure
    running --> paused: pause
    paused --> running: resume
    running --> stopping: stop or timeout
    paused --> stopping: stop
    running --> failed: shim died or host restarted
    stopping --> stopped: guest exit or kill after grace period
    stopping --> removing: ephemeral
    stopped --> starting: start
    stopped --> removing: remove or retention expiry
    starting --> running: agent ready
    starting --> failed: failure
    failed --> starting: start if disks are intact
    failed --> removing: remove
    running --> removing: remove
    paused --> removing: remove
    removing --> removed: disks and directory deleted
    removed --> [*]: row purged
```

The diagram is simpler than the rules below it. A host restart fails every
row that should have a shim, and the arrow for it leaves `running` only.
"Timeout" on the arrow out of `running` covers both the idle timeout and the
hard time to live. The reconciler removes a sandbox that stopped at its time
to live, and that removal has no arrow of its own. The table lists remove as
a way out of `running` and `paused` without saying whether the sandbox passes
through `stopping` first, so those two arrows go straight to `removing`.

| State | Meaning | Leaves by |
| --- | --- | --- |
| `creating` | Row written, image and disks being prepared, shim booting | Agent ready, or failure |
| `running` | Guest up, agent connected | Stop, pause, crash, timeout, remove |
| `paused` | vCPUs halted, memory held | Resume, stop, remove |
| `stopping` | Clean shutdown requested | Guest exit, or kill after a grace period |
| `stopped` | No process. Disks kept | Start, remove, retention expiry |
| `starting` | Booting again from existing disks | Agent ready, or failure |
| `failed` | Boot failed, the shim died, or the host restarted. Carries a reason code | Start if disks are intact, remove |
| `removing` | Deleting disks and directory | Done |
| `removed` | Tombstone row, kept for audit, then purged | Nothing |

Rules that keep this honest:

- Every transition is a compare-and-swap on the state column, so two requests
  cannot both win.
- Stop asks the agent to power off, waits a grace period, then kills the VM
  process. There is no other clean way to stop a guest. The shutdown eventfd
  in the VMM's header does not exist on Linux.
- The reconciler owns the automatic transitions, with one exception. Idle for
  longer than the idle timeout means stop. A dead shim under a `running` row
  means `failed` with reason `shim_exited`.
- The exception is the hard time to live. The spec carries it as a deadline,
  and the supervisor enforces it itself. At the deadline it stops the guest
  as above, daemon or no daemon, writes `report.json`, and exits. The
  reconciler records the stop and removes the sandbox, at once if a daemon is
  running and on its next start if none is. A change to the time to live
  through the API reaches the supervisor as one message on the control
  socket.
- The deadline sits in the supervisor because of local mode. No service
  manager restarts a per-user daemon after a crash, so the next client call
  starts a new one, and that call may never come. A timer in the daemon alone
  would let a forgotten sandbox run for good in exactly that case.
- After a host restart no shim is alive. A row that should have a shim, and
  whose sandbox was started before the host last booted, becomes `failed`
  with reason `host_restarted`. Its disks are intact as far as ext4's journal
  makes them, so it can be started again.
- Time to live counts wall time and keeps counting while the host sleeps. A
  sandbox whose deadline passed during the night stops when the laptop wakes.
  Idle timers do not count the time the host slept.
- "Idle" means no attached exec stream, no running exec, and no API call that
  names the sandbox.
- A per-user daemon exits when idle only while no sandbox is in `creating`,
  `running`, `starting`, `stopping` or `removing`. So a daemon is always up
  to run the idle timers of the sandboxes that have them, short of a crash.
- Nothing is removed because a client went away. `enclo mcp` leaves its
  sandboxes alone when the harness ends the session, and the two timers
  clean up. Harnesses restart their MCP servers, and a reconnect must find
  the work still there.
- An ephemeral sandbox skips `stopped` and goes straight to `removing`.
- Pause needs the VMM's builder API, which is on its main branch and not in
  1.19. Until we pin a release that has it, the API returns `not_supported`.

As built, D35, the states a client sees are `creating`, `starting`,
`running`, `stopping`, `stopped`, `failed`, `removing` and `busy`, which is
a disk held by a copy or a removal. What runs wins over the row: a
supervisor that is up makes a sandbox `running` whatever the row said, and
the reconciler brings the row in line within five seconds. `paused` and
`removed` do not occur, since a removed sandbox's row is deleted at once,
with an event. A command sent to a `stopped` or `failed` sandbox boots it,
as the interim command did, after admission.

## Resources

The spec sets vCPUs and memory. Defaults and ceilings come from the project
and then from the host config. What enforces them depends on whether the
shim has a cgroup, which it has only on a system install on Linux.

- **CPU.** With a cgroup, `cpu.max` on it. vCPUs are threads in that cgroup.
  Without one, the vCPU count is the only cap, and a guest can run every
  vCPU flat out for as long as it lives.
- **Memory.** With a cgroup, `memory.max` set to guest RAM plus a fixed
  allowance for the shim pair. Without one, guest RAM is the cap on the
  guest and nothing caps the two host processes. Guest memory is lazily
  backed, so an idle 2 GiB sandbox costs far less than 2 GiB. An idle Alpine
  guest configured with 1 GiB had a physical footprint of 96 MiB on macOS
  arm64, guest pages and shim together. On Linux x86-64 the same guest held
  76 MiB, and one configured with 4 GiB held 194 MiB. Those are milestone 0
  figures for a shim of one process. A balloon device with free page
  reporting returns freed guest memory to the host.
- **Disk.** The writable disk is a sparse file with a fixed virtual size. In
  milestones 1 and 2 there is one size, and a spec that asks for another is
  refused. The release ships one pre-formatted template and no `mke2fs`, so
  the daemon has nothing to make a second size with.
  [Storage](03-storage.md#sandbox-disks) has the template. A project quota
  on the XFS or ext4 directory, where available, caps real usage. The
  console log has its own cap, in the supervisor.
- **Processes and I/O.** With a cgroup, `pids.max` and `io.max` on it.
  Without one, nothing.

Admission counts committed vCPUs and memory against host capacity times an
overcommit ratio. On macOS and under a per-user daemon on Linux it is the
only budget there is, so the daemon works its capacity out from the machine
when it starts. When the host is full, create returns `429` with a retry
hint. There is no queue in version one. A queue hides overload from the
caller, and the caller is the one who can do something about it.

## Boot time budget

The targets were set before any code existed. The measured columns are the
median of 50 boots with 2 vCPUs and 1 GiB, from `scripts/m0-bench.py boot`.
The macOS machine is an Apple M4 Max. The Linux machine is a Xeon E3-1245 v5
from 2015 on bare metal, so it is the slow end of what a bare-metal host is
likely to be. A host that is itself a VM is another matter, and the one
measured so far has its own table below. Every figure in this section comes
from the milestone 0 shim, where the network stack and the VMM share one
process. The two-process shim starts a second process on this path and has
to be measured again.

| Step | Target | macOS arm64 | Linux x86-64 |
| --- | --- | --- | --- |
| Daemon admission and directory setup | 5 ms | No daemon yet | No daemon yet |
| Writable disk from a pre-formatted template | 5 ms with reflink, 30 ms without | 2.7 ms, as an APFS clone | 20 ms on ZFS |
| Shim start and VMM boot to agent hello | 150 ms | 91 ms, 101 ms at the 90th percentile | 176 ms, 183 ms at the 90th percentile |
| Mounts, network, ready | 40 ms | 11 ms | 10 ms |
| Create call, image cached, end to end | under 300 ms on bare metal | About 105 ms without a daemon in front | About 206 ms without a daemon in front |

Of the 91 ms on macOS, about 50 ms pass on the host before the guest kernel
starts, and about 40 ms in the guest before the agent's first instruction,
which covers the kernel and the VMM's init. The agent needs under a
millisecond to dial the shim and say hello. Guest-side timestamps this early
in boot only resolve to 10 ms. On the Xeon both halves take about twice as
long, 88 ms each. That misses the 150 ms target by 26 ms on a ten-year-old
processor and still fits the end-to-end budget.

Size barely matters on macOS. One vCPU with 256 MiB reaches hello in 97 ms,
and eight vCPUs with 8 GiB in 117 ms. A whole run, from starting the process
to its exit after a clean power-off, takes about 120 ms. On Linux x86-64
size matters more. The guest was ready in 163 ms with one vCPU, 187 ms with
two, 235 ms with four and 325 ms with eight, on a host with eight threads.
With two vCPUs it was ready in 297 ms with 4 GiB and 342 ms with 8 GiB. Each
of these is a single boot, not a median.

On 1 December 2026 the two-process shim was measured against the last
commit before the split, 10 boots each with 2 vCPUs and 1 GiB, on the same
day and machine. On an Apple M1 Max the agent's hello came at a median of
133.5 ms with two processes against 127.8 ms with one, and ready at 140.3 ms
against 134.6 ms. The difference is the second process starting: the time
from the VM process's start to entering the VMM went from 0.4 ms to 8.1 ms,
and the guest's own part did not change. On KVM inside KVM on x86-64, below,
the two shims were within run-to-run noise of each other.

Both measured columns above are bare metal. Two boot times under nested
virtualization exist, and they stay out of that table.

KVM inside KVM on x86-64 was measured on 1 December 2026. The host is
`enclo-dev`, a Debian 13 VM with 4 vCPUs and the host CPU model, on the same
Xeon E3-1245 v5 as the bare-metal column, under Proxmox VE. The figures are
10 boots with 2 vCPUs and 1 GiB.

| Step, on Linux x86-64 under KVM inside KVM | Two-process shim, median of 10 | One-process shim, median of 10 |
| --- | --- | --- |
| VM process start to agent hello | 767.7 ms. 782.4 ms at the 90th percentile | 779.3 ms. 801.2 ms at the 90th percentile |
| VM process start to agent ready | 793.5 ms | 808.6 ms |
| Guest kernel start to the agent's main | 327.4 ms | 325.2 ms |
| Mounting the overlay root, in the guest | 22.2 ms | 28.0 ms |
| Configuring the network, in the guest | 0.4 ms | 0.5 ms |
| Cloning the writable disk | 2.3 ms | not measured |

Hello took about 770 ms against the 150 ms target, about four times the
176 ms the same processor needs on bare metal. The default 2 GiB made no
difference there: five boots reached hello at a median of 775.5 ms.

The other nested host is Linux arm64, measured on 27 November 2026. The
host was an Ubuntu 24.04 VM with 4 vCPUs and 8 GB, run by Apple's
Virtualization.framework with nested virtualization on the same M4
Max, so the guest ran under KVM inside that VM. The figures are 20 boots
from the same script, with nothing else running in the VM.

| Step, on Linux arm64 under nested virtualization | Median of 20 boots |
| --- | --- |
| VM process start to agent hello | 1392.8 ms. 1414.2 ms at the 90th percentile, 1340.8 ms at the fastest and 1453.4 ms at the slowest |
| VM process start to agent ready | 1486.7 ms |
| Guest kernel start to the agent's main | 858.8 ms |
| Mounting the overlay root, in the guest | 68.6 ms |
| Configuring the network, in the guest | 19.4 ms |
| Cloning the writable disk | 0.9 ms |

Hello took about 1.4 seconds against the 150 ms target, about fifteen times
the 91 ms the same machine needs without nesting. This is one kind of
nesting, a KVM guest inside a Virtualization.framework VM on Apple Silicon.
No bare-metal Linux arm64 machine has booted a guest. For a user who deploys
to a virtual machine, the bare-metal columns are not a promise: KVM inside
KVM on x86-64, which is what a rented x86 server gives, missed the hello
target by about 620 ms on one host, and Linux arm64 nesting by more than a
second. One Proxmox host on a 2015 Xeon is not a provider's fleet.

One cost has no row. Under a per-user daemon, the first call after the daemon
exited also pays for starting it. There is no target for that yet and no
measurement.

A warm pool can hide most of the boot time. The daemon keeps a few pre-booted
sandboxes per popular image and hands one out on create. That is a later
optimization and changes nothing above.
