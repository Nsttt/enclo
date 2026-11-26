# Roadmap

Six milestones lead to 1.0. Each has an exit test that someone outside the
project could run. No dates. The order matters more than the calendar, and the
first milestone can change everything after it.

## Milestone 0: prove the boot path

The design rests on a few assumptions about libkrun that nobody has tested in
this shape. Test them before writing a daemon.

Build a throwaway `enclo-shim` that boots one VM from three block devices with
the agent as init, and an agent that answers one exec over vsock.

Questions it must answer:

- Does `krun_set_root_disk_remount` boot a block device root with our init, or
  does libkrun's own init get in the way?
- Does libkrunfw's stock kernel include EROFS, overlayfs, and ext4? If not,
  how much work is our own build?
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

The exit test passes on macOS arm64. `make m0` runs it from a clean checkout,
and the [repository README](../../README.md) lists the prerequisites. The
Linux x86-64 half has not been run yet. Nothing found so far threatens the
design, and the fallback VMM is not needed.

Measured on an Apple M4 Max with macOS 26, libkrun 1.19.4, and libkrunfw 5.5.0,
whose guest kernel is Linux 6.12.91, in a release build. `scripts/m0-bench.py`
reproduces every number.

| Question | Answer on macOS arm64 | Detail |
| --- | --- | --- |
| Does `krun_set_root_disk_remount` boot a block root with our init? | Yes. libkrun's own init still runs first, then execs ours as PID 1 | [Sandbox runtime](02-sandbox-runtime.md#boot-path) |
| Does the stock libkrunfw kernel have EROFS, overlayfs, ext4? | Yes, all three built in, seen in the running arm64 guest. The x86-64 config of the same release enables the same options. No kernel build needed. EROFS has LZ4 only and needs 4 KiB blocks | [Storage](03-storage.md#what-the-guest-kernel-supports) |
| Does virtio-net over a socket pair into smoltcp carry real traffic? | Yes. 1.4 GB/s each way to a server on the host, and about three quarters of the host's own rate on a 395 MB download over the internet | [Networking](04-networking.md#measured) |
| How long from process start to the agent's hello? | 91 ms median, 101 ms at the 90th percentile, over 50 boots. Bare metal only | [Sandbox runtime](02-sandbox-runtime.md#boot-time-budget) |
| Does the same code boot on Apple Silicon? | Yes, once the binary is signed with the hypervisor entitlement | [Operations](06-operations.md#requirements) |
| Which system calls does a running VMM need? | Not answered. This needs the Linux run. What we learned is when the filter has to go on | [Security](07-security.md#shim-confinement) |

Three things came out differently from what these documents assumed. Each is
recorded in the [decision log](09-decisions.md), entries D13 to D20.

- The shim's exit status carries no information. libkrun ends the process with
  status 0 when the guest stops, including when the guest died during boot.
- `krun_get_shutdown_eventfd` only exists on macOS arm64 builds of libkrun.
  A clean stop goes through the agent on every platform.
- A destination the policy refuses by address can be refused at the SYN, so
  the guest sees a connection refused, not one that opens and then resets.

### What the Linux run still needs

A Linux x86-64 machine with `/dev/kvm`, libkrun 1.19.x, libkrunfw 5.x,
`erofs-utils`, `e2fsprogs`, `strace`, and a Rust toolchain with the
`x86_64-unknown-linux-musl` target. Then:

1. `make m0`. The exit test, unchanged.
2. `scripts/m0-bench.py boot` and `scripts/m0-bench.py net`, for the Linux
   columns in the tables these results came from. If the machine is itself a
   VM, that boot number is the nested one, and a bare metal number is still
   owed.
3. `scripts/m0-bench.py syscalls`, for the seccomp question.

All crates already compile for `x86_64-unknown-linux-gnu`, and the agent links
for `x86_64-unknown-linux-musl`. None of that code has run on Linux yet. The
`syscalls` subcommand was written on macOS and has never been executed.

## Milestone 1: one host, end to end

The smallest thing that is useful to its author.

- `enclod` with SQLite, the reconciler, and shim adoption after restart.
- Sandbox create, list, stop, start, remove. Time to live and idle timeout.
- Exec with streams, detach and reattach, and `run`.
- Files API.
- OCI pull and EROFS build, with the cache.
- Tokens with a single role. One implicit project.
- Network policies `none`, `public`, and `open`, the floor, CIDR rules, and the
  DNS gateway with rebinding protection.
- The CLI and the MCP server.
- Shim confinement: seccomp, Landlock, cgroups.

**Exit test.** A coding agent on a laptop uses the MCP server to create a
sandbox on another machine, clone a repository, run its tests, and remove the
sandbox. Restarting `enclod` mid-run does not interrupt the tests.

## Milestone 2: manageable

The milestone that makes it something another person can run.

- Projects, roles, and quotas.
- `enclo apply` and `enclo diff`.
- Metrics, the dashboard, alert rules, structured logs, events.
- `enclo doctor`, `enclo backup`, `enclo host fence`.
- deb, rpm, and container packaging. Signed releases.
- Upgrade tests in CI: start sandboxes on version N, upgrade to N+1, verify
  they survive and stay controllable.
- TypeScript and Python SDKs.
- A documentation site with a quickstart, an operator guide, and API
  reference.

**Exit test.** Someone who has never seen the project installs it from the
package on a fresh VM, follows the quickstart, and has a working sandbox and a
Grafana dashboard in fifteen minutes.

## Milestone 3: network policy that holds

- Domain rules with address pinning and the SNI check.
- TLS inspection with a per-sandbox CA.
- Secret brokering.
- Published ports with authenticated preview URLs.
- Egress limits and byte budgets.
- The decision log and `enclo net log`.
- A test suite of bypass attempts that runs in CI: hard-coded addresses, DNS
  rebinding, domain fronting, DNS over HTTPS, IPv6 literals, oversized frames.

**Exit test.** The bypass suite passes. A sandbox with an inspected rule for
one API can call that API with a brokered key and cannot send the key, or
anything else, to any other host.

## Milestone 4: state that lasts

- Volumes.
- Disk snapshots and templates.
- Warm pools.
- The garbage collector and `enclo storage` commands.
- Pause and resume, once a libkrun release has the handle API.
- Opt-in host mounts.

**Exit test.** A template with a project's dependencies installed starts a
ready sandbox in under 300 ms on bare metal, fifty times in a row, and the
image store stays under its configured size for a week of churn.

## Milestone 5: 1.0

- API freeze under `/v1` and a written compatibility promise.
- An independent security review, with findings fixed or documented.
- Per-sandbox user IDs for shims.
- OIDC login and a read-mostly web console.
- arm64 hosts at the same test level as x86-64.
- A governance document and a second maintainer.

**Exit test.** The review is published. Two unrelated people run it in anger
for a month and their bug reports are boring.

## After 1.0

Ordered by how often people are likely to ask.

1. Multi-host: a controller that schedules across nodes.
2. Live snapshots and fork, when the VMM supports them upstream.
3. GPU passthrough.
4. A network namespace per shim through a small privileged helper.
5. Windows hosts through WHP, if libkrun's support matures.

## Risks

| Risk | Likelihood | What we do |
| --- | --- | --- |
| libkrun cannot boot the layout we want | Low. It boots on macOS arm64, and Linux x86-64 is untested | Finish milestone 0 on Linux. The VMM sits behind one crate |
| libkrun's C API keeps changing | High. Main already differs from 1.19 | Pin a release. One crate touches it |
| We end up maintaining a libkrunfw kernel fork | Low. The stock kernel has every filesystem we need | Accept it if a later feature needs one. Keep the config small and rebase on upstream releases |
| TLS inspection breaks real tools | High | Inspection is per rule and off by default. The decision log says why a connection failed |
| A VMM escape is found in libkrun | Low per year, high impact | Shim confinement and the fence. Fast patch releases. `--outdated` reporting |
| Scope grows into a platform | High | The non-goals list. One host until 1.0 |
| One maintainer | Certain at the start | Milestone 2's exit test is about a stranger succeeding. Milestone 5 requires a second maintainer |

## Open questions

These need an answer before the milestone that depends on them.

1. Is `mkfs.erofs` in tar mode good enough for all OCI layer quirks, or do we
   need our own flattening step in front of it? Milestone 1.
2. Should the daemon-to-shim protocol be gRPC over the Unix socket after all,
   for the tooling? Milestone 1.
3. Do we expose the Microsandbox or E2B SDK shapes as compatibility layers, or
   only resemble them? Milestone 2.
4. Where does the per-sandbox CA key live if a shim restarts? Today a shim
   never restarts without its guest, so memory is enough. Milestone 3.
5. Can warm pools be made safe when sandboxes differ in policy and secrets?
   Probably by applying those at claim time. Milestone 4.
6. Does the network stack stay a plain thread around `poll(2)`, as in the
   milestone 0 spike, or move onto tokio with the rest of the shim? The spike
   is fast enough either way. Milestone 1.
7. libkrun's init runs before ours and costs a virtual filesystem device. Is
   it worth replacing with `krun_disable_implicit_init` and our own entry
   point, to drop a step from the boot? Milestone 4, with warm pools.

## Project practices

- **License.** Apache-2.0. Contributions under the Developer Certificate of
  Origin, with no contributor license agreement.
- **Releases.** Semantic versioning. Before 1.0, minor versions may break the
  API and the changelog says how. Patch releases are for fixes only.
- **Decisions.** Anything that changes a document in this directory goes
  through a pull request that edits the document. The
  [decision log](09-decisions.md) records the reasoning.
- **Testing.** Unit tests everywhere. An integration suite that boots real VMs
  on a KVM runner. The bypass suite from milestone 3. Upgrade tests from
  milestone 2.
- **Support.** The two most recent minor versions get security fixes.
