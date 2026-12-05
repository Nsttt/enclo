---
title: How it works
description: How enclo combines a per-user or system daemon, microVMs, private disk images, and an MCP server.
---

# How it works

Each sandbox has a private sparse disk image under `~/.enclo` (or `/var/lib/enclo` on a deployed Linux host). When you run the first command, enclo boots a microVM backed by that disk alongside a per-sandbox supervisor process (`enclo-shim`) that runs commands and records their output. The VM stays running until stopped or until its idle timeout expires with no active commands.

On Apple silicon, a cold command (including VM boot) takes about 0.25 s, and a warm command takes about 5 ms. Copying a 70 MiB file into a sandbox takes about 0.3 s.

## The daemon

Both the CLI and `enclo mcp` talk to a local HTTP API served by `enclo daemon` over a Unix socket (or over SSH via `enclo dial-stdio` when targeting a remote host):

```text
CLI / harness ──▶ enclo (or enclo mcp) ──▶ enclo daemon ──▶ supervisor (per sandbox) ──▶ microVM
                                            enclod.sock      run/ctl.sock                 Wolfi guest
```

- **Local workstations**: `enclo` starts a per-user daemon automatically on the first request and stops it after 10 minutes of inactivity when no sandboxes are running. Only connections from your own user account are accepted.
- **Deployed Linux hosts**: `enclo deploy` installs `enclod` as a systemd service running under the `enclo` user, accessible to members of the `enclo` group.
- **Surviving restarts**: Running sandboxes outlive the daemon. Stopping or upgrading the daemon leaves running VMs intact, and the next daemon adopts them automatically.

## The MCP server

`enclo mcp` exposes sandbox operations to agent harnesses over stdio. It responds to `initialize` and `tools/list` immediately without starting a VM or touching disk, so a harness can connect cleanly even before the base image is downloaded. Commands continue running inside their sandbox even if `enclo mcp` exits, and their results stay available for later calls.

## Design documentation

For implementation details, threat modeling, and architectural decisions, see the [design documents](https://github.com/Nsttt/enclo/tree/main/docs/design) and [decision log](https://github.com/Nsttt/enclo/blob/main/docs/design/09-decisions.md) in the repository.
