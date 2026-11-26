# Security

Enclo exists to run code that should not be trusted. This document states who
the adversaries are, what stands between them and the host, and what remains
open. It is meant to be read skeptically.

## Adversaries

| Who | Assumed capability | In scope |
| --- | --- | --- |
| Code in a sandbox | Arbitrary code as root in the guest, including a modified kernel module or a replaced agent | Yes. This is the main case |
| A client with a valid token | Any API call its role permits, at any rate | Yes |
| A network attacker | Can observe and modify traffic between client and daemon, and between the host and the internet | Yes |
| A malicious image or registry | Controls the contents of an OCI image | Yes |
| The host operator or host root | Full control of the machine | No. Operators are trusted |
| Another sandbox on the same CPU | Timing and speculative execution side channels | Partly. See [side channels](#side-channels) |

## What the adversary wants

1. Escape to the host.
2. Reach the private network the host sits on.
3. Read or change another sandbox, or another project's data.
4. Steal a secret bound to the sandbox.
5. Exhaust the host so other work stops.
6. Use the host as a relay for abuse.

## Layers

### The KVM boundary

The guest runs under KVM with its own kernel. It sees a handful of virtio
devices: block, network, vsock, console, balloon, and entropy. No device gives
it a host path or a host socket. virtio-fs and TSI, the two libkrun devices its
README flags as needing special care, are off by default.

This layer depends on KVM and on libkrun's device emulation being correct.
Both are code we do not write. libkrun is younger and less audited than
Firecracker or QEMU. That is the largest inherited risk in the project, and the
next layer exists because of it.

### Shim confinement

libkrun's README says to treat the guest and the VMM as one security context
and to isolate the VMM with host mechanisms. So we plan for the case where the
guest controls the shim.

A shim that has finished starting:

- Runs as the unprivileged `enclo` user, with `no_new_privs` set.
- Sits behind a seccomp filter that allows only the system calls the VMM and
  the network stack use. No `execve`, no `ptrace`, no `mount`, no new
  namespaces.
- Is restricted by Landlock to its own sandbox directory, read-only access to
  the image store, and `/dev/kvm`. It cannot read another sandbox's disk, the
  database, or the secret key.
- Lives in a cgroup with CPU, memory, process, and I/O limits.
- Holds only the secrets bound to its own sandbox.

An attacker who breaks out of the guest lands in this process. They can open
network sockets, which is the next layer's problem, and they can misuse the one
sandbox they already owned.

Milestone 0 could not produce the system call list, because that needs a Linux
host. It did settle when the filter goes on. `krun_start_enter` never returns,
so the filter has to be installed before the VM exists, and libkrun opens the
disk images and the console log by path inside that call. The filter therefore
has to admit VM setup as well as steady state. That means opening files under
the Landlock set, memory mapping, thread creation, and the KVM ioctls that
create a VM. It can still refuse `execve`, `ptrace`, `mount` and new namespaces
from the first instruction. A second, tighter filter could go on once the
agent has said hello, applied to every thread at once. Whether that is worth
doing depends on how far the two lists differ, which the Linux run will show.

One weakness to name. All shims run as the same user. Landlock and seccomp
separate them. Per-sandbox user IDs through user namespaces would add a third
separation, and it is planned once the basics hold.

### Network policy and the fence

The policy engine in the shim decides what a well-behaved shim connects to.
The host fence, an nftables rule set keyed on the shims' cgroup, decides what a
compromised shim can connect to. The fence is the control that stops goal
number two after an escape, and it is why `enclo doctor` complains when it is
missing.

The [networking document](04-networking.md) lists the limits of domain rules,
including domain fronting on shared edges.

### API authorization

Tokens are bound to one project and one role. Every handler checks the project
on the resource against the project on the token, in one place, before any
work. The `runner` role limits a leaked agent token to the sandboxes that token
created.

The daemon never passes client input to a shell. Image references, paths, and
labels are validated against strict grammars. File API paths are resolved
inside the guest by the agent, so a traversal there stays in the guest.

### Resource limits

Quotas and cgroups address exhaustion. Admission refuses work the host cannot
hold. Time to live and idle timeouts reclaim what agents forget. The API rate
limits per token. The image manager caps pull size and unpacked size, so a
crafted image cannot fill the disk.

### Supply chain

Releases are built in CI from a tagged commit, with checksums, signatures, and
a software bill of materials. libkrun, libkrunfw, and `erofs-utils` are pinned
by version and hash. The guest kernel config is in the repository.

Images come from registries the operator allows. The default allow-list is
empty apart from Docker Hub and GHCR, and a project can be restricted to
digests or to its own templates.

## Walkthrough of the goals

| Goal | Stopped by | Residual risk |
| --- | --- | --- |
| Escape to host | KVM, then shim confinement | A KVM or libkrun bug plus a kernel bug reachable through the seccomp filter |
| Reach the private network | Policy engine, then the host fence | Without the fence, a shim compromise reaches whatever the host can |
| Cross sandboxes or projects | Separate VMs, Landlock, API checks | Shared user ID between shims. Side channels |
| Steal a secret | Values never enter the guest | Misuse against the allowed host while the sandbox lives. Shim memory after an escape |
| Exhaust the host | cgroups, quotas, admission | Shared page cache and host kernel memory are not fully accounted |
| Relay abuse | Egress limits, byte budgets, the decision log | A sandbox with `public` policy can send traffic until it hits a limit. Outbound SMTP is denied by default |

## Known gaps

These are open on purpose and should be closed or accepted in writing before
1.0.

- **No memory encryption or attestation.** A host operator can read guest
  memory. Confidential computing is out of scope.
- **No per-sandbox network namespace.** Shims share the host's network stack
  and are separated by policy and the fence. A namespace per shim would be
  stronger and needs a privileged helper.
- **The fence is optional.** It needs root once, and some operators will skip
  it.
- **Guest kernel updates need a sandbox restart.** A long-lived sandbox runs
  the kernel it booted with.
- **No independent audit.** One is on the roadmap before 1.0.

## Side channels

Sandboxes share physical CPUs. Enclo's defaults leave kernel same-page merging
alone, which means off unless the operator turned it on, and recommend it stay
off. The host's speculative execution mitigations should be enabled. For
workloads that warrant it, the operator can disable simultaneous
multithreading, or pin a project's sandboxes to dedicated cores.

Enclo is designed for an operator running their own agents and their team's.
It is not designed for mutually hostile strangers paying for neighboring VMs.
That needs the items in the list above, at least.

## What we log for security

- Every authentication failure, with the token prefix and source address.
- Every administrative change: tokens, roles, secrets, policies, quotas.
- Every denied connection and every malformed frame from a guest.
- Every shim that exits unexpectedly, with its last log lines.

Secret values, token values, exec input, and file contents are never logged.

## Reporting vulnerabilities

The repository will carry a `SECURITY.md` with a private reporting address and
a commitment to acknowledge within three days. Fixes ship as patch releases
with an advisory. Because sandboxes pin their shim, every advisory says whether
running sandboxes must be restarted.
