# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

Developers who already run an AI agent harness, Claude Code or Codex, on
their own Apple Silicon Mac or Linux machine, and want the agent to clone
repositories, install packages and run code, builds and tests somewhere that
cannot touch their files. They meet enclo while setting up their harness and
come back to it when an agent hits a sandbox limit. (Confirmed 2026-11-29.)

## Product Purpose

Enclo gives an agent harness sandboxes on the user's own machine: each one a
microVM running Wolfi Linux, reached through an MCP server that
`enclo setup` registers with the harness. Success is a user who installs it,
runs one setup command, starts a new session, and has an agent that uses
sandboxes without further thought.

## Positioning

Setup simplicity is the difference the docs must make felt (confirmed
2026-11-29): one install, one `enclo setup`, and the agent has sandboxes. The
mechanism behind it, a real microVM per sandbox on the user's own machine,
with no directory shared and no daemon, is the supporting fact.

## Operating Context

- Install with Homebrew on macOS (`brew install nsttt/enclo/enclo`); on Linux,
  build from a clone on a machine with `/dev/kvm`.
- `enclo setup` runs `claude mcp add` and `codex mcp add`; any other harness
  takes a JSON entry.
- The user then talks to the agent in plain words ("clone X in a sandbox and
  run its tests"). The agent gets nine MCP tools: run, write_file, read_file,
  push, create, list, stop, shutdown, remove.
- The `enclo` command does the same by hand, for debugging and for preparing
  a base sandbox.

## Capabilities and Constraints

- A sandbox boots in about 0.2 s on Apple silicon, stays up between commands,
  and shuts down after 15 minutes with no command running.
- Default size 2 vCPUs, 2048 MiB, a 64 GiB sparse disk.
- Internet access; loopback, private ranges and the cloud metadata address
  refused. No directory of the user's machine is shared.
- Wolfi by default, with glibc and `apk`, and the common languages and
  build tools, Docker with Compose, and the Claude Code, Codex, OpenCode and
  Cursor command lines already installed. Commands run as `user` with
  passwordless sudo. The image is about 4 GB, so it downloads once, 2.8 GB
  compressed, on first use. Any public OCI image on request.
- Release 0.4.0 has run from its tarballs on macOS arm64 and on Linux
  x86-64 under WSL2 on Windows 11. Release 0.3.0 ran on one Linux x86-64
  virtual machine with nested KVM.
- Native Windows x86-64 builds from source and ran on one Windows 11
  machine, with no WSL, on the Windows Hypervisor Platform. No release yet.
- The daemon, OCI images and remote deploy are built.

## Brand Commitments

The docs site's visual system is recorded in DESIGN.md. The voice is
plain, exact and first-hand: it says what was run and what was not, and
avoids marketing claims. Docs lead with the harness path, not manual or
from-source use; docs.boat.dev is the reference for good developer
experience.

## Evidence on Hand

- The README and `docs/building.md`: measured boot times, the tested
  machines and harness versions, the sandbox property table.
- The MCP tool definitions in `crates/enclo-cli/src/tools.rs` and the CLI
  usage in `crates/enclo-cli/src/cli.rs`.
- No users, testimonials, benchmarks against competitors, pricing or logos
  exist. None may be invented.

## Product Principles

1. The harness path comes first: install, setup, ask the agent.
2. Say exactly what was tested, and what was not.
3. Nothing of the user's is shared unless they push it.
4. One command per step.
