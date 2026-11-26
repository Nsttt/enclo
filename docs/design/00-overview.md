# Overview

## The problem

An agent harness needs somewhere to run the code its model writes. That place
has to be disposable, isolated from the machine that holds your data, and
reachable from wherever the harness runs.

Today you pick two of three.

Hosted services such as E2B or Modal give you a remote API and strong
isolation. Your code and your prompts run on their hardware.

Local microVM tools such as Microsandbox give you strong isolation on your own
hardware. Microsandbox boots a VM as a child of the calling process and has no
server you can host. Its remote backend is its managed cloud. A harness on your
laptop cannot ask the box in your closet for a sandbox without SSH glue.

Self-hosting a hosted service is possible on paper. E2B's stack is open source
and expects Terraform, Nomad, Consul, and a cloud account. That is a platform
team's weekend, repeated every upgrade.

Enclo is the third option made boring. One daemon, one host, one API.

## Who it is for

Three people use Enclo, and they want different things.

The **operator** installs and runs it. They care about one package, a config
file they can keep in Git, upgrades that do not kill running sandboxes, and
metrics that say when the host is full.

The **developer** wires a harness to it. They care about an SDK that reads like
the hosted ones, clear errors, and a sandbox that is ready in under a second.

The **agent** uses it through tool calls. It cares about nothing, which is the
point. It will leak sandboxes, retry on timeouts, and paste secrets into shell
commands. The design assumes that behavior.

## Goals

1. **A remote API by default.** HTTP and JSON, bearer tokens, TLS. A harness
   anywhere on the network can use the host.
2. **Hardware isolation.** Every sandbox is a KVM guest with its own kernel.
3. **Operable by one person.** Install from a package or a container. Configure
   with files. Upgrade in place. Read metrics from Prometheus.
4. **Network policy that holds.** Private networks are unreachable unless the
   operator allows them. Domain allow-lists exist and state their limits.
5. **No root for the daemon.** It needs `/dev/kvm` and a directory.
6. **Small dependencies.** SQLite for state. No cluster manager.

## Non-goals for 1.0

- Scheduling across many hosts. The schema leaves room for it.
- Live fork and memory snapshots. libkrun has no snapshot API in its 1.19
  release, and carrying a VMM fork is a cost we refuse for now.
- GPU passthrough.
- Windows or macOS guests.
- Running as a public cloud for strangers. Operators are trusted.
- Replacing CI systems or container orchestrators.

## Design principles

**The VM is the boundary.** Everything inside the guest is hostile, including
our own agent. The host validates every message from the guest and trusts none
of them.

**Policy lives on the host.** The guest never enforces a rule that protects the
host or the network. If the guest is compromised, the policy still applies.

**A crashed daemon is a non-event.** Each sandbox has its own VMM process. The
daemon can restart, upgrade, or die, and the sandboxes keep running.

**Agents leak.** Every sandbox has a time to live and an idle timeout. Quotas
apply per project. Cleanup needs no client cooperation.

**Say what is not protected.** Each security feature in these documents names
the attack it stops and the attack it does not.

## Prior art

| Project | What we take from it | Where Enclo differs |
| --- | --- | --- |
| Microsandbox | libkrun, OCI images, a userspace network stack, secrets that stay on the host | Enclo is a daemon with a remote API and tenancy |
| E2B | The SDK shape developers already know | One binary instead of Nomad and Consul |
| Firecracker | The jailer idea of sandboxing the VMM itself | libkrun gives us virtio-fs, macOS, and a library API |
| Kata Containers | A guest agent that speaks a versioned protocol | No Kubernetes, no CRI |
| containerd | One shim process per workload that outlives the daemon | Shims run VMs, not containers |

If you run agents on one machine and never need a remote API, use Microsandbox.
It is further along than this document.

## Why libkrun

libkrun is a VMM you link as a library. It boots in tens of milliseconds, runs
on Linux with KVM and on Apple Silicon with Hypervisor.framework, and ships its
guest kernel as a shared library called libkrunfw. Podman and Microsandbox
already depend on it.

Its README is direct about the security model. The guest and the VMM share one
security context, and the host must isolate the VMM process with its own
mechanisms. Enclo takes that literally. The
[runtime document](02-sandbox-runtime.md) describes the per-sandbox process and
how the host confines it.

The alternative was Firecracker. It has a stronger track record and a snapshot
API. It has no macOS support, no virtio-fs, and it wants a tap device per VM,
which means root or a privileged helper. Cloud Hypervisor has similar
trade-offs. The [decision log](09-decisions.md) records the choice.

## Documents

| Document | Question it answers |
| --- | --- |
| [Architecture](01-architecture.md) | What are the parts and how do they talk? |
| [Sandbox runtime](02-sandbox-runtime.md) | How does one sandbox boot, run, and stop? |
| [Storage](03-storage.md) | Where do images, disks, and snapshots live? |
| [Networking](04-networking.md) | What can a sandbox reach, and who decides? |
| [Control plane and API](05-control-plane-api.md) | What does a client see? |
| [Operations](06-operations.md) | How do you install, upgrade, and watch it? |
| [Security](07-security.md) | What is the threat model and what is left open? |
| [Roadmap](08-roadmap.md) | What gets built in what order? |
| [Decision log](09-decisions.md) | Why this and not that? |
