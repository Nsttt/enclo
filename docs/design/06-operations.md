# Operations

The goal is that one person can run Enclo without reading its source. This
document covers install, configuration, upgrades, monitoring, backup, and the
commands an operator reaches for when something is wrong.

## Requirements

- Linux, x86-64 or arm64, kernel 5.15 or newer, with `/dev/kvm`.
- cgroup v2.
- A filesystem with sparse file support. XFS or Btrfs for free clones.
- In a VM, nested virtualization. On Proxmox and other QEMU hosts that means a
  CPU type that passes the virtualization flag through, such as `host`. A
  generic CPU model hides it, and `/dev/kvm` will not exist.

macOS on Apple Silicon is supported for development, since libkrun runs there
through Hypervisor.framework. It is not a production target. Two things differ
there, both found in milestone 0.

- The shim binary must be code signed with the `com.apple.security.hypervisor`
  entitlement, or Hypervisor.framework refuses to create the VM. An ad-hoc
  signature is enough. Linking replaces the signature, so a build has to sign
  the binary every time.
- libkrun loads libkrunfw by bare file name. Homebrew's library directory is
  not on the default search path, so the shim carries a runtime search path
  for it, added at build time.

## Install

Three ways, same binaries.

| Method | For |
| --- | --- |
| deb or rpm package | A dedicated host or VM. Installs a system user, a systemd unit, and default config |
| Container image | Hosts where everything runs in containers. Needs `--device /dev/kvm` and a volume. No `--privileged` |
| Tarball | Everything else |

The package contains `enclod`, `enclo`, `enclo-shim`, the system image with the
agent, libkrun, libkrunfw, and a pinned `mkfs.erofs`. Nothing is downloaded at
install time. Release artifacts ship with checksums and signatures.

First run:

```
sudo systemctl enable --now enclod
sudo enclo doctor
sudo enclo token create --role instance-admin
enclo run alpine -- echo hello
```

### The systemd unit

Three settings in it matter.

- `KillMode=process`, so restarting the daemon leaves shims alive.
- `Delegate=yes`, so the daemon can create a cgroup per sandbox without root.
- `User=enclo` with membership in the `kvm` group. The daemon never runs as
  root.

## Configuration

One file, `/etc/enclo/config.toml`. Every setting has a default that is safe on
a fresh host.

```toml
[server]
listen = "0.0.0.0:7443"
tls_cert = "/etc/enclo/tls/cert.pem"
tls_key = "/etc/enclo/tls/key.pem"

[storage]
data_dir = "/var/lib/enclo"
image_store_max = "100GiB"
reserved_free = "10GiB"

[capacity]
cpu_overcommit = 2.0
memory_overcommit = 1.0
reserved_memory = "2GiB"

[sandbox.defaults]
cpus = 1
memory = "1GiB"
disk = "8GiB"
ttl = "2h"
idle_timeout = "20m"

[sandbox.limits]
cpus = 8
memory = "16GiB"
ttl = "7d"

[network.floor]
deny = ["host", "169.254.0.0/16", "10.60.0.0/24"]
dns_upstream = ["1.1.1.1", "9.9.9.9"]
```

`enclod --check-config` validates the file and exits. The daemon reloads most
settings on `SIGHUP` and logs the ones that need a restart.

Projects, quotas, policies, and templates are resources, not daemon config.
They live in YAML and go through `enclo apply`. See
[declarative resources](05-control-plane-api.md#declarative-resources).

## Upgrades

The rule: upgrading Enclo must not interrupt a running sandbox.

- The package installs the new shim next to the old one, in a versioned path.
  A running sandbox keeps the shim and system image it booted with.
- The daemon restarts, reconnects to every shim, and speaks the shim protocol
  of the current and the previous minor version.
- Old shims and system images are deleted when the last sandbox using them is
  gone.
- Database migrations run forward at start, after a copy of the file.
- A libkrun or guest kernel security fix reaches a sandbox only when it
  restarts. `enclo sandbox list --outdated` shows which ones still run old
  versions, and an event fires for each.

Skipping more than one minor version is unsupported. The daemon refuses to
start against shims it cannot speak to and says which sandboxes to stop.

Downgrades are not supported after a migration. Restore the database copy and
the previous package together.

## Monitoring

### Metrics

`/metrics` in Prometheus format, on a separate listener so it can stay off the
public interface.

| Area | Examples |
| --- | --- |
| Capacity | Committed and available vCPUs and memory, running sandboxes, admission rejections by reason |
| Sandboxes | Count by state and project, create duration histogram, boot stage timings, failures by reason |
| Per sandbox, by label | CPU seconds, memory, disk used, network bytes, exec count. Off by default above a cardinality limit |
| Network | Connections allowed and denied by policy and reason, DNS queries and denials, bytes by project |
| Storage | Bytes by kind, image cache hits and misses, pull duration, collector reclaim |
| API | Requests by route and status, latency, in-flight streams |
| Health | Shims unreachable, reconcile duration, database size |

The repository ships a Grafana dashboard and alert rules for the conditions
that need a human: host nearly full, disk nearly full, sandboxes failing to
boot, a sandbox near its egress budget, and the fence missing.

### Logs

The daemon writes JSON lines to stdout for journald or a collector. Each line
carries the request ID and, where relevant, the sandbox and project.

Per sandbox there are three logs. The console log holds guest kernel and init
output. The decision log records network verdicts. The shim log records VMM
events. `enclo logs <sandbox>` reads all of them.

### Traces

OpenTelemetry export is optional. A create call produces one trace with spans
for admission, image resolve, disk setup, shim start, and guest boot, which is
how you find out where a slow create spent its time.

## Backup and restore

Back up three things.

| What | How | Why |
| --- | --- | --- |
| `state.db` | `enclo backup` writes a consistent copy using SQLite's online backup | Projects, tokens, policies, secrets, and the record of volumes |
| The secret key | Copy the file, store it apart from the database | Without it the secrets in the backup are unreadable |
| `volumes/` and `snapshots/` | Filesystem snapshots, or copy while detached | User data |

Images and blobs are a cache and need no backup. Running sandboxes are not
backed up. After a restore the reconciler marks any sandbox whose directory is
missing as `failed` with reason `lost`.

## Doctor

`enclo doctor` checks the host and prints what is wrong and what to do about
it.

- `/dev/kvm` exists and the daemon user can open it. If it is missing inside a
  VM, the message names the nested virtualization setting.
- cgroup v2 is mounted and delegated.
- The data directory is writable, supports sparse files, and whether reflinks
  work.
- The guest kernel has the features the system image needs.
- A test sandbox boots, resolves a name, reaches a public address, and is
  refused a private one.
- The host fence is installed and matches the current floor.
- Clock, entropy, file descriptor limits, and free space.

It exits non-zero on failures, so it can gate a deploy.

## Capacity planning

Rough numbers to start from, to be replaced with measurements.

- Memory is the limit on most hosts. Budget the sum of sandbox memory limits
  divided by the memory overcommit ratio, plus about 30 MiB per sandbox for the
  shim, plus the reserve. The 30 MiB is still a guess. The one measurement so
  far is a whole process, guest pages included: 96 MiB for an idle Alpine
  guest configured with 1 GiB, on macOS arm64. Splitting that into guest and
  shim needs the Linux run.
- CPU overcommits well for agent workloads, which mostly wait on a model.
- Disk is the image store limit plus the real usage of writable disks. Sparse
  files make the second number much smaller than the sum of virtual sizes.

`GET /v1/node` and `enclo node` report committed against available for each.

## Troubleshooting map

| Symptom | First command | Usual cause |
| --- | --- | --- |
| Create fails with `host_full` | `enclo node` | Leaked sandboxes, or limits too generous. Check `enclo sandbox list --sort age` |
| Create is slow | `enclo sandbox inspect <id> --timings` | Image pull. The second create will be fast |
| A tool inside the sandbox cannot connect | `enclo net log <id>` | A domain missing from the policy, or pinned certificates under inspection |
| Sandbox is `failed` | `enclo logs <id>` | Out of memory in the guest, or a boot error in the console log |
| Daemon will not start after upgrade | `journalctl -u enclod` | Shims from a version too old to speak to |
| Disk filling | `enclo storage df` | Stopped sandboxes kept past their use, or an image store limit set too high |
