# Architecture

Diagram: [system architecture](README.md#diagrams).

## Parts

Enclo has four programs and one library boundary.

| Program | Runs where | Job |
| --- | --- | --- |
| `enclod` | Host, one per machine | API, auth, admission, state, images, reconciliation |
| `enclo-shim` | Host, one per sandbox | Runs the VM through libkrun, the network stack, and the policy engine |
| `enclo-agent` | Guest, PID 1 | Mounts the root filesystem, runs commands, moves files |
| `enclo` | Anywhere | CLI for operators and developers |

Clients reach `enclod` over HTTPS. SDKs for TypeScript and Python and an MCP
server wrap the same API. Nothing else talks to the shim or the agent.

## Process model

`enclod` is the only long-lived process the operator manages. When a client
creates a sandbox, the daemon spawns one `enclo-shim` and hands it a spec file.
The shim loads libkrun, configures the VM, and enters the guest. From that
moment the shim is the sandbox. Its exit is the sandbox's exit. Its exit
status, though, says nothing about how the guest ended. The
[runtime document](02-sandbox-runtime.md#what-the-shims-exit-tells-you)
explains why, and what the daemon relies on instead.

This is the containerd shim model, and we copy it for the same reasons.

- A VMM crash takes down one sandbox.
- The kernel can confine each shim with its own cgroup, seccomp filter, and
  Landlock rules.
- The daemon can restart without touching running VMs. On start it scans the
  runtime directory, reconnects to each shim's control socket, and compares what
  it finds against the database.
- A sandbox keeps the shim version it started with. Upgrading the daemon never
  swaps a VMM under a running guest.

libkrun's 1.19 release makes one process per VM close to mandatory anyway.
`krun_start_enter` takes over the calling process and returns only when the
guest exits. The newer builder API on libkrun's main branch can pause and resume
a VM through a handle. We still want the process boundary for confinement.

## Three protocols

| Link | Transport | Encoding | Stability |
| --- | --- | --- | --- |
| Client to daemon | HTTPS, WebSocket for streams | JSON, described by OpenAPI 3.1 | Public, versioned under `/v1` |
| Daemon to shim | Unix socket in the sandbox runtime directory | Length-prefixed protobuf | Private, daemon supports the current and previous version |
| Shim to agent | virtio-vsock, mapped to a Unix socket by libkrun | Length-prefixed protobuf, multiplexed streams | Private, capability negotiation at connect |

The public API is JSON because operators debug with `curl` and because SDK
generators handle OpenAPI well. The two private links use protobuf because both
ends are ours, the messages carry byte streams, and schema evolution matters
more than readability.

## What the daemon owns

- **API server.** Routing, authentication, authorization, rate limits.
- **Admission.** Checks a create request against project quotas and host
  capacity before any process starts.
- **State store.** SQLite in WAL mode. It records what should exist.
- **Reconciler.** Compares the database against live shims every few seconds
  and on every shim event. It enforces time to live and idle timeouts, marks
  crashed sandboxes, and removes orphans.
- **Image manager.** Pulls OCI images and builds read-only root images.
- **Volume and snapshot manager.** Creates, clones, and deletes disk files.
- **Event log.** Every state change and every admin action, kept for audit and
  streamed to clients.
- **Metrics.** A Prometheus endpoint.

## What the shim owns

- The libkrun VM and its devices.
- The userspace TCP/IP stack that terminates all guest traffic.
- The network policy engine, the DNS gateway, and the TLS proxy.
- Secret values, in memory, for the life of the sandbox.
- The vsock connection to the agent and the multiplexing of exec streams.
- A ring buffer of output for each detached exec.
- Counters for CPU, memory, disk, and network.

The shim holds secrets and makes policy decisions so that a daemon restart never
opens a window with no enforcement.

## What the agent owns

Very little, by design. It mounts filesystems, starts processes, relays their
streams, and reads and writes files. It runs inside the guest and so cannot be
trusted. Losing the agent means losing convenience, never isolation.

## Trust boundaries

There are four, from outside in.

1. **Network to API.** TLS and bearer tokens. A token belongs to one project.
2. **Daemon to shim.** The shim runs as an unprivileged user with a seccomp
   filter and Landlock rules. The daemon treats a shim as semi-trusted. A
   compromised shim controls one sandbox and can lie about its metrics.
3. **Shim to guest.** The KVM boundary. This is the one that matters. The guest
   sees virtio devices and nothing else.
4. **Guest to network.** Every packet the guest sends ends in the shim's stack.
   The shim decides whether to open a real socket.

The [security document](07-security.md) walks each boundary and names what
crosses it.

## Main flows

Creating a sandbox and running a command touches every part. The
[create and exec sequence diagram](README.md#diagrams) shows it.
In words:

1. The client posts a sandbox spec. The daemon authenticates the token, checks
   quota, and writes a row in state `creating`.
2. The image manager returns a cached root image or pulls and builds one.
3. The daemon creates the sandbox directory, a writable disk, and the spec
   file, then spawns the shim in the sandbox's cgroup.
4. The shim configures libkrun and boots. The agent mounts the root, connects
   back over vsock, and reports ready. The daemon marks the row `running`.
5. The client posts an exec. The daemon forwards it to the shim, the shim to
   the agent. Output flows back the same way over a WebSocket.

## Repository layout

```
crates/
  enclo-api       request and response types, generated OpenAPI
  enclo-daemon    enclod
  enclo-store     SQLite schema, migrations, queries
  enclo-shim      the per-sandbox process
  enclo-vmm       the only crate that links libkrun
  enclo-net       network stack, policy engine, DNS gateway, TLS proxy
  enclo-image     OCI pull, layer cache, root image build
  enclo-proto     agent and shim protocols
  enclo-agent     guest init
  enclo-cli       enclo
  enclo-mcp       MCP server
sdk/
  typescript/
  python/
guest/            system image build, kernel config
packaging/        deb, rpm, container image, systemd units
examples/         spec files
scripts/          exit tests and benchmarks
docs/
```

After milestone 0 the workspace holds `enclo-shim`, `enclo-vmm`, `enclo-net`,
`enclo-proto`, and `enclo-agent`. The others arrive with the milestone that
needs them. Each of the five says in its top-level comment what the spike
left out.

`enclo-vmm` is meant to expose a small trait: configure, boot, pause, resume,
shut down. libkrun's C API changed shape between the 1.19 release and its main
branch, and it will change again. One crate absorbs that. Today the crate is a
configuration struct and one function, because there is one VMM and the
release it targets cannot pause. No libkrun type leaves the crate, which is
the property the trait was for.

## Technology choices

| Choice | Pick | Reason |
| --- | --- | --- |
| Language | Rust | libkrun, smoltcp, and the OCI crates are Rust. The agent must be a small static binary |
| VMM | libkrun, pinned per release | See the [overview](00-overview.md#why-libkrun) |
| State | SQLite, WAL mode | One file, no service, good enough for thousands of sandboxes |
| HTTP | axum and hyper | Mature, and WebSocket support is built in |
| Network stack | smoltcp | Userspace, no tap device, no root |
| TLS | rustls | No OpenSSL in the shim |
| Root images | EROFS | Read-only, compressed, shared between sandboxes |
| Async runtime | tokio | The crates above assume it. The milestone 0 network stack does not use it yet, see the [decision log](09-decisions.md) |

## What multi-host would change

Not much in the data model, which is why it can wait. Every sandbox, volume,
and image row carries a `node_id`. With one host there is one node. A later
controller would schedule across nodes and proxy API calls to the daemon that
owns each sandbox. The shim, agent, storage, and network designs do not change.
