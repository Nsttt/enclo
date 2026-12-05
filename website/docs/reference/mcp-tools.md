---
title: MCP tools
description: Reference for the nine MCP tools exposed by enclo mcp and their arguments.
---

# MCP tools

`enclo mcp` runs an MCP server over stdio. Once registered (see [Connect your harness](../guide/harnesses)), it exposes these nine tools to your agent:

| Tool | What it does |
| --- | --- |
| [`run`](#run) | Runs a shell command as `user` (with passwordless `sudo`) and returns its exit code, stdout, and stderr |
| [`write_file`](#write_file) | Writes up to 5 MiB of text to a file, creating parent directories as needed |
| [`read_file`](#read_file) | Reads a text file, or any binary file with `encoding: "base64"` |
| [`push`](#push) | Copies a host directory into the sandbox, skipping files matched by `.gitignore` |
| [`create`](#create) | Creates a new sandbox, either empty, cloned from an existing sandbox's disk, or booted from an OCI image |
| [`list`](#list) | Lists sandboxes created through MCP |
| [`stop`](#stop) | Terminates a running command while leaving the sandbox running |
| [`shutdown`](#shutdown) | Powers off a sandbox while keeping its disk; the next `run` boots it again |
| [`remove`](#remove) | Deletes an MCP-created sandbox and its disk |

Every tool that operates on a sandbox accepts a `sandbox` argument (an ID such as `sb_k3m9x2pq` or a sandbox name). Omit it to target the session's default sandbox, which is created automatically on first use.

## run

Runs a shell command in a sandbox and returns its exit code, stdout, and stderr. Multiple commands can run in parallel. If a command runs longer than 45 seconds, `run` returns a still-running status with an `exec_id`.

| Argument | Type | Default | Meaning |
| --- | --- | --- | --- |
| `command` | string | | Shell command executed via `bash -c <command>` as `user` (falls back to `sh -c` in custom images without bash). Required unless `exec_id` is provided |
| `sandbox` | string | the session's | Target sandbox ID or name |
| `cwd` | string | `/home/user` | Absolute working directory inside the sandbox. Must already exist |
| `timeout_seconds` | integer | `600` | Maximum runtime in seconds (up to `3600`) before stopping the command with exit code `124` |
| `exec_id` | integer | | ID of a still-running command returned by an earlier `run` call. Pass with `sandbox` only to wait up to another 45 seconds and collect new output |

## write_file

Writes text to a file in a sandbox, overwriting any existing content and creating parent directories as needed. Maximum size is 5 MiB.

| Argument | Type | Meaning |
| --- | --- | --- |
| `path` | string | Absolute file path in the sandbox, such as `/home/user/app/main.py`. Required |
| `content` | string | Exact text to write to the file. Required |
| `sandbox` | string | Target sandbox ID or name |

## read_file

Reads a file from a sandbox, returning text by default or raw bytes (including binary files) with `encoding: "base64"`.

| Argument | Type | Default | Meaning |
| --- | --- | --- | --- |
| `path` | string | | Absolute file path in the sandbox. Required |
| `sandbox` | string | the session's | Target sandbox ID or name |
| `max_bytes` | integer | `262144` (256 KiB) | Maximum bytes to return from the start of the file, up to 5 MiB |
| `encoding` | `"text"` or `"base64"` | `"text"` | Use `"base64"` to return raw bytes encoded as base64 |

## push

Copies a directory from your host machine into a sandbox, merging into any existing files at the destination. Files matched by `.gitignore` are skipped, while `.git` is included. Git worktrees are supported: enclo replaces a worktree's `.git` pointer file with a self-contained copy of the repository on the current branch so git commands work normally inside the sandbox.

Prefer `push` over `write_file` for multi-file projects. If a copy takes longer than 45 seconds, `push` returns an `exec_id` that you can pass to `run` to keep waiting or to `stop` to cancel.

| Argument | Type | Default | Meaning |
| --- | --- | --- | --- |
| `path` | string | | Absolute path to the host directory. Cannot be `/` or your home directory itself. Required |
| `dest` | string | `~/<name of directory>` | Destination in the sandbox, absolute or under `~` (`/home/user`) |
| `sandbox` | string | the session's | Target sandbox ID or name |
| `exclude` | string array | | Additional exclude patterns in `.gitignore` syntax, such as `"node_modules/"` |

## create

Creates a new sandbox and returns its ID. Without `from`, the sandbox starts fresh; with `from`, it starts as a copy of the named sandbox's disk. You do not need to call `create` before `run` because the session's default sandbox is created automatically on first use at the default size. For a heavy build, call `create` with higher `cpus` and `memory_mib` before the first `run`: the first sandbox a session creates becomes the session's default sandbox.

Give a sandbox a `name` to keep a reusable environment (for example, a specific Node.js version installed with `nvm` plus project dependencies). Shut it down once it is ready so later sessions can call `create` with `from` set to that name instead of repeating setup. Named sandboxes persist until explicitly removed and appear in `list` across sessions.

| Argument | Type | Default | Meaning |
| --- | --- | --- | --- |
| `from` | string | | ID or name of an existing stopped sandbox whose disk should be copied |
| `name` | string | | Unique name on this host: a lowercase letter followed by up to 31 lowercase letters, digits, or hyphens |
| `cpus` | integer | `2` | Number of vCPUs, up to the host's core count |
| `memory_mib` | integer | `2048` | Memory in MiB, from `128` up to half of host memory |
| `network` | boolean | `true` | Whether the sandbox has outbound internet access |
| `image` | string | | Public OCI image reference to boot instead of the default Wolfi image (such as `python:3.12` or `node:22-bookworm-slim`). Commands run as `root` with that image's environment |

## list

Lists sandboxes created through MCP, showing each sandbox's ID, name, running state, active command count, creation and last-used timestamps, and disk usage. The session's default sandbox is marked. CLI-created sandboxes (`enclo new`) are included in the total count but omitted from the list. Takes no arguments.

## stop

Terminates a running command immediately instead of waiting for its timeout. Pass `exec_id` to stop one command, or omit it to stop all running commands started by this session in that sandbox. The sandbox stays running with its files and background processes intact. Use `shutdown` to power off the sandbox.

| Argument | Type | Meaning |
| --- | --- | --- |
| `sandbox` | string | Target sandbox ID or name |
| `exec_id` | integer | Command ID to terminate. Omit to stop all running commands started by this session in the sandbox |

## shutdown

Powers off a sandbox. Running commands and background processes terminate, while files on disk are preserved for the next `run`. Sandboxes also shut down automatically after 15 minutes of inactivity, so call `shutdown` when you want a clean restart or want to free host memory immediately.

| Argument | Type | Meaning |
| --- | --- | --- |
| `sandbox` | string | Target sandbox ID or name |

## remove

Permanently deletes an MCP-created sandbox and its disk. Sandboxes created manually with the CLI cannot be removed through this tool.

| Argument | Type | Default | Meaning |
| --- | --- | --- | --- |
| `sandbox` | string | | ID or name of the sandbox to delete. Required |
| `force` | boolean | `false` | Terminate any running commands in the sandbox before deleting it |
