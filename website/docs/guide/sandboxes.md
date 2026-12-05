---
title: Sandboxes
description: Sandbox lifecycle, file transfers, background servers, prepared base sandboxes, resource limits, and cleanup.
---

# Sandboxes

Each sandbox has a private sparse disk image under `~/.enclo` and, while running, a microVM booted from that disk. The default guest runs [Wolfi](https://wolfi.dev) Linux matching your host architecture, and commands run as `user` with passwordless `sudo`.

## The image

Wolfi is Chainguard's glibc-based Linux distribution, so most prebuilt Linux binaries run without modification and `apk` installs packages from Wolfi's repository. The default enclo image ships with major languages and build tools, Docker, and the Claude Code, Codex, OpenCode, and Cursor CLIs. The first sandbox downloads it once and caches it locally.

See [Base image and pre-installed tools](./base-image) for the full package list and how to boot another OCI image with `--image`.

## Session sandboxes

Each agent session gets one default sandbox, created automatically on the first tool call and kept after the session ends. The agent does not need to call `create` first: `run`, `push`, `write_file`, and the other tools target the session's sandbox whenever `sandbox` is omitted.

To work with additional sandboxes, the agent can call `create` (either empty or cloned from an existing sandbox's disk) and pass the returned ID or name to subsequent tool calls.

## Starting and stopping

The first command boots the sandbox (about 0.2 s on Apple silicon) and leaves it running. Later commands start immediately, and multiple commands can run in parallel.

A sandbox shuts down automatically after 15 minutes with no active command, even if a background server is still listening. The next command boots it again.

| | Running | Shut down |
| --- | --- | --- |
| Files and installed packages | Kept | Kept |
| Background processes | Running | Stopped |
| Host memory | Allocated | Freed |

The MCP `stop` tool (or `enclo kill` in the CLI) terminates a running command while leaving the sandbox up. The MCP `shutdown` tool (or `enclo stop`) powers off the sandbox while keeping its disk.

If a command times out, enclo stops that command and leaves the sandbox running with its files and other processes intact.

## Long-running commands

Each MCP `run` call waits up to 45 seconds. If the command is still running, `run` returns an `exec_id`. Calling `run` again with that `exec_id` waits up to another 45 seconds and returns any new output. The command keeps running until it finishes or hits its timeout (600 seconds by default, up to 3600 seconds).

## Background servers

You can start a server in the background and connect to it from later commands:

```sh
nohup python3 -m http.server 8000 > /tmp/server.log 2>&1 &
```

Output written by a background process after its starting command returns is discarded unless redirected to a file, as shown above.

:::tip localhost resolves to IPv6 first
Inside the guest, `localhost` resolves to `::1` first. If a server listens only on IPv4, connect to `127.0.0.1` instead.
:::

The 15-minute idle timeout tracks active commands rather than open network connections. Use `enclo new --idle-timeout 0` to create a sandbox that stays up until you stop it manually.

## Moving files in and out

No host directory is shared with a sandbox.

| Direction | MCP tools | CLI |
| --- | --- | --- |
| Copy a project in | `push` (skips files matched by `.gitignore`) | `enclo push` |
| Write a single file | `write_file` (text, up to 5 MiB) | `enclo push` on its directory |
| Download from the internet | `run` with `git clone`, `curl`, or `sudo apk add` | `enclo exec` |
| Read results back | Command output or `read_file` | `enclo pull` |

MCP tools cannot write directly to your host filesystem. `read_file` returns text by default, or raw bytes when called with `encoding: "base64"`.

## Starting every session from a prepared sandbox

New session sandboxes start from the base image unless you configure a base sandbox. Set up a sandbox once with your project's packages or tools, then point `session.base` to its name:

```sh
enclo new --name base
enclo exec base "sudo apk add postgresql-17 && npm install -g typescript"
enclo stop base
enclo config set session.base base
```

Every new session sandbox will start as a clone of that disk. If you delete the base sandbox later, run `enclo config unset session.base` to return to fresh sandboxes.

## Sizing and host capacity

By default, each sandbox gets 2 vCPUs, 2048 MiB of memory, and a 64 GiB sparse disk (about 5.5 MB on disk when empty). A single sandbox is capped at your host's core count for vCPUs and half of host memory.

Running sandboxes count against the host's total capacity (up to host memory and 4× host CPU cores across all running sandboxes). Starting a sandbox beyond either limit fails with `host_full`. Stopped sandboxes use only disk space. Run `enclo stop --all` to shut down all running sandboxes and free memory, and see [Configuration](../reference/configuration) to change defaults or adjust `ENCLO_MEMORY_OVERCOMMIT`.

## Cleanup

The MCP `list` and `remove` tools only operate on sandboxes created through MCP. At the start of a harness session, `enclo mcp` automatically removes unnamed MCP sandboxes that have not been used in 14 days. Run `enclo prune` to clean them up manually, or `enclo rm --all` to delete all sandboxes. You can adjust the retention window with `prune.older_than` in [Configuration](../reference/configuration).
