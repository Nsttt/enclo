# Control plane and API

This document describes what a client sees: the resources, the HTTP API, who
may do what, the database behind it, and the clients that ship with it.

The API is the same wherever the daemon runs. On the user's own machine a
per-user daemon serves it, and clients start that daemon on demand. On a
deployed host the `enclod` systemd unit serves it. Both are the daemon role of
the one `enclo` binary. What differs is who is let in and what carries the
bytes, and [Authentication](#authentication) covers both.

Part of it is built. The per-user daemon serves `/v1` on its socket, with
the sandboxes, exec, files, logs and node routes of milestone 1, and the
`enclo` command and `enclo mcp` are its clients. [What is built](#what-is-built)
says where it differs from this document. Each part below names the
milestone it arrives in.

## Resources

| Resource | What it is | Scope |
| --- | --- | --- |
| Project | A namespace with quotas. Everything below belongs to one | Instance |
| Token | A credential bound to one project and one role. Arrives in milestone 3 | Project |
| Sandbox | A microVM and its disks | Project |
| Exec | A process started in a sandbox | Sandbox |
| Image | A cached root image, shared by all projects | Instance |
| Template | A named snapshot with a default spec | Project |
| Snapshot | A captured writable disk | Project |
| Volume | A persistent disk | Project |
| Secret | An encrypted value with host bindings | Project |
| Network policy | A named rule list | Project or instance |
| Event | An immutable record of a change | Project |
| Node | A host running `enclod`. One, for now | Instance |

A small instance has one project and never thinks about it. The model exists so
that "the CI harness" and "my experiments" can have separate quotas, secrets,
and policies on the same box without a second install. Milestones 1 and 2
have exactly one project, fixed in the code. Projects, roles, and quotas
arrive in milestone 3.

A context is not in this table. It is a name on the client for a place
sandboxes run, which is `local` or a deployed host, and the daemon never sees
it. [Clients](#clients) describes contexts.

## API shape

HTTP with JSON bodies under `/v1`. An OpenAPI 3.1 document is generated from
the Rust types and checked into the repository. A pull request that changes the
API changes that file, and reviewers can see it.

```
POST   /v1/sandboxes                          create
GET    /v1/sandboxes                          list, filter by state and label
GET    /v1/sandboxes/{id}
DELETE /v1/sandboxes/{id}
POST   /v1/sandboxes/{id}/stop | start | pause | resume
PATCH  /v1/sandboxes/{id}                     labels, ttl, idle timeout

POST   /v1/sandboxes/{id}/execs               start a process
POST   /v1/sandboxes/{id}/run                 start, wait a bounded time, return output so far
GET    /v1/sandboxes/{id}/execs/{eid}
GET    /v1/sandboxes/{id}/execs/{eid}/output  read output by offset
GET    /v1/sandboxes/{id}/execs/{eid}/stream  WebSocket, from milestone 2
POST   /v1/sandboxes/{id}/execs/{eid}/signal

GET    /v1/sandboxes/{id}/files?path=         read, list, or tar
PUT    /v1/sandboxes/{id}/files?path=         write or untar
DELETE /v1/sandboxes/{id}/files?path=

POST   /v1/sandboxes/{id}/snapshots
POST   /v1/sandboxes/{id}/ports               publish
GET    /v1/sandboxes/{id}/logs                console and decision log

GET    /v1/events                             server-sent events
GET    /v1/images | templates | volumes | secrets | policies
GET    /v1/projects/{id}/usage
GET    /v1/node                               capacity, versions, health
```

The list is the design, and a route arrives with the feature behind it.
Milestone 1 serves sandboxes, execs, `run`, `output`, files, logs, images, and
the node. Milestone 2 adds the WebSocket stream. The
[roadmap](08-roadmap.md) places the rest. `pause` and `resume` return
`not_supported` until Enclo pins a VMM release that can pause a VM.

A create request:

```json
{
  "image": "python:3.12",
  "resources": { "cpus": 2, "memory_mib": 2048, "disk_mib": 8192 },
  "network": { "policy": "agent-default" },
  "secrets": [
    { "name": "anthropic-key", "env": "ANTHROPIC_API_KEY", "hosts": ["api.anthropic.com"] }
  ],
  "volumes": [{ "name": "task-4812", "path": "/workspace" }],
  "ttl": "4h",
  "idle_timeout": "30m",
  "labels": { "harness": "claude-code", "task": "4812" }
}
```

This is the full shape. A daemon that does not have a feature yet refuses the
field that asks for it with `not_supported`. It never drops one silently. A
sandbox that started without the network policy its caller named is worse
than no sandbox.

`disk_mib` is narrower than it looks in milestones 1 and 2. A release ships
one writable-disk template and no `mke2fs`, so one size exists. A request may
leave the field out or name that size. Any other value fails with
`not_supported`. `GET /v1/node` reports the size. Which size it is has not
been settled, and [Storage](03-storage.md#sandbox-disks) covers the template.

No field mounts a host directory. Files go in and out as tar through the files
API, and milestones 1 and 2 have no host mounts at all. D31 in the
[decision log](09-decisions.md) has the reasons.

### Reading exec output

An exec is a resource with an ID, and a client reads its output by offset over
plain HTTP. [Sandbox runtime](02-sandbox-runtime.md#exec-sessions) describes
the ring buffer behind it.

- `POST .../execs` starts a process and returns its ID at once.
- `GET .../execs/{eid}/output?offset=N` returns what the process wrote after
  byte `N`, the offset to ask for next, and the exit code once the process has
  ended. With nothing new to return, it holds the request for a bounded time.
  If the buffer has wrapped past `N`, the response carries an explicit gap
  marker and starts at the oldest byte still held.
- `POST .../run` does both. It starts a process, waits a bounded time, and
  returns the exec ID with the output so far and the next offset. If the
  process ended inside the wait, the exit code is there too and the call is
  complete. If it did not, the client reads on from `output`.

`run` returns early on purpose. A command that outlasts its caller's timeout
would fail as a timeout, and an agent would run it a second time. With an ID
and an offset the client loses nothing when its link drops, when a laptop
sleeps, or when the daemon restarts, because the shim holds the output and a
daemon restart does not touch the shim.

The WebSocket stream adds what a read by offset cannot do, which is stdin and
a PTY. It arrives in milestone 2. Milestone 1 has no way to send input to a
running process.

### Conventions

- **IDs** are prefixed and sortable by time, such as `sbx_01J9...`. A name is
  optional and unique within a project.
- **Idempotency.** Create calls accept an `Idempotency-Key` header. Agents
  retry, and a retry must not make a second sandbox.
- **Create waits.** `POST /sandboxes` returns when the sandbox is `running` or
  has failed, up to a timeout. `?wait=false` returns at once with `creating`.
  A sandbox in `creating` reports the progress of an image pull, so a client
  that stopped waiting can poll.
- **Errors** carry a stable machine code, a human message, and a request ID.
  `quota_exceeded`, `host_full`, `image_not_found`, `policy_denied`,
  `not_supported`, and `conflict` are the ones clients branch on. The
  interim command of D34 already uses `conflict`, `not_found`,
  `invalid_argument`, `unavailable`, `quota_exceeded`, `not_supported`,
  `image_not_found` and `internal`, and adds `insufficient_storage` and
  `unsafe_path`, in its `--json` output.
- **Same request, different host.** A guest has the architecture of its host,
  so a request that works in one context can fail in another. An image with
  no manifest for the host's architecture fails with `image_not_found`. An
  x86-64 host refuses a memory size from 3073 to 3328 MiB, because the VMM
  fails to boot the top of that range and reports nothing. Admission returns
  that as an API error, and no default may land in the range. D22 in the
  decision log has the cause.
- **Pagination** is by cursor.
- **Versioning.** Fields are added, never repurposed. Removing anything needs
  `/v2`. Before 1.0 we break things and say so in the changelog.
  `GET /v1/node` carries the daemon's version, and every client reads it when
  it connects. [Clients](#clients) says what a client does with a mismatch.

## Authentication

There are three ways in. Each arrives with the milestone that needs it, and a
host can have more than one.

| Form | Lets in | Arrives |
| --- | --- | --- |
| The per-user socket | The user who owns the daemon | Milestone 1 on macOS, milestone 2 on Linux |
| The system socket, with SSH in front of it for a client on another machine | Members of the `enclo` group on the host | Milestone 2 |
| A token over TLS | Whoever holds the token, within its role | Milestone 3, and only where an operator turns it on |

The first two have no token, no certificate, and no TCP port. The kernel
reports who is on the other end of a Unix socket, and SSH gets a user to
another machine. D24 and D25 in the [decision log](09-decisions.md) have the
reasoning.

### The per-user socket

A local daemon runs as the user who started it and listens on
`~/.enclo/run/enclod.sock`. `~/.enclo` has mode 0700 and the socket 0600. The
daemon also reads the peer's user ID and accepts only its own. Nothing is
installed for this, and there is nothing to configure.

This lets in every process of that user, as an administrator of every local
sandbox. Local mode protects the machine from code in a sandbox. It does not
protect a sandbox, or the contexts in `~/.enclo/config.toml`, from the harness
or from anything else that runs in the user's account.

A harness that confines its own shell tool changes what the model reaches.
Claude Code's Bash sandbox blocks Unix sockets unless `allowUnixSockets` is
set, and Codex's Linux sandbox blocks the creation of standalone Unix domain
sockets by default. With either on, `enclo run` typed by the model through the
shell tool fails. The MCP server still works, because both harnesses start
MCP servers outside that sandbox. That control belongs to the harness, and
Enclo does not count on it.

### The system socket and SSH

On a deployed host the daemon runs under systemd as the `enclo` user. Its
socket is `/run/enclo/enclod.sock`, mode 0660, group `enclo`. The socket
authorizes by peer user ID, so `enclo` on the host works with no token for
members of the `enclo` group. `enclo deploy` adds the user it logged in as,
unless that user is root, and `enclo deploy --grant <user>` adds another.

A user outside the group gets an error that says so and gives the fix:
`enclo deploy --grant <user>` from the machine that deployed, or
`sudo usermod -aG enclo <user>` on the host, and then a new login. The client
never starts a per-user daemon beside a system one. That would hand the user
a second set of sandboxes with its own state and none of the system daemon's
cgroup limits, and nothing would tell them.

A client on another machine reaches the same socket through SSH. It runs the
user's own `ssh` with the hidden command `enclo dial-stdio` on the host, and
that command copies its standard input and output to the socket. The requests
are the ones a local client sends. Encryption and host authentication are
SSH's. Authorization is still the socket's. The peer is the Unix user the SSH
login maps to, and that user has to be in the `enclo` group.

Deploy creates a key for this under `~/.enclo/keys/` on the client and adds it
to the login user's `authorized_keys` with `restrict` and a forced command.
sshd runs the forced command whenever that key authenticates and ignores the
command the client sent, so the key reaches `enclo dial-stdio` and nothing
else. The key has no passphrase, because a tool call cannot answer a prompt.
Whoever copies it can create and remove sandboxes on that host. They cannot
get a shell with it. `enclo deploy --no-key` skips the key and uses the user's
own SSH identity, which reaches whatever that identity reaches and may be a
root login.

The key is made on the machine that ran deploy. A second machine whose user
can already log in to the host adds it with `enclo context add`. Running
deploy from the second machine would change the host to that machine's
release, so it is no way to add a client. No command yet enrols a second
client with a restricted key of its own. Whether one is needed depends on a
question the [roadmap](08-roadmap.md#open-questions) lists as awaiting the
owner.

Neither socket has roles. Everyone who gets in is an administrator of that
daemon, the MCP server included. A narrower role arrives with tokens.

Authorizing by peer user ID has one known hole. Both processes of a shim run
as the daemon's user. A VM process that a guest escaped into could connect to
the socket and pass the check, and nothing designed so far refuses it. The
[security document](07-security.md#shim-confinement) lists it as a gap.

### Tokens and roles

Tokens arrive in milestone 3, with the TCP listener that `enclo remote expose`
turns on. They are for a client that cannot use SSH, such as a CI job or a
hosted agent loop. No earlier milestone has a token, a role, or a second
project.

A token is 256 random bits with a visible prefix, shown once at creation. The
database stores only its SHA-256 hash, its project, its role, and an optional
expiry.

| Role | Can |
| --- | --- |
| `instance-admin` | Everything, including projects, node config, and instance policies |
| `project-admin` | Manage tokens, secrets, policies, and quotas inside one project |
| `developer` | Create and manage sandboxes, volumes, snapshots, and templates. Use secrets by name. Cannot read secret values or edit policies |
| `runner` | Create sandboxes from templates the project allows, and operate only the sandboxes that token created |
| `viewer` | Read-only |

`runner` is the role for an agent. If its token leaks through a prompt
injection, the thief can burn quota. They cannot read other sandboxes, change
policy, or create a sandbox with a policy the project did not pre-approve.

Secret values are write-only through the API for every role and on every
transport. Nothing returns them.

OIDC login for people, for the CLI and a web console, is planned after the
core is stable. Machine access over the listener stays on tokens.

### Transport

The API is HTTP in all three forms. What carries it differs.

| Endpoint | Carries the API over | Arrives |
| --- | --- | --- |
| `unix://` | The daemon's Unix socket | Milestone 1 |
| `ssh://` | The standard input and output of `ssh <destination> enclo dial-stdio`, which ends at the daemon's Unix socket on the host | Milestone 2 |
| `https://` | TLS on a TCP port | Milestone 3 |

`enclod` listens on a Unix socket, and on TCP only after `enclo remote expose`
has configured it. No default opens a port. On TCP it serves TLS itself from a
certificate and key, or sits behind a reverse proxy the operator already runs.
`enclo remote expose` makes a self-signed certificate and a token, and a
context that uses the listener stores the URL, the certificate's pin, and the
token. The container image that D26 records as a later deploy path needs this
listener, so tokens come with it.

Over SSH, the client keeps one connection per host open as a master and opens
a channel on it for each API connection, so it pays for the handshake once.
That connection belongs to the context. `enclo deploy` uses a separate one
and closes it before its test command, because `ssh` picks a shared
connection by host, port and user, and the key plays no part.

The client passes `BatchMode=yes` and a connect timeout, so a call that cannot
authenticate fails with an error and never waits on a prompt. sshd caps the
sessions on one connection. The client keeps the number of channels small and
opens a second connection when a session is refused. The size of that cap on
a stock host is not verified, and the
[roadmap](08-roadmap.md#open-questions) lists it. After a laptop wakes from
sleep the next call reconnects, and a running exec is read on from the last
offset.

## Quotas and lifetime

Projects and their quotas arrive in milestone 3. Milestones 1 and 2 have one
implicit project, and its defaults and ceilings come from the daemon's config
file. Time to live and idle timeout apply from milestone 1, on a laptop as on
a server.

Each project has limits on running sandboxes, total vCPUs, total memory, disk
across sandboxes, volumes, and snapshots, and egress bytes per day. It also has
defaults and ceilings for a sandbox's size, time to live, and idle timeout.

A sandbox with no time to live gets the project default. An operator can set a
ceiling that no request may exceed. There is no way to create an immortal
sandbox by accident. A sandbox meant to live for weeks is marked `persistent`
on purpose and shows up in a report.

`GET /v1/projects/{id}/usage` returns current use against each limit.

## State store

SQLite in WAL mode, one writer, in `state.db`. The file sits in the daemon's
data directory, which is `~/.enclo/data` for a per-user daemon and
`/var/lib/enclo` for a system one. [Schema](#schema) draws the tables. The
rules around them:

- The database records intent and last known state. The shim is the truth
  about whether a VM is alive. The reconciler closes the gap.
- Migrations are forward-only and run at daemon start. The daemon copies the
  database file before it applies one. A per-user daemon starts whenever a
  client needs it, so the first command after an upgrade is the one that
  migrates.
- Events are append-only. They are pruned by age, with a longer period for
  administrative events than for exec events.
- Secret values are encrypted with a key held outside the database, in a file
  readable only by the daemon or in a systemd credential.
- Exec output is not stored. It lives in a ring buffer in the shim's
  supervisor process while the sandbox runs.

SQLite is enough because the write rate is low. A busy host creates a few
sandboxes a second at most, and exec streams bypass the database. A multi-host
future needs a controller with a networked database. Each node would keep its
local file.

### Schema

Two diagrams draw the tables. The first shows scope, which is the project and
the node a row belongs to. Each line from `project` is a `project_id` column,
and each line from `node` is a `node_id` column.

```mermaid
erDiagram
    project ||--o{ token : owns
    project ||--o{ secret : owns
    project |o..o{ network_policy : owns
    project ||--o{ snapshot : owns
    project ||--o{ event : logs
    project ||--o{ sandbox : owns
    project ||--o{ volume : owns
    node ||--o{ sandbox : runs
    node ||--o{ volume : holds
    node ||--o{ image : caches

    project {
        text id PK
        text name UK
        text quotas "JSON"
        text sandbox_defaults "JSON"
    }
    node {
        text id PK
        text name UK
        text version
        text capacity "JSON"
    }
```

A dashed line is a key that can be empty, and a `network_policy` row with no
project is an instance policy. `image` has no project, because all projects
share the image cache. `exec` is not in this diagram. An exec belongs to a
sandbox and reaches its project through it. One host has one `node` row. The
`node_id` column is there so that a later controller can schedule across
hosts, and [Architecture](01-architecture.md#what-multi-host-would-change)
says what that would change. Only `project` and `node` show their columns
here.

The second diagram shows the other tables, the keys between them, and the
columns that matter most. It lists `project_id` and `node_id` and does not
draw their lines again.

```mermaid
erDiagram
    image ||--o{ sandbox : boots
    image ||--o{ snapshot : "sits under"
    snapshot |o..o{ sandbox : seeds
    network_policy ||--o{ sandbox : governs
    token |o..o{ sandbox : created
    token |o..o{ event : caused
    sandbox ||--o{ exec : runs
    sandbox }o..o{ volume : attaches

    image {
        text id PK
        text node_id FK
        text digest UK
        text arch
    }
    snapshot {
        text id PK
        text project_id FK
        text image_id FK
        text name
    }
    network_policy {
        text id PK
        text project_id FK "empty for an instance policy"
        text name
        text default_action
        text rules "JSON"
    }
    token {
        text id PK
        text project_id FK
        text role
        blob hash UK "SHA-256 of the token"
        integer expires_at "optional"
    }
    sandbox {
        text id PK
        text project_id FK
        text node_id FK
        text image_id FK
        text snapshot_id FK "optional"
        text policy_id FK
        text created_by FK "a token, optional"
        text name "optional"
        text state
        text spec "JSON"
        text shim_version
        integer expires_at
    }
    exec {
        text id PK
        text sandbox_id FK
        text argv "JSON"
        text state
        integer exit_code
    }
    volume {
        text id PK
        text project_id FK
        text node_id FK
        text name
        integer size_bytes
    }
    event {
        integer id PK
        text project_id FK
        text actor_token_id FK "optional"
        text type
        text resource_id
        text detail "JSON"
    }
    secret {
        text id PK
        text project_id FK
        text name
        blob ciphertext
        text hosts "JSON"
    }
```

The dashed lines from `snapshot` and `token` are again keys that can be empty.
A sandbox names a snapshot only if it was created from one. The two links to
`token` can be empty, since a caller on a socket has no token. Nothing drawn
here records which Unix user that caller was. `secret` has no line in this
diagram, because a sandbox's spec refers to a secret by name.

The dashed line between `sandbox` and `volume` is not a key on either table.
A sandbox can attach more than one volume, and read-only attaches can share a
volume, so one sandbox ID on the volume row could not hold them. The daemon
records each attachment, and no table for that is drawn.

Neither diagram lists every column. Most of what they leave out is timestamps
and sizes. Neither draws a table for a template, which is a snapshot with a
name and a default spec.

## Events

Everything that changes state emits an event with a type, the actor, the
resource, and a JSON detail field. `GET /v1/events` streams them and can resume
from an ID. The stream arrives in milestone 3.

Events serve three readers. Harnesses watch for `sandbox.failed` and
`sandbox.expired`. Operators read `quota.exceeded` and `policy.denied`.
Auditors read `token.created`, `secret.updated`, and `policy.updated`.

## Declarative resources

Policies, projects, quotas, templates, and secret bindings can be written as
YAML and applied. This arrives in milestone 3, with projects.

```
enclo apply -f infra/enclo/
enclo diff -f infra/enclo/
```

`apply` creates or updates what the files describe and, with `--prune`, deletes
what they no longer mention. This is the feature that lets an operator keep
Enclo's configuration in the same Git repository as the rest of their
infrastructure and review a network policy change as a diff.

Sandboxes are not declarative. They are created by API calls and die.

## Clients

The CLI, the MCP server, and the daemon are one `enclo` binary. They find the
daemon the same way, so a harness, a person at a terminal, and a script all
talk to the same sandboxes.

The `enclo` command keeps the terminal commands of the interim one, D32
and D34 in the decision log, and they now go through the daemon. `enclo
new` and `enclo exec` are names this design does not have, and `enclo run`
takes a command, and an image with `--image`, Wolfi when it has none. The MCP
server keeps its nine tools. [What is built](#what-is-built) lists the
rest.

### Contexts and endpoint resolution

A context is a named place sandboxes run. `local` always exists and needs no
entry. `enclo deploy` adds one for each host it installs, and
`enclo context add` adds one by hand. Contexts live in `~/.enclo/config.toml`
on the client, next to the name of the current one.

Every client resolves its endpoint the same way and stops at the first of
these that is set.

1. The `--context <name>` flag.
2. `ENCLO_CONTEXT`, a context name.
3. `ENCLO_HOST`, an endpoint with no context around it, such as
   `unix:///run/enclo/enclod.sock` or `ssh://me@box`.
4. `current` in `~/.enclo/config.toml`, which `enclo use` and `enclo deploy`
   write.
5. The implicit `local` context.

`local` resolves in two steps. If `/run/enclo/enclod.sock` exists, this
machine has a system daemon and the client uses it. A harness that runs on a
deployed host therefore uses the system there, with nothing more than
`enclo setup`. If the socket exists and the user may not open it, the client
stops with the error described under
[the system socket](#the-system-socket-and-ssh). Only when no system socket
exists does the client use `~/.enclo/run/enclod.sock`.

Nothing has to be running at the per-user socket. A client that cannot
connect takes a lock on `~/.enclo/run/enclod.lock`, checks again, starts
`enclo daemon` detached from itself, and waits for `GET /v1/node` to answer.
Two clients that race get one daemon. The daemon exits when it is idle, which
means no request for the idle period and no sandbox that is running or
changing state, and the next client starts it again.
[Architecture](01-architecture.md#process-model) has the process model.

A client never moves to another context by itself. If a deployed host cannot
be reached, the call fails with an error that names the context and the
command that switches back, `enclo use local`. A silent fall back to local
would run the command on another machine, with another CPU architecture and
another position in the network, and the caller would not know.

A client reads the daemon's version from `GET /v1/node` when it connects.
Locally, a client newer than the daemon asks the daemon to exit and starts its
own version, which adopts the running sandboxes. Against a deployed host, a
client works with a daemon one minor version behind it and says which contexts
are behind. Outside that window it refuses and prints the command that
upgrades the host. The opposite case has no rule yet. A long-running
`enclo mcp` becomes the older client the moment the daemon under it is
upgraded, which an ordinary `brew upgrade` does. The
[roadmap](08-roadmap.md#open-questions) lists the rule as owed in
milestone 1.

### CLI

`enclo` covers the whole API and adds commands that are about the client or
the host, not about one sandbox. `enclo run python:3.12 -- python -c
'print(1)'` is the one-line demo. It works on a machine where nobody ran
`enclo setup`, because any client starts the daemon.

| Command | What it does | Arrives |
| --- | --- | --- |
| `enclo setup` | Checks the machine, pre-pulls the default image, and registers `enclo mcp` with the harnesses it finds | Milestone 1 |
| `enclo status` | Prints the current context, how it is reached, the daemon's version, the running sandboxes, and committed memory | Milestone 1 |
| `enclo doctor` | Checks the machine it runs on and says what to fix | Milestone 1 |
| `enclo mcp` | The MCP server, on stdio | Milestone 1 |
| `enclo daemon` | The daemon. Clients and the systemd unit start it, the unit with `--system`, and people do not. `--check-config` validates the config file and exits | Milestone 1 |
| `enclo node` | Prints the host's capacity, committed against available, and the one writable-disk size | Milestone 1 |
| `enclo image ls`, `enclo image rm` | Lists and removes cached images. Nothing else removes one until the garbage collector of milestone 5 | Milestone 1 |
| `enclo uninstall` | Removes the harness entries, the daemon, running sandboxes and `~/.enclo`. On a deployed host, `enclo uninstall --system` removes what deploy installed | Milestone 1, `--system` in milestone 2 |
| `enclo deploy <ssh-destination>` | Installs the release as a systemd service on a Linux host with KVM, over SSH, saves a context for it, and makes that context current | Milestone 2 |
| `enclo context ls`, `add`, `rm` | Lists, adds, and removes contexts | Milestone 2 |
| `enclo use <context>` | Sets the current context | Milestone 2 |
| `enclo dial-stdio` | Hidden. Connects its standard input and output to the API of the context it resolves | Milestone 2 |
| `enclo host fence` | Prints the host firewall rules, and with root applies them | Milestone 2 |
| `enclo remote expose` | Turns on the TLS listener on a host and issues a token | Milestone 3 |
| `enclo apply`, `enclo diff` | [Declarative resources](#declarative-resources) | Milestone 3 |

Host commands that need local access, such as `doctor`, `host fence`, and
`storage verify`, act on the machine they run on. Everything else goes
through the API of the resolved context.

**`enclo setup`** connects a harness. It runs the doctor checks, creates
`~/.enclo`, pre-pulls the default image, and registers the MCP server with
each harness it finds on `PATH` by running that harness's own command.

```
claude mcp add --scope user enclo -- /opt/homebrew/bin/enclo mcp
codex mcp add enclo -- /opt/homebrew/bin/enclo mcp
```

The entry holds the absolute path of the stable `enclo` link, which is the
Homebrew path in these examples, so it does not depend on the `PATH` the
harness was started with. The Claude Code entry lands in `~/.claude.json`.
The Codex entry lands in `~/.codex/config.toml`, which the Codex IDE
extension and desktop app share with the CLI. Setup writes
user-level entries only, never a project's `.mcp.json`, and it does not edit
either file itself. It prints each command it ran and records it in
`~/.enclo/setup-manifest.json`. `enclo setup --remove` undoes exactly those
entries. `enclo setup claude-code` or `enclo setup codex` limits it to one
harness. `enclo setup --print` registers nothing and prints the entry for
anything else that takes a stdio MCP server as a command and arguments.

```json
{ "mcpServers": { "enclo": { "command": "/opt/homebrew/bin/enclo", "args": ["mcp"] } } }
```

If a harness's command fails or has changed its form, setup falls back to
printing the entry.

**`enclo deploy`** takes anything `ssh` accepts as a destination and runs the
user's own `ssh`, so the host key question and any password are SSH's to ask.
It ends by writing the context, making it current, and running a test command
through it. `--name` picks the context's name. `--no-use` leaves the current
context alone. `--dry-run` stops after the read-only checks and prints what an
install would do. `--artifact <tarball>` sends a local build. `--no-key`
skips the deploy key. `--fence` applies the host fence. `--grant <user>` adds
a user on the host to the `enclo` group. `--remove <name>` uninstalls, and
with `--purge` it deletes the data directory too. Running deploy again
against the same host upgrades it. [Operations](06-operations.md) describes
what it does on the host, and D26 in the decision log records why this is the
first deploy path.

**`enclo use`** rewrites `current` and touches no running process. A running
`enclo mcp` keeps its context until the harness restarts it. `ENCLO_CONTEXT`
or `enclo mcp --context <name>` pins one session without changing the default.

**`enclo dial-stdio`** is the bridge. On a deployed host it is the forced
command of the deploy key, and it copies bytes between the SSH session and
`/run/enclo/enclod.sock`. On a client machine it resolves the context as any
client does and gives the program that spawned it a pipe to that API. It is
hidden from help because people have no use for it. Docker's
`docker system dial-stdio` does the same job for its `ssh://` hosts, and the
name comes from there.

### MCP server

A harness always connects through the stdio command `enclo mcp`. `enclo setup`
registers it, and the harness's configuration holds no address, no
certificate, and no token. The context decides where sandboxes run, so
`enclo deploy` and `enclo use` never need a harness edit. D30 in the decision
log records this.

The server speaks stdio only. Streamable HTTP would put a listener on
localhost, where a page in the user's browser can send it requests. It comes
later as an opt-in, with a token and an Origin check.

**Start.** `enclo mcp` answers `initialize` and `tools/list` without touching
the daemon or SSH. Codex CLI gives a server 10 seconds to start by default,
and a slow or unreachable context must not use them up. The server resolves
its context once, at start, and keeps it for the life of the process.
`enclo use` in another terminal changes new sessions and leaves a running one
where it is, with the sandboxes and files it already has. An unreachable
context shows up as an error on the first tool call, with the context's name
and the command that switches back.

**Tools.** The server exposes six to a model: create, run, read file, write
file, list, remove. Every result names the context and the guest
architecture, because one harness configuration runs arm64 guests on a Mac
and x86-64 guests on a deployed host.

**`run` waits a bounded time.** Codex CLI ends a tool call after 60 seconds by
default, and cloning a repository and running its tests can take longer.
Raising that limit would mean editing the harness's config file, which setup
does not do. So `run` waits about 45 seconds and returns the exec ID with the
output so far, and the exit code if the command finished. Called again with
that exec ID and no command, it waits again and returns what came since. The
model repeats that until it sees an exit code. Underneath, the tool calls
`POST .../run` and then `GET .../output` with the last offset, as described
under [reading exec output](#reading-exec-output). A laptop that slept and a
daemon that restarted both continue the same command, and neither runs it
twice.

`run` with no sandbox ID uses the session's sandbox and creates it on first
use, from the default image with the `public` policy and the default time to
live and idle timeout. The first thing a model asks for is then one call.
Create is bounded the same way. A create that has to pull an image returns
`creating` with the pull's progress, and `list` shows when the sandbox is
`running`. `enclo setup` pre-pulls the default image so that the usual first
call does not wait on a download.

The file tools move one file, or a directory as tar, through the files API.
They work the same locally and over SSH. No tool mounts a host directory. A
tar archive that comes out of a sandbox is hostile input. The client that
unpacks it on the host refuses absolute paths, `..` components, and links
that point outside the target directory.

**Exit.** The server holds no state worth flushing. Claude Code gives a stdio
server about half a second between its first signal and a kill when a session
ends. `enclo mcp` does not remove sandboxes on the way out, because harnesses
restart their MCP servers and a reconnect would destroy work in progress. Time
to live and idle timeout remove them.

**Reach.** On the socket and SSH paths there is no `runner` token, and the
server connects as the user. It limits itself. It lists, runs in, and removes
only sandboxes that carry its label. It cannot choose a network policy other
than the default, publish a port, or mount a host path, and no tool changes
the context. This is a convention in the client. It is not a boundary. A
harness with a shell tool can run `enclo` itself and do everything the user
can. The convention keeps a well-behaved model inside its own sandboxes and
stops nothing that means harm. The `runner` role, which the daemon enforces,
arrives with tokens in milestone 3.

### SDKs

TypeScript and Python first, in milestone 3. Each is a thin generated client
plus a hand-written layer, so `await sandbox.run("pytest")` works and exec
streams are async iterators. The shape follows what E2B and Microsandbox users
already know, so porting a harness is mostly renaming.

An SDK connects in one of two ways. By default it spawns `enclo dial-stdio`
and speaks HTTP over the pipe. It then follows the current context, and its
configuration holds no address and no secret, as with the MCP server. On a
machine with no `enclo` binary and no SSH, it takes `ENCLO_URL` and
`ENCLO_TOKEN` for a host that an operator exposed with `enclo remote expose`.

Until the SDKs exist, a program has three options. `enclo run --json` and
`enclo sandbox ... --json` print JSON. The API answers on the socket, as in
`curl --unix-socket ~/.enclo/run/enclod.sock http://enclo/v1/sandboxes`. An
agent SDK that accepts a stdio MCP server as a command and arguments takes
the entry that `enclo setup --print` prints.

### What is built

The daemon of D24 and its clients, D35 in the decision log, on macOS arm64.
Where they differ from the sections above:

- **Routes.** Beyond the list under [API shape](#api-shape): `POST
  /v1/sandboxes/prune`, `POST /v1/node/exit`, which a newer client sends
  to an older daemon, `GET .../execs`, and `POST /v1/images`, which pulls
  and builds an image, and `DELETE /v1/images/{id}`, which removes one no
  sandbox boots from. Snapshots, ports, events, templates, volumes,
  secrets, policies and usage are not served.
  `crates/enclo-api/openapi.json` is the generated document, and a test
  fails when it is stale.
- **Create.** It boots and waits as described, unless `?start=false`, which
  `enclo new` and the MCP `create` tool send: their sandboxes boot on the
  first command, as the interim command's did. `image` takes an OCI
  reference, pulled and built on first use by D37, or `wolfi` or `default`,
  the bundled root, which is also what no `image` means (D40). `alpine` is
  Docker Hub's, pulled like any other. A copy keeps its source's image unless the request names one.
  `network.policy` takes `public`, `none` and `open`, and `disk_mib` only
  the one size, 64 GiB. `open` needs `network.open` in the config and is
  refused with `policy_denied` otherwise, and always for a sandbox labelled
  `made-by: mcp`, including a copy of an `open` one. A copy keeps its
  source's policy unless the request names one. `secrets` and `volumes` must
  be empty. `from` copies another sandbox's disk, which the design does
  through snapshots. Each of these refuses with `not_supported`, and so does
  any field the daemon does not know.
- **Time to live.** A sandbox with no name gets 24 hours unless it asks,
  and one with a name gets none unless it asks. There is no project
  default and no ceiling, and the config file has no key for either.
- **Exec output** does not wrap. Each stream keeps the first 16 MiB the
  process wrote and counts the rest, so there is no gap marker. `ends=true`
  keeps the start and the end of a long stretch, and `until_exit=true`
  holds the request for the process's end and not for its next bytes.
- **IDs** are the interim command's: `sb_` and eight characters, and an
  exec's id is its number in the sandbox. Idempotency keys and pagination
  are not built.
- **Versions.** A client newer than the daemon replaces it. A client older
  than the daemon uses it as it is, which answers the question the
  [roadmap](08-roadmap.md#open-questions) had listed.
- **Clients.** `enclo status`, `enclo node` and `enclo uninstall` exist.
  Contexts, `enclo use`, `enclo context` and the hidden `enclo dial-stdio`
  exist, D38: a context is `local` or a host reached over SSH, kept in
  `~/.enclo/contexts.json`, and `local` is the system daemon's socket when
  the host has one and the per-user daemon otherwise. `enclo deploy` does
  not exist yet. `enclo setup` does not pull an image: the default is the
  bundled one. `enclo uninstall` takes the
  harness entries out only for the default home, and refuses a home that
  holds anything enclo did not make.
- **Not run.** The peer check against a second user, the `host_restarted`
  path on a real reboot, and any of it on Linux.

### Web console

Later. Read-mostly at first: sandboxes, usage, the decision log, events.
Served by the daemon from embedded assets.
