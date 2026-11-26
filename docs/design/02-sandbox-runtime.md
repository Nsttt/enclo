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
   new paths.
3. Starts the network stack and the control socket.
4. Configures libkrun and boots the guest.
5. Waits for the agent's hello, then tells the daemon the sandbox is ready.

The daemon places the shim in a cgroup before it executes. The cgroup carries
the CPU, memory, process, and I/O limits from the spec. The memory limit covers
guest RAM plus the shim's own overhead.

### libkrun configuration

With the 1.19 release API, the boot looks like this.

| Call | Purpose |
| --- | --- |
| `krun_create_ctx`, `krun_set_vm_config` | vCPUs and RAM from the spec |
| `krun_add_disk2` three times | System image, root image, writable disk |
| `krun_set_root_disk_remount` | Boot from the system image |
| `krun_add_net_unixstream` | virtio-net backed by a socket pair into the shim's stack. This also disables TSI |
| `krun_disable_implicit_vsock`, `krun_add_vsock`, `krun_add_vsock_port2` | A vsock device with no socket hijacking, one port mapped to `agent.sock` |
| `krun_set_console_output` | Guest console to `console.log` |
| `krun_get_shutdown_eventfd` | Lets the shim ask for a clean guest shutdown |
| `krun_start_enter` | Enters the guest on a dedicated thread group and never returns |

Two libkrun features stay off. TSI, the transparent socket impersonation mode,
proxies guest sockets straight to host sockets from inside the VMM. That would
bypass our policy engine. virtio-fs is off unless the operator allows host
mounts, because libkrun's README warns that it does not confine the guest to the
shared directory.

All of this sits behind the `enclo-vmm` trait. The exact boot path for a block
device root with a custom init is the first thing to prove, and
[milestone 0](08-roadmap.md) exists for that.

## Guest layout

The guest sees three block devices.

| Device | Content | Mode |
| --- | --- | --- |
| `vda` | System image. A few megabytes of EROFS holding `enclo-agent` and nothing else | Read-only, shared by every sandbox |
| `vdb` | Root image built from the OCI image | Read-only, shared by every sandbox of that image |
| `vdc` | Writable ext4 disk | Private to this sandbox |

The kernel boots from `vda` and runs the agent as PID 1. The agent mounts `vdb`
and `vdc`, stacks them with overlayfs, and uses the result as the workload
root. Named volumes arrive as further block devices and mount where the spec
says.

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
```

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
  than 2 GiB. A balloon device with free page reporting returns freed guest
  memory to the host.
- **Disk.** The writable disk is a sparse file with a fixed virtual size. A
  project quota on the XFS or ext4 directory, where available, caps real usage.
- **Processes and I/O.** `pids.max` and `io.max` on the cgroup.

Admission counts committed vCPUs and memory against host capacity times an
overcommit ratio the operator sets. When the host is full, create returns
`429` with a retry hint. There is no queue in version one. A queue hides
overload from the caller, and the caller is the one who can do something about
it.

## Boot time budget

These are targets to measure against, not results.

| Step | Target |
| --- | --- |
| Daemon admission and directory setup | 5 ms |
| Writable disk from a pre-formatted template | 5 ms with reflink, 30 ms without |
| Shim start and libkrun boot to agent hello | 150 ms |
| Mounts, network, ready | 40 ms |
| Create call, image cached, end to end | under 300 ms on bare metal |

A warm pool can hide most of it. The daemon keeps a few pre-booted sandboxes
per popular image and hands one out on create. That is a later optimization and
changes nothing above.
