# Sandbox runtime

This document covers one sandbox from boot to removal. It describes the shim,
the guest agent, the protocol between them, and the lifecycle state machine.

Diagrams: [lifecycle](README.md#diagrams) and
[create and exec sequence](README.md#diagrams).

## The shim

`enclo-shim` is a single-purpose process. The daemon starts it with one
argument, the path to a sandbox directory:

```
/var/lib/enclo/sandboxes/sbx_01HZX.../
  spec.json        what to boot, written by the daemon, read once
  rootfs.erofs     symlink to the shared read-only root image
  upper.ext4       this sandbox's writable disk
  shim.sock        control socket, daemon to shim
  agent.sock       vsock port mapped to a Unix socket by libkrun
  console.log      guest kernel and init output
  shim.pid
```

On start the shim does five things in order.

1. Reads the spec and opens every file it will need.
2. Applies its own confinement. It sets `no_new_privs`, restricts filesystem
   access with Landlock to the sandbox directory plus read-only access to the
   image store, and installs a seccomp filter. After this point it cannot open
   paths outside that set.
3. Starts the network stack and the control socket.
4. Configures libkrun and boots the guest.
5. Waits for the agent's hello, then tells the daemon the sandbox is ready.

Step 2 comes before step 4 because step 4 never returns. That has a
consequence milestone 0 made concrete. libkrun takes disk images and the
console log as paths and opens them itself inside `krun_start_enter`, and it
connects to `agent.sock` only when the guest first dials the vsock port. So
the Landlock rules must leave those paths reachable, and the seccomp filter
must admit everything libkrun does to set a VM up, not only what a running VM
needs. libkrunfw is loaded earlier, in `krun_create_ctx`.

The shim changes into the sandbox directory and uses relative names from then
on. Unix socket paths are limited to about a hundred bytes, and a data
directory can be deep.

The daemon places the shim in a cgroup before it executes. The cgroup carries
the CPU, memory, process, and I/O limits from the spec. The memory limit covers
guest RAM plus the shim's own overhead.

### What the shim's exit tells you

Nothing. `krun_start_enter` ends the process with `_exit` when the guest
stops, and the status is 0 whatever happened inside. A guest whose init failed
to start, or whose kernel panicked, looks the same from outside as one that
shut down on request. With a block device root there is not even a channel for
the workload's exit code. libkrun's init reports it through an ioctl on the
virtual filesystem root, and skips that when the root is a disk.

So the daemon never reads meaning into a shim's exit status. A shim that is
gone is `failed` unless it said over the control socket that the guest was
stopping. The milestone 0 spike has no daemon, so `enclo-shim run` plays that
part. It starts the real shim, `enclo-shim vm`, as a child and judges the run
by the report the child writes before it asks the guest to stop.

The console log deserves the same suspicion. libkrun writes it straight from
the guest's console with no limit, so a guest can make it as large as the disk
allows and can put terminal escape sequences in it. The shim reads only the
last few kilobytes when it reports a failure and strips control characters
before printing. Capping the file itself is work for milestone 1, through the
project disk quota or a size limit on the shim process.

`_exit` also skips destructors and `atexit` handlers. Anything the shim must do
after the guest stops has to happen before it tells the guest to stop.

### libkrun configuration

With the 1.19 release API, the boot looks like this.

| Call | Purpose |
| --- | --- |
| `krun_create_ctx`, `krun_set_vm_config` | vCPUs and RAM from the spec |
| `krun_add_disk2` three times | System image, root image, writable disk. Always as raw images |
| `krun_set_root_disk_remount` | Makes libkrun's init switch to the system image before it runs anything |
| `krun_set_exec` | Names the agent as the program to run, with `KRUN_INIT_PID1=1` in its environment |
| `krun_add_net_unixstream` | virtio-net backed by a socket pair into the shim's stack, with no offload features. This also disables TSI |
| `krun_disable_implicit_vsock`, `krun_add_vsock`, `krun_add_vsock_port2` | A vsock device with no socket hijacking, one port mapped to `agent.sock` |
| `krun_set_console_output` | Guest console to `console.log` |
| `krun_start_enter` | Enters the guest and never returns. Ends the process when the guest stops |

`krun_get_shutdown_eventfd` is not in this list. libkrun creates that eventfd
only on macOS arm64, and its header marks it as a feature of the EFI variant.
On Linux, going by the 1.19.4 source, the call returns an error. A clean stop
goes through the agent instead, which works the same everywhere.

Two libkrun features stay off. TSI, the transparent socket impersonation mode,
proxies guest sockets straight to host sockets from inside the VMM. That would
bypass our policy engine. virtio-fs is off unless the operator allows host
mounts, because libkrun's README warns that it does not confine the guest to the
shared directory.

All of this sits inside the `enclo-vmm` crate, which is the only code that
links libkrun.

### Boot path

Milestone 0 proved this path on macOS arm64. It is not quite the one these
documents first assumed, because libkrun's own init cannot be skipped in the
1.19 release without also replacing it.

1. The kernel starts with a virtual virtio-fs root that libkrun creates. It
   holds one file, libkrun's init, and empty directories to mount on.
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
inherits those mounts, and an environment that holds libkrun's `KRUN_*`
variables. The agent passes none of it to workloads.

Everything libkrun hands to its init travels on the kernel command line. The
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
- Sync the clock from the host on boot and after resume.
- Run processes in the workload root, with a PTY when asked, and relay stdin,
  stdout, stderr, signals, window sizes, and exit codes.
- Read, write, list, and remove files. Stream tar archives in and out.
- Freeze and thaw filesystems for snapshots.
- Reap zombies, because it is PID 1.
- Power off cleanly on request.

The agent has no policy role. It runs as root in a guest whose root user is the
adversary.

## Agent protocol

One vsock connection carries everything. The agent dials out to a fixed port,
libkrun maps that port to `agent.sock` on the host, and the shim accepts.
Dialing from the guest side means the host never has to guess when the guest is
ready.

Frames are length-prefixed protobuf messages. Each frame names a stream. Stream
zero is control. Every exec and every file transfer gets its own stream with
flow control, so a process that floods stdout cannot starve a file read.

```
hello      agent -> shim   protocol version, capability list, boot timings
configure  shim -> agent   network, hostname, env, mounts, CA cert, clock
ready      agent -> shim   root mounted, network up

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
the connection, or two seconds, and restarts the guest, which libkrun turns
into a process exit. The wait gives the shim a moment to finish its own work
while it still has a process to do it in.

Milestone 0 implements `hello`, `configure`, `ready`, the exec messages without
stdin, resize or signals, `poweroff`, and `bye`. Frames are prost messages
written by hand, with a four byte big-endian length in front and a one
mebibyte limit.

Versioning rules, fixed from the first release:

- The hello carries one protocol number and a list of capability strings.
- New features are new capabilities. The shim checks the list before it sends a
  message the agent may not know.
- A shim supports the agent it shipped with. Because a sandbox pins its shim and
  its system image at creation, the two never drift.

The shim validates every frame. A length over the limit, an unknown stream, or
a malformed message closes the stream and counts against the sandbox. Enough of
them stop it.

## Exec sessions

An exec is a resource with an ID, not a connection. That distinction is for
agents on unreliable links.

- `POST /execs` starts a process and returns an ID.
- A client attaches a WebSocket to stream input and output. It can detach and
  attach again.
- The shim keeps the last megabyte of output per exec in a ring buffer. A
  client that reattaches passes the offset it last saw and gets the rest, or an
  explicit gap marker if the buffer wrapped.
- Without a PTY, stdout and stderr stay separate. With one they merge, as on a
  real terminal.
- A convenience endpoint runs a command, waits, and returns the collected
  output with the exit code, bounded by a timeout and an output cap.

## Lifecycle

A sandbox is in exactly one state. The database holds it, and only the daemon
changes it.

| State | Meaning | Leaves by |
| --- | --- | --- |
| `creating` | Row written, image and disks being prepared, shim booting | Agent ready, or failure |
| `running` | Guest up, agent connected | Stop, pause, crash, timeout, remove |
| `paused` | vCPUs halted, memory held | Resume, stop, remove |
| `stopping` | Clean shutdown requested | Guest exit, or kill after a grace period |
| `stopped` | No process. Disks kept | Start, remove, retention expiry |
| `starting` | Booting again from existing disks | Agent ready, or failure |
| `failed` | Boot failed or the shim died. Carries a reason code | Start if disks are intact, remove |
| `removing` | Deleting disks and directory | Done |
| `removed` | Tombstone row, kept for audit, then purged | Nothing |

Rules that keep this honest:

- Every transition is a compare-and-swap on the state column, so two requests
  cannot both win.
- Stop asks the agent to power off, waits a grace period, then kills the shim.
  There is no other clean way to stop a guest. The shutdown eventfd in
  libkrun's header does not exist on Linux.
- The reconciler owns the automatic transitions. Time to live expired means
  stop then remove. Idle for longer than the idle timeout means stop. A dead
  shim under a `running` row means `failed` with reason `shim_exited`.
- "Idle" means no attached exec stream, no running exec, and no API call that
  names the sandbox.
- An ephemeral sandbox skips `stopped` and goes straight to `removing`.
- Pause needs the libkrun builder API, which is on its main branch and not in
  1.19. Until we pin a release that has it, the API returns `not_supported`.

## Resources

The spec sets vCPUs, memory, and disk size. Defaults and ceilings come from the
project and then from the host config.

- **CPU.** `cpu.max` on the shim's cgroup. vCPUs are threads in that cgroup.
- **Memory.** `memory.max` set to guest RAM plus a fixed allowance for the
  shim. Guest memory is lazily backed, so an idle 2 GiB sandbox costs far less
  than 2 GiB. An idle Alpine guest configured with 1 GiB had a physical
  footprint of 96 MiB on macOS arm64, guest pages and shim together. A balloon
  device with free page reporting returns freed guest memory to the host.
- **Disk.** The writable disk is a sparse file with a fixed virtual size. A
  project quota on the XFS or ext4 directory, where available, caps real usage.
- **Processes and I/O.** `pids.max` and `io.max` on the cgroup.

Admission counts committed vCPUs and memory against host capacity times an
overcommit ratio the operator sets. When the host is full, create returns
`429` with a retry hint. There is no queue in version one. A queue hides
overload from the caller, and the caller is the one who can do something about
it.

## Boot time budget

The targets were set before any code existed. The measured column is the
median of 50 boots on an Apple M4 Max under macOS, with 2 vCPUs and 1 GiB,
from `scripts/m0-bench.py boot`. Linux numbers are still owed.

| Step | Target | Measured |
| --- | --- | --- |
| Daemon admission and directory setup | 5 ms | No daemon yet |
| Writable disk from a pre-formatted template | 5 ms with reflink, 30 ms without | 2.7 ms, as an APFS clone |
| Shim start and libkrun boot to agent hello | 150 ms | 91 ms, 101 ms at the 90th percentile |
| Mounts, network, ready | 40 ms | 11 ms |
| Create call, image cached, end to end | under 300 ms on bare metal | About 105 ms without a daemon in front |

Of the 91 ms, about 50 ms pass on the host before the guest kernel
starts, and about 40 ms in the guest before the agent's first instruction,
which covers the kernel and libkrun's init. The agent needs under a
millisecond to dial the shim and say hello. Guest-side timestamps this early
in boot only resolve to 10 ms.

Size barely matters. One vCPU with 256 MiB reaches hello in 97 ms, and eight
vCPUs with 8 GiB in 117 ms. A whole run, from starting the process to its exit
after a clean power-off, takes about 120 ms.

A warm pool can hide most of it. The daemon keeps a few pre-booted sandboxes
per popular image and hands one out on create. That is a later optimization and
changes nothing above.
