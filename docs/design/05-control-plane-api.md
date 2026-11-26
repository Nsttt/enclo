# Control plane and API

This document describes what a client sees: the resources, the HTTP API, who
may do what, and the database behind it.

Diagram: [state store schema](README.md#diagrams).

## Resources

| Resource | What it is | Scope |
| --- | --- | --- |
| Project | A namespace with quotas. Everything below belongs to one | Instance |
| Token | A credential bound to one project and one role | Project |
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
and policies on the same box without a second install.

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
POST   /v1/sandboxes/{id}/run                 start, wait, return output
GET    /v1/sandboxes/{id}/execs/{eid}
GET    /v1/sandboxes/{id}/execs/{eid}/stream  WebSocket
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

### Conventions

- **IDs** are prefixed and sortable by time, such as `sbx_01J9...`. A name is
  optional and unique within a project.
- **Idempotency.** Create calls accept an `Idempotency-Key` header. Agents
  retry, and a retry must not make a second sandbox.
- **Create waits.** `POST /sandboxes` returns when the sandbox is `running` or
  has failed, up to a timeout. `?wait=false` returns at once with `creating`.
- **Errors** carry a stable machine code, a human message, and a request ID.
  `quota_exceeded`, `host_full`, `image_not_found`, `policy_denied`,
  `not_supported`, and `conflict` are the ones clients branch on.
- **Pagination** is by cursor.
- **Versioning.** Fields are added, never repurposed. Removing anything needs
  `/v2`. Before 1.0 we break things and say so in the changelog.

## Authentication

Version one has API tokens. A token is 256 random bits with a visible prefix,
shown once at creation. The database stores only its SHA-256 hash, its project,
its role, and an optional expiry.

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

Secret values are write-only through the API for every role. Nothing returns
them.

OIDC login for people, for the CLI and a web console, is planned after the
core is stable. Machine access stays on tokens.

### Transport

`enclod` listens on a Unix socket by default and on TCP when configured. On TCP
it serves TLS itself from a certificate and key, or sits behind a reverse proxy
the operator already runs. The local socket authorizes by peer user ID, so
`enclo` on the host works with no token for members of the `enclo` group.

## Quotas and lifetime

Each project has limits on running sandboxes, total vCPUs, total memory, disk
across sandboxes, volumes, and snapshots, and egress bytes per day. It also has
defaults and ceilings for a sandbox's size, time to live, and idle timeout.

A sandbox with no time to live gets the project default. An operator can set a
ceiling that no request may exceed. There is no way to create an immortal
sandbox by accident. A sandbox meant to live for weeks is marked `persistent`
on purpose and shows up in a report.

`GET /v1/projects/{id}/usage` returns current use against each limit.

## State store

SQLite in WAL mode, one writer, in `state.db`. The schema is in the diagram.
The rules around it:

- The database records intent and last known state. The shim is the truth
  about whether a VM is alive. The reconciler closes the gap.
- Migrations are forward-only and run at daemon start. The daemon copies the
  database file before it applies one.
- Events are append-only. They are pruned by age, with a longer period for
  administrative events than for exec events.
- Secret values are encrypted with a key held outside the database, in a file
  readable only by the daemon or in a systemd credential.
- Exec output is not stored. It lives in the shim's ring buffer while the
  sandbox runs.

SQLite is enough because the write rate is low. A busy host creates a few
sandboxes a second at most, and exec streams bypass the database. A multi-host
future needs a controller with a networked database. Each node would keep its
local file.

## Events

Everything that changes state emits an event with a type, the actor, the
resource, and a JSON detail field. `GET /v1/events` streams them and can resume
from an ID.

Events serve three readers. Harnesses watch for `sandbox.failed` and
`sandbox.expired`. Operators read `quota.exceeded` and `policy.denied`.
Auditors read `token.created`, `secret.updated`, and `policy.updated`.

## Declarative resources

Policies, projects, quotas, templates, and secret bindings can be written as
YAML and applied.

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

**CLI.** `enclo` covers the whole API and adds host commands that need local
access, such as `doctor`, `host fence`, and `storage verify`. `enclo run
python:3.12 -- python -c 'print(1)'` is the one-line demo.

**SDKs.** TypeScript and Python first. Each is a thin generated client plus a
hand-written layer, so `await sandbox.run("pytest")` works and exec streams are
async iterators. The shape follows what E2B and Microsandbox users already
know, so porting a harness is mostly renaming.

**MCP server.** `enclo mcp` speaks stdio and streamable HTTP. It exposes a
small tool set to a model: create, run, read file, write file, list, remove. It
authenticates with a `runner` token, so the model's reach matches the role.

**Web console.** Later. Read-mostly at first: sandboxes, usage, the decision
log, events. Served by the daemon from embedded assets.
