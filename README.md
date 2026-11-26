# Enclo

Enclo is a self-hosted sandbox service for AI agents. It runs each sandbox in a
libkrun microVM and puts an authenticated API in front of them, so an agent
harness on another machine can create a sandbox, run commands in it, and throw
it away.

"Enclo" is a working name. Nothing depends on it yet.

## Status

Design phase. There is no code. The documents in [docs/design](docs/design/README.md)
describe what we intend to build and why. They are the thing to review and argue
with before the first commit.

## The one-paragraph pitch

Hosted sandbox services are easy to use and run on someone else's computers.
The local microVM tools are fast and safe, and they stop at the edge of one
process on one machine. Enclo sits between them. One daemon on a Linux box with
KVM gives you a remote API with tokens, projects, quotas, network policy,
metrics, and an upgrade path. It needs no Kubernetes, no Nomad, and no external
database.

## Where to start

Read the [design overview](docs/design/00-overview.md), then the
[architecture](docs/design/01-architecture.md). The
[roadmap](docs/design/08-roadmap.md) says what gets built first.

## License

Apache-2.0, to match libkrun and the projects around it.
