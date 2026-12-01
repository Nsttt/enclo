# Architecture

This document names the parts of Enclo, the processes they run as, the
protocols between them, and the trust boundaries. [Parts](#parts) draws the
system twice, once for each kind of place sandboxes run.
[Main flows](#main-flows) draws the messages of a create and an exec.

## Parts

Enclo has three programs and one library boundary.

| Program | Runs where | Job |
| --- | --- | --- |
| `enclo` | The user's machine, and every host that runs sandboxes | One binary with three roles: the CLI, the daemon, and the MCP server |
| `enclo-shim` | Host, two processes per sandbox | A supervisor with the network stack and the policy engine, and a VM process that runs the guest through the VMM library |
| `enclo-agent` | Guest, PID 1 | Mounts the root filesystem, runs commands, moves files |

The daemon role keeps the name `enclod`. `enclo daemon` runs it, and the
systemd unit on a deployed host carries the name. It does the API,
authorization, admission, state, images, and reconciliation. `enclo-shim`
stays a separate binary because it links the VMM and, on macOS, carries the
hypervisor entitlement. `enclo` does not link the VMM, so a broken VMM
install cannot stop the CLI from starting and saying what is wrong. The
library boundary is `enclo-vmm`, the only crate that links the VMM.

Milestone 0 built `enclo-shim` and `enclo-agent` as a spike. The `enclo`
binary now holds the three roles on macOS arm64: the per-user daemon, and
the CLI and MCP server as its clients. Its sandboxes are still those of the
interim command, D34 in the [decision log](09-decisions.md), a directory
and a supervisor each, and D35 says how the daemon came to drive them. The
[roadmap](08-roadmap.md#the-interim-command) has what came before.

A **context** is a named place where sandboxes run. `local` is the user's own
machine and is the default. The other kind is a deployed host, a Linux
machine with KVM that `enclo deploy <ssh-destination>` set up and that the
user's client then targets. Every client resolves one context and sends the
same `/v1` requests to the daemon it names.

Clients reach `enclod` over HTTP on a Unix socket. They connect directly when
the context is local and through SSH when it is a deployed host.
[Client to daemon](#client-to-daemon) has the forms. A harness connects
through `enclo mcp`, a stdio command on its own machine. `enclo setup`
registers that command through the harness's own command for adding an MCP
server. Harness configuration holds no address, no certificate and no token,
so moving sandboxes to another context changes nothing in it. SDKs for
TypeScript and Python wrap the same API when they arrive. Nothing else talks
to the shim or the agent.

### On the user's own machine

This is the `local` context, where every process runs in the user's account.
The nested boxes follow the [trust boundaries](#trust-boundaries). Thick
arrows are the call path of one command, and dotted arrows are the guest's
network traffic.

```mermaid
flowchart TB
    registry["OCI registry"]
    subgraph account ["The user's account on the user's own machine"]
        harness["Agent harness<br/>Claude Code, Codex"]
        mcp["enclo mcp<br/>MCP server on stdio"]
        cli["enclo<br/>CLI"]
        daemon["enclo daemon<br/>the enclod role, one per<br/>user, started on demand<br/>API, admission, images,<br/>reconciler"]
        statedb[("state.db<br/>SQLite, WAL mode")]
        store[("Images and disks<br/>EROFS root images,<br/>ext4 disks")]
        subgraph sandbox ["One sandbox, two enclo-shim processes"]
            sup["Supervisor<br/>network stack, secrets,<br/>policy engine,<br/>DNS gateway, TLS proxy,<br/>control and agent socket"]
            subgraph vmproc ["VM process, the only one that calls the VMM"]
                vmm["VM<br/>virtio devices"]
                subgraph guest ["Guest behind Hypervisor.framework or KVM"]
                    agent["enclo-agent<br/>PID 1"]
                    workload["Workload<br/>untrusted code"]
                end
            end
        end
    end
    internet["Internet"]

    harness ==>|"MCP on stdio"| mcp
    mcp ==>|"HTTP /v1 on<br/>~/.enclo/run/enclod.sock"| daemon
    cli -->|"same requests,<br/>same socket"| daemon
    daemon -->|"intent and last known state"| statedb
    daemon -->|"pull, build, clone"| store
    daemon -->|"pulls OCI layers"| registry
    daemon ==>|"spawns with a spec file,<br/>then protobuf on<br/>the control socket"| sup
    sup -->|"starts the VM process"| vmm
    vmm -->|"opens the root image<br/>and the writable disk"| store
    sup ==>|"agent protocol,<br/>protobuf on vsock"| agent
    agent ==>|"runs"| workload
    workload -.->|"every packet,<br/>virtio-net on a socket pair"| sup
    sup -.->|"sockets the policy allows"| internet
```

`enclo mcp`, the CLI and the daemon are one `enclo` binary. Whichever client
finds no daemon on the socket starts it. The picture has no cgroup and no
host fence because this arrangement has neither. On Linux each shim process
has a seccomp filter and Landlock rules. On macOS, until a Seatbelt profile
ships, nothing confines either one. The edges of the sandbox box and the VM
process box stop nothing there, and a guest escape lands in the user's
account.

### From a laptop to a deployed host

Here the harness and `enclo mcp` stay on the laptop, and the daemon runs on a
Linux host as the `enclod` systemd unit. The requests are the same. SSH
carries them to the host's system socket. On the host both shim processes
are confined and share a cgroup, and the optional host fence sits between
the supervisor and the network.

```mermaid
flowchart TB
    subgraph laptop ["The user's laptop"]
        harness["Agent harness<br/>Claude Code, Codex"]
        mcp["enclo mcp<br/>MCP server on stdio"]
        cli["enclo<br/>CLI"]
        ssh["ssh<br/>one shared connection<br/>per host"]
    end
    subgraph host ["Deployed host, Linux x86-64 with KVM"]
        sshd["sshd<br/>the dedicated key runs<br/>the bridge command<br/>and nothing else"]
        dial["enclo dial-stdio<br/>copies bytes both ways"]
        daemon["enclo daemon --system<br/>the enclod systemd unit,<br/>user enclo<br/>socket mode 0660,<br/>group enclo"]
        subgraph sandbox ["One sandbox, two enclo-shim processes, user enclo, one cgroup"]
            sup["Supervisor<br/>network stack, secrets,<br/>policy engine,<br/>DNS gateway, TLS proxy<br/>seccomp and Landlock,<br/>keeps IP sockets"]
            subgraph vmproc ["VM process, seccomp and Landlock, no IP sockets"]
                vmm["VM<br/>virtio devices"]
                subgraph guest ["Guest behind KVM"]
                    agent["enclo-agent<br/>PID 1"]
                    workload["Workload<br/>untrusted code"]
                end
            end
        end
        fence["Host fence, optional<br/>nftables rules on sockets<br/>from the sandbox cgroups"]
    end
    internet["Internet"]

    harness ==>|"MCP on stdio"| mcp
    mcp ==>|"HTTP /v1 on<br/>stdin and stdout"| ssh
    cli -->|"same requests"| ssh
    ssh ==>|"SSH"| sshd
    sshd ==>|"runs"| dial
    dial ==>|"/run/enclo/enclod.sock"| daemon
    daemon ==>|"spawns in a cgroup,<br/>then protobuf on<br/>the control socket"| sup
    sup -->|"starts the VM process"| vmm
    sup ==>|"agent protocol,<br/>protobuf on vsock"| agent
    agent ==>|"runs"| workload
    workload -.->|"every packet,<br/>virtio-net on a socket pair"| sup
    sup -.->|"sockets the policy allows"| fence
    fence -.->|"allowed egress"| internet
```

This diagram leaves out `state.db`, the image and disk store and the
registry, which sit beside the daemon as in the first one. It also leaves
out a client on the host itself, which opens the system socket with no SSH
hop. Neither diagram draws the exposed form, HTTPS with a token on a TCP
port, which is an opt-in of milestone 3.

## Process model

Where the daemon runs depends on the context.

- **Local.** One daemon per user, on a Unix socket under `~/.enclo`. Nobody
  manages it. Any client that finds no daemon starts one, and it exits when
  no request has come for a while and no sandbox needs it. There is no
  service, no token, no certificate and no TCP port. Milestone 1 builds this
  on macOS on Apple Silicon, which D27 makes a shipped target. Linux x86-64
  with KVM gets local mode in milestone 2.
- **Deployed host.** One daemon per machine, running as the systemd unit
  `enclod` that `enclo deploy` wrote. It is the only long-lived process the
  operator manages. The target is Linux x86-64 with KVM, in milestone 2.
  Linux arm64 is not a deploy target. It has booted a guest only in a VM
  under nested virtualization on Apple Silicon, and a bare-metal run is
  still owed. A user on a deployed host who cannot open the system socket
  gets an error that names the fix. A client never starts a per-user daemon
  beside a system one.

D24 in the [decision log](09-decisions.md) records why local use is the same
daemon and not a library inside the caller.

When a client creates a sandbox, the daemon spawns one `enclo-shim` and hands
it a spec file. That process is the supervisor. It starts a second process
from the same binary, the VM process, which loads the VMM library,
configures the VM, and enters the guest. From that moment the pair is the
sandbox. The supervisor's exit is the sandbox's exit. The VM process's exit
status says nothing about how the guest ended. The
[runtime document](02-sandbox-runtime.md#what-the-shims-exit-tells-you)
explains why, and what the supervisor and the daemon rely on instead.

This is the containerd shim model, and we copy it for the same reasons.

- A VMM crash takes down one sandbox.
- On Linux the kernel can confine each shim process with its own seccomp
  filter and Landlock rules, and on a system install with a cgroup per
  sandbox. macOS has none of the three. The
  [runtime document](02-sandbox-runtime.md#confinement) says what each
  platform gets.
- The daemon can restart without touching running VMs. On start it scans the
  sandbox directories, reconnects to each supervisor's control socket, and
  compares what it finds against the database. A per-user daemon leans on
  this harder than a service does. No service manager restarts it after a
  crash, so the next client call starts a new one, and an upgrade replaces it
  under running sandboxes.
- A sandbox keeps the shim version it started with. Upgrading the daemon never
  swaps a VMM under a running guest.

The shim is two processes for two reasons. The supervisor survives the VMM's
`_exit`, so a process is left to say how the guest ended and to enforce the
time to live when no daemon is running. And the process a guest escape lands
in holds no secret in its memory and makes no policy decision. What the
second reason is worth depends on the platform. On Linux a seccomp filter
denies the VM process IP sockets, so an escaped guest still reaches the
network only through the supervisor's stack. On macOS no such filter exists.
Unless a Seatbelt profile ships there, the split contains nothing, and a
guest escape lands in the user's account. D28 records the choice.

The split inverted milestone 0, where `enclo-shim vm` held the network stack
and entered the VMM in the same process. It is built since D34: the
supervisor, `enclo-shim serve` or the one-shot `enclo-shim run`, holds the
agent session, the network stack and the console, and `enclo-shim vm` runs
the VMM and nothing else. On an M1 Max boot to ready and throughput did not
change, about 142 ms and 930 MB/s each way. No seccomp filter or Seatbelt
profile ships yet, so on both platforms the split contains nothing so far.

The VMM's 1.19 release makes one process per VM close to mandatory anyway.
The call that starts the VM takes over the calling process and returns only
when the guest exits. The newer builder API on the VMM's main branch can pause
and resume a VM through a handle. We still want the process boundary for
confinement.

## Three protocols

| Link | Transport | Encoding | Stability |
| --- | --- | --- | --- |
| Client to daemon | HTTP on a Unix socket, reached directly or through SSH. HTTPS on TCP when a listener is configured, from milestone 3. WebSocket for streams from milestone 2 | JSON, described by OpenAPI 3.1 | Public, versioned under `/v1` |
| Daemon to shim | Unix socket in the sandbox directory, held by the supervisor | Length-prefixed protobuf | Private, daemon supports the current and previous version |
| Shim to agent | virtio-vsock, mapped by the VMM to a Unix socket the supervisor listens on | Length-prefixed protobuf, multiplexed streams | Private, capability negotiation at connect |

Daemon to shim is built, as the control socket of D34: frames of one JSON
object or raw bytes, defined in `enclo-ctl`, not protobuf. Its `status` and
`shutdown` requests are frozen, so a newer daemon still stops a supervisor
an older one started.

The public API is JSON because operators debug with `curl` and because SDK
generators handle OpenAPI well. The two private links use protobuf because both
ends are ours, the messages carry byte streams, and schema evolution matters
more than readability.

### Client to daemon

The requests are the same in every form. What carries them differs.

| Form | Carrier | Who gets in | Arrives |
| --- | --- | --- | --- |
| Local | The per-user socket, `~/.enclo/run/enclod.sock` | The user the daemon runs as | Milestone 1 |
| Deployed host | The system socket, `/run/enclo/enclod.sock`, reached through `ssh <destination> enclo dial-stdio`. That command copies its standard input and output to the socket | Whoever SSH admits as a user that may open the socket | Milestone 2 |
| Exposed | HTTPS on a TCP port that `enclo remote expose` opens | Whoever holds a token | Milestone 3 |

The local form needs no setup. `enclo`, `enclo mcp` or any other client that
finds no socket takes a lock, starts `enclo daemon` detached from itself, and
connects. Two clients that race get one daemon.

SSH is the first remote transport. Encryption and host authentication are
SSH's, the host opens no port for Enclo, and the user handles no certificate
and no token. `enclo deploy` makes the new host the current context, so the
next client reaches it with no further step. By default it also installs a
dedicated key that the host's SSH server lets run the bridge command and
nothing else. A client on the deployed host itself opens the system socket
directly. D25 records the choice of transport.

The exposed form is for clients that cannot use SSH. Tokens, roles, TLS and
the TCP listener arrive with it and exist nowhere before it.

A client resolves its context once, when it starts. `enclo mcp` therefore
keeps the context it started with, and `enclo use` or a deploy in another
terminal affects only sessions that start later. A sandbox ID never changes
machine under a running session. A client whose context cannot be reached
fails with an error that names the context. It never falls back to another
one.

These documents assume the client of a deployed host is the user's laptop. A
harness on the deployed host itself works at no extra cost, through the
system socket. A third machine, such as a CI runner, would need a command
that enrols a second client, and none is planned yet. Which of the three the
owner means is in the roadmap's
[open questions](08-roadmap.md#open-questions).

## What the daemon owns

- **API server.** Routing and authorization. In milestones 1 and 2
  authorization is the socket's file permissions plus the peer's user ID.
  Tokens, roles and rate limits arrive in milestone 3 with the exposed form.
- **Admission.** Checks a create request against host capacity before any
  process starts, and against project quotas once projects exist.
- **State store.** SQLite in WAL mode. It records what should exist.
- **Reconciler.** Compares the database against live shims every few seconds
  and on every shim event. It enforces idle timeouts, records the stops a
  supervisor made at the hard time to live, marks sandboxes that crashed or
  were lost to a host restart, and removes orphans.
- **Image manager.** Pulls OCI images and builds read-only root images.
- **Volume and snapshot manager.** Creates, clones, and deletes disk files.
- **Event log.** Every state change and every admin action, kept for audit and
  streamed to clients.
- **Metrics.** A Prometheus endpoint.

## What the shim owns

The supervisor owns almost all of it.

- The userspace TCP/IP stack that terminates all guest traffic.
- The network policy engine, the DNS gateway, and the TLS proxy.
- Secret values, in memory, for the life of the sandbox.
- The control socket the daemon connects to.
- The agent socket, the vsock connection to the agent behind it, and the
  multiplexing of exec streams.
- A ring buffer of output for each exec, which clients read by offset.
- The hard time to live. The supervisor stops the guest at the deadline
  whether or not a daemon is running.
- The console log. The supervisor drains the guest's console through a pipe
  and caps the size of the file.
- Counters for CPU, memory, disk, and network.

The VM process owns the rest.

- The VM and its devices.
- The disk images, one end of the socket pair that is the guest's network
  link, and the writing end of the console pipe.

Both run from the one `enclo-shim` binary. The supervisor never calls
the VMM.

The supervisor holds secrets and makes policy decisions so that a daemon
restart never opens a window with no enforcement. They sit in the supervisor
and not in the VM process because the VM process is where a guest escape
lands. On Linux that process is also denied IP sockets. On macOS nothing
stops an escaped VM process from opening a socket itself or reading the
user's files, unless the Seatbelt profile ships.

## What the agent owns

Very little, by design. It mounts filesystems, starts processes, relays their
streams, and reads and writes files. It runs inside the guest and so cannot be
trusted. Losing the agent means losing convenience, never isolation.

## Trust boundaries

There are four, from outside in. In the two diagrams under [Parts](#parts)
the first is the edge of the account box locally and the SSH hop to a
deployed host. The second is the edge of the sandbox box, the third the edge
of the guest box, and the fourth the dotted arrows.

1. **Client to API.** This boundary has three forms, one for each way of
   reaching the daemon.
   - **Local.** File permissions plus the peer's user ID. `~/.enclo` has mode
     0700 and the socket 0600, and the daemon accepts a peer only when its
     user ID is the daemon's own. That keeps other users of the machine out.
     It does not separate the user's own processes. Every process of that
     user that can open the socket is an administrator of the user's
     sandboxes, and the harness is one of them. Local mode protects the
     machine from code in a sandbox. It does not protect a sandbox from the
     harness.
   - **Deployed host.** SSH, then the permissions of the system socket. SSH
     decides who logs in. The socket has mode 0660 and group `enclo`, and
     `enclo deploy --grant <user>` adds a user to that group. The daemon
     sees the Unix user the connection arrived as. This path has no role
     narrower than full access, so whoever copies the dedicated key from the
     laptop can create sandboxes on the host. The key gets them no shell.
   - **Exposed.** TLS and bearer tokens, from milestone 3. A token belongs to
     one project and one role.
2. **Daemon to shim.** On a deployed Linux host both shim processes run as
   the unprivileged `enclo` user, each with a seccomp filter and Landlock
   rules. Under a per-user daemon they run as the logged-in user, with the
   same filter and rules on Linux and with neither on macOS. The daemon
   treats a shim as semi-trusted. A compromised shim controls one sandbox and
   can lie about its metrics.
3. **Shim to guest.** The hardware virtualization boundary, which is KVM on
   Linux and Hypervisor.framework on macOS. This is the one that matters. The
   guest sees virtio devices and nothing else. An escape through it lands in
   the VM process. On Linux that process is confined. On macOS, until a
   Seatbelt profile ships, an escape lands in the user's account.
4. **Guest to network.** Every packet the guest sends ends in the
   supervisor's stack. The supervisor decides whether to open a real socket.

The [security document](07-security.md) walks each boundary and names what
crosses it.

## Main flows

Creating a sandbox and running a command touches every part. The
[sequence diagram](#create-and-exec-sequence) below draws the messages. In
words:

1. A harness starts `enclo mcp`. It resolves its context and answers the
   harness's `initialize` and `tools/list` requests without contacting the
   daemon, because a harness gives a server only seconds to start. On the
   first tool call it connects. If the context is local and no daemon is
   running, it starts one.
2. The client posts a sandbox spec. The daemon checks who is on the socket,
   checks capacity, and writes a row in state `creating`.
3. The image manager returns a cached root image or pulls and builds one.
4. The daemon creates the sandbox directory, a writable disk, and the spec
   file, then spawns the supervisor. On a system install on Linux it spawns
   it in the sandbox's cgroup.
5. The supervisor starts the VM process, which configures the VMM and boots.
   The agent mounts the root, connects back over vsock, and reports ready.
   The daemon marks the row `running`.
6. The client posts an exec. The daemon forwards it to the supervisor, the
   supervisor to the agent. Output collects in the supervisor's ring buffer,
   and the client reads it by offset over plain HTTP. From milestone 2 a
   WebSocket can stream it.

A command can run longer than a harness lets one tool call take. The MCP
`run` tool waits a bounded time, returns an exec ID with the output so far,
and accepts that ID to continue.
[Exec sessions](02-sandbox-runtime.md#exec-sessions) has the reasons.

### Create and exec sequence

The diagram follows one harness session from the start of `enclo mcp` to the
exit code of a command that outlasts the first wait. `enclo mcp` reaches the
daemon on the per-user socket in the local context and through SSH on a
deployed host. The messages are the same in both.

```mermaid
sequenceDiagram
    participant H as Harness
    participant M as enclo mcp
    participant D as Daemon
    participant S as Supervisor
    participant V as VM process
    participant A as enclo-agent

    H->>M: start on stdio,<br/>initialize, tools/list
    M->>M: resolve the context
    M-->>H: answers, daemon<br/>not contacted

    Note over H,A: Create
    H->>M: tools/call create
    opt local context and no daemon running
        M->>D: start enclo daemon,<br/>wait for GET /v1/node
    end
    M->>D: POST /v1/sandboxes
    D->>D: check who is on the<br/>socket and capacity,<br/>write row creating
    D->>D: root image from the<br/>cache, or pull and build
    D->>D: make sandbox directory,<br/>writable disk, spec file
    D->>S: spawn enclo-shim with<br/>the sandbox directory
    S->>S: read spec, bind control<br/>socket and agent socket
    S->>V: start, with one end<br/>of the socket pair and<br/>of the console pipe
    Note over S,V: each process applies<br/>its own confinement
    S->>S: start the network stack
    V->>A: configure the VMM, boot<br/>the guest, agent is PID 1
    Note over S,A: one vsock connection, carried by the VM process
    A->>S: hello, protocol version and capabilities
    S->>A: configure, network, mounts, env
    A-->>S: ready, root mounted and network up
    S-->>D: sandbox ready, on<br/>the control socket
    D->>D: mark row running
    D-->>M: sandbox in state running
    M-->>H: sandbox ID, context,<br/>guest architecture

    Note over H,A: Run one command
    H->>M: tools/call run<br/>with a command
    M->>D: POST /v1/sandboxes/{id}/run
    D->>S: start exec
    S->>A: exec.start on a new stream
    A-->>S: exec.output
    Note over S: ring buffer keeps the last<br/>megabyte of output per exec
    S-->>D: output so far
    D-->>M: exec ID, output so far,<br/>next offset
    M-->>H: exec ID, output so far,<br/>after about 45 seconds
    A-->>S: more exec.output, then exec.exit
    loop until a result carries an exit code
        H->>M: tools/call run with the<br/>exec ID and no command
        M->>D: GET .../output?offset=N
        D->>S: read the buffer<br/>from offset N
        S-->>D: bytes after N, exit code<br/>once the process ended
        D-->>M: output, next offset,<br/>exit code if it ended
        M-->>H: output since the last<br/>call, exit code if it ended
    end
```

If the command ends inside the first wait, the first result carries the exit
code and the loop never runs. The diagram leaves out the progress reports of
an image pull, a create that returns while the sandbox is still `creating`,
the cgroup the supervisor starts in on a system install on Linux, and the
WebSocket stream of milestone 2. A harness can skip the create call, because
`run` with no sandbox ID creates the session's sandbox on first use, as the
[API document](05-control-plane-api.md#mcp-server) says.

## Repository layout

```
crates/
  enclo-api       request and response types, generated OpenAPI, client connector
  enclo-daemon    the daemon role, enclod, as a library, and the sandboxes
                  of one machine it runs: their directories, supervisors,
                  execs and file transfers
  enclo-store     SQLite schema, migrations, queries
  enclo-ctl       the control protocol between a client of a sandbox and
                  its supervisor
  enclo-tar       tar streams, and the extractor that trusts nothing in them
  enclo-shim      the per-sandbox supervisor and VM process, its own binary
  enclo-vmm       the only crate that links the VMM
  enclo-net       network stack, policy engine, DNS gateway, TLS proxy
  enclo-image     OCI pull, layer cache, root image build
  enclo-proto     agent and shim protocols
  enclo-agent     guest init
  enclo-cli       the enclo binary: CLI, daemon, and MCP server
  enclo-mcp       MCP server, as a library
sdk/
  typescript/
  python/
guest/            system image build, kernel config
packaging/        release layout, Homebrew formula, install script,
                  systemd unit, entitlements
examples/         spec files
scripts/          exit tests and benchmarks
docs/
```

After milestone 0 the workspace held `enclo-shim`, `enclo-vmm`, `enclo-net`,
`enclo-proto`, and `enclo-agent`. Each of the five says in its top-level
comment what the spike left out. The interim command of D32 and D34 added
`enclo-cli`, `enclo-ctl` and `enclo-tar`. The others arrive with the
milestone that needs them.

The code that runs a sandbox on this machine was written for the interim
command, inside `enclo-cli`: the sandbox directories, booting and stopping a
supervisor, execs and their output, tar in and out. The daemon runs
sandboxes the same way, so that code moved into `enclo-daemon` as it was,
one module per file, and the MCP server moved into `enclo-mcp`. A separate
crate for it alone would have been a seventh crate in the one binary with
no user but the daemon.

`enclo-cli`, `enclo-daemon`, `enclo-mcp`, `enclo-api`, `enclo-store` and
`enclo-image` link into the one `enclo` binary. A client that starts the
daemon from its own executable cannot pick up a mismatched sibling, and there
is one file fewer to install and sign. `enclo-daemon` and `enclo-mcp` stay
library crates, so a separate daemon binary remains possible. The client
connector in `enclo-api` resolves the context, connects over the Unix socket
or through SSH, and starts a local daemon when none is running. The daemon
finds `enclo-shim` by a path relative to its own executable, after resolving
symbolic links.

`packaging/` describes a release, and a release is self-contained. It holds
`enclo`, `enclo-shim`, the project's own builds of the VMM and the guest
kernel library, the system image, the Wolfi root image that every new
sandbox boots unless it names another (D40), a pinned `mkfs.erofs`, and one
writable-disk template. The shim finds its two libraries by a path
relative to itself, so no install step writes an absolute path into it. D29
records that, and it supersedes D21. The CLI checks a release tarball
against a signed checksum manifest, with the public key compiled in.

On macOS the release installs under the Homebrew formula's `libexec`, because
Homebrew's own formula for the VMM owns the same file names in its `lib`
directory. On first use the versioned shim, both libraries and the system
image are copied to `~/.enclo/dist/<version>/`, and sandboxes run from there.
A later `brew upgrade` then cannot remove files a running sandbox pinned. The
Linux release, its install script and the systemd unit arrive in milestone 2
with `enclo deploy`, which is the first deploy path. deb and rpm packages
are not built. A container image with a compose file is recorded in D26 as a
later deploy path, with what it would buy and cost.
[Operations](06-operations.md) has the install details.

Shipping the project's own guest kernel library means shipping a Linux
kernel and the source that goes with it. No upstream macOS binary of that
library exists, so release CI builds that kernel. Whether to bundle at all
is in the roadmap's [open questions](08-roadmap.md#open-questions), awaiting
the owner.

`enclo-vmm` is meant to expose a small trait: configure, boot, pause, resume,
shut down. The VMM's C API changed shape between the 1.19 release and its main
branch, and it will change again. One crate absorbs that. Today the crate is a
configuration struct and one function, because there is one VMM and the
release it targets cannot pause. No VMM type leaves the crate, which is
the property the trait was for.

## Technology choices

| Choice | Pick | Reason |
| --- | --- | --- |
| Language | Rust | The VMM, smoltcp, and the OCI crates are Rust. The agent must be a small static binary |
| VMM | A VMM linked as a library, pinned per release | See the [overview](00-overview.md#why-this-vmm) |
| State | SQLite, WAL mode | One file, no service, good enough for thousands of sandboxes |
| HTTP | axum and hyper | Mature, and WebSocket support is built in |
| Remote transport | SSH to the daemon's Unix socket | The user already has it. No listener, certificate or token to set up |
| Network stack | smoltcp | Userspace, no tap device, no root |
| TLS | rustls | No OpenSSL in the shim |
| Root images | EROFS | Read-only, compressed, shared between sandboxes |
| Async runtime | tokio | The crates above assume it. The milestone 0 network stack does not use it yet, see the [decision log](09-decisions.md) |

## What multi-host would change

Not much in the data model, which is why it can wait. Every sandbox, volume,
and image row carries a `node_id`. With one host there is one node. A later
controller would schedule across nodes and proxy API calls to the daemon that
owns each sandbox. The shim, agent, storage, and network designs do not change.

A context is not a node. A context is a client's choice of which daemon to
talk to. A node is a row in one daemon's database. Scheduling across nodes
would sit behind a single context.
