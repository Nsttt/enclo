# Enclo design documents

These documents describe a system that mostly does not exist yet. They are
written to be argued with. If a decision looks wrong, the
[decision log](09-decisions.md) says what we weighed and what would change our
minds.

## Reading order

Start with the overview and the architecture. After that, read whichever
document matches your question.

| # | Document | Read it if you want to know |
| --- | --- | --- |
| 00 | [Overview](00-overview.md) | What this is, who it is for, and what it refuses to be |
| 01 | [Architecture](01-architecture.md) | The parts, the processes, and the three protocols |
| 02 | [Sandbox runtime](02-sandbox-runtime.md) | How one sandbox boots, runs commands, and dies |
| 03 | [Storage](03-storage.md) | How images become disks, and what gets deleted when |
| 04 | [Networking](04-networking.md) | What a sandbox can reach, and the limits of each control |
| 05 | [Control plane and API](05-control-plane-api.md) | Resources, endpoints, roles, quotas, and the database |
| 06 | [Operations](06-operations.md) | Install, configure, upgrade, monitor, back up, debug |
| 07 | [Security](07-security.md) | The threat model and the gaps we know about |
| 08 | [Roadmap](08-roadmap.md) | Milestones, exit tests, risks, and open questions |
| 09 | [Decision log](09-decisions.md) | Why each major choice went the way it did |

## Diagrams

Each diagram is a standalone HTML file. Open it in a browser. The sources are
the `candidate.json` files next to them, so a design change is a JSON edit and a
re-render.

| Diagram | Shows | Goes with |
| --- | --- | --- |
| [System architecture](../../.archify/architecture-enclo-system-20261125-162621/enclo-system.html) | Every component, the trust boundaries, and the main call path | [01](01-architecture.md) |
| [Create and exec sequence](../../.archify/sequence-create-and-exec-20261125-162621/create-and-exec.html) | The messages between harness, daemon, shim, and agent | [01](01-architecture.md), [02](02-sandbox-runtime.md) |
| [Sandbox lifecycle](../../.archify/lifecycle-sandbox-states-20261125-162621/sandbox-states.html) | The nine states and what moves a sandbox between them | [02](02-sandbox-runtime.md) |
| [Image and storage pipeline](../../.archify/dataflow-image-pipeline-20261125-162621/image-pipeline.html) | From OCI layers to the guest's root filesystem and back to snapshots | [03](03-storage.md) |
| [Egress decision path](../../.archify/dataflow-egress-decision-20261125-162621/egress-decision.html) | How a DNS query and a TCP connection are checked before anything leaves the host | [04](04-networking.md) |
| [State store schema](../../.archify/erd-state-store-20261125-162621/state-store.html) | The SQLite tables and their keys | [05](05-control-plane-api.md) |

The lifecycle diagram leaves out one transition to stay readable. Stop works
from `paused` as it does from `running`. The schema diagram draws the hub
relationships and omits the `project_id` link from every project-scoped table.

## Vocabulary

| Term | Meaning |
| --- | --- |
| Sandbox | One microVM with its disks, policy, and lifetime |
| Shim | The host process that runs one sandbox's VM and network stack |
| Agent | The init process inside the guest that runs commands for the host |
| System image | The small read-only image that holds the agent |
| Root image | The read-only filesystem built from an OCI image |
| Writable disk | A sandbox's private disk, overlaid on the root image |
| Floor | Host-level network denials that no project policy can lift |
| Fence | Host firewall rules that apply to shim processes even if Enclo is wrong |
| Pin | A record that a name resolved to an address, used to enforce domain rules |
| Inspection | TLS termination in the shim, so it can check the HTTP host and swap secrets |
| Project | A namespace with its own quotas, tokens, secrets, and policies |
| Runner | The least-privileged role, meant for an agent's token |

## Status of the facts in here

Three kinds of statement appear in these documents, and they deserve different
amounts of trust.

Statements about libkrun were checked against its 1.19 header and README. They
include the context API, `krun_start_enter` taking over the process, the
security model, and the lack of a snapshot call.

Statements about what Enclo does are intentions.

Numbers, such as boot times and per-sandbox overhead, are targets or guesses
unless they say they were measured. Milestone 0 in the
[roadmap](08-roadmap.md#status) replaced the most important guesses with
measurements on macOS arm64. Each measured number names the machine it came
from, and `scripts/m0-bench.py` reproduces it. The Linux measurements are
still owed.

A fourth kind arrived with milestone 0: statements about how libkrun behaves
that we observed by running it, such as the boot path and what a shim's exit
status means. Those are marked as milestone 0 findings where they appear.
