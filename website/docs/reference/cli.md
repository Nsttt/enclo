---
title: CLI
description: Reference for all enclo CLI commands, flags, exit statuses, JSON output, and error codes.
---

# CLI

`enclo help` prints this command summary:

```text
enclo new [--cpus N] [--memory MIB] [--from ID] [--idle-timeout DUR]
          [--name NAME] [--network POLICY] [--ttl DUR] [--image REF]
enclo exec ID [--timeout SECS] [--cwd DIR] [--env K=V]... COMMAND
enclo run [--cpus N] [--memory MIB] [--network POLICY] [--timeout SECS]
          [--image REF] [--push DIR] COMMAND
enclo push ID DIR [DEST] [--exclude PATTERN]... [--no-ignore]
enclo pull ID PATH [DEST]
enclo kill ID [EXEC | --all]
enclo prune [--older-than DAYS] [--dry-run]
enclo config [get KEY | set KEY VALUE | unset KEY]
enclo stop ID... | --all [--grace SECS]
enclo ls | use CONTEXT | context [ls | add NAME USER@HOST | rm NAME]
enclo rm ID... | --all [--force]
enclo doctor | status | node | deploy USER@HOST [--grant USER] [--remove]
enclo setup [claude-code|codex] [--print] [--remove] | uninstall [--yes]
enclo mcp | image [ls | pull REF | rm REF...]
enclo version | help
```

- `ID` is a sandbox ID (such as `sb_k3m9x2pq`), a sandbox name, or `current` for the most recently used sandbox.
- `COMMAND` is either a single string run via `sh -c COMMAND` or separate arguments after `--`.
- `DUR` is a number of seconds or a duration ending in `s`, `m`, `h`, or `d`. `0` disables the timeout.
- `POLICY` is `public` (default), `none` (or `--no-network`), or `open` (when `network.open` is enabled in config).
- `REF` is an OCI image reference (defaults to enclo's Wolfi base image).
- Pass `--context NAME` (or set `ENCLO_CONTEXT`) to run a command against a specific deployed host.

## Sandboxes

| Command | What it does |
| --- | --- |
| `enclo new` | Creates a sandbox and prints its ID. Supports `--from ID` (clone disk), `--name`, `--cpus`, `--memory`, `--idle-timeout`, `--ttl`, `--network` (or `--no-network`), and `--image` |
| `enclo ls` | Lists all sandboxes on the active context |
| `enclo stop` | Shuts down sandboxes cleanly while keeping their disks. `--grace SECS` sets the shutdown grace period before force-killing processes (up to 600) |
| `enclo rm` | Deletes sandboxes and their disks. Refuses sandboxes with running commands unless `--force` is passed |
| `enclo prune` | Deletes unnamed MCP-created sandboxes unused for 14 days (or `--older-than DAYS`). `--dry-run` lists matches without deleting |

## Commands in a sandbox

| Command | What it does |
| --- | --- |
| `enclo exec` | Runs a command in a sandbox, booting it if stopped. Supports `--timeout`, `--cwd`, and repeatable `--env K=V` |
| `enclo run` | Creates a temporary sandbox, runs one command, and deletes the sandbox afterward. `--push DIR` copies a directory in first and runs the command inside it |
| `enclo kill` | Terminates a running command (or `--all` of them) while leaving the sandbox running |

## Files

| Command | What it does |
| --- | --- |
| `enclo push` | Copies `DIR` into `DEST` (default `~/<name of DIR>`, i.e., `/home/user/<name of DIR>`), skipping `.gitignore` matches. Owned by `user`. `--exclude` adds patterns; `--no-ignore` copies everything |
| `enclo pull` | Copies `PATH` from the sandbox to `DEST` (default: current directory), with `cp`-like behavior |

## Images

| Command | What it does |
| --- | --- |
| `enclo image ls` | Lists cached root images on the active host |
| `enclo image pull REF` | Downloads an image ahead of time (`default` pulls the built-in Wolfi image) |
| `enclo image rm REF...` | Removes cached images from the host |

## Remote hosts and contexts

| Command | What it does |
| --- | --- |
| `enclo deploy USER@HOST` | Installs enclo on a remote Linux, macOS, or Windows host over SSH and saves it as a context. Supports `--name`, `--port`, `--grant USER` (Linux), `--no-use`, `--no-key`, `--dry-run`, `--remove`, and `--purge` (with `--remove`). See [Remote hosts](../guide/remote-hosts) |
| `enclo context ls` | Lists configured contexts and marks the active one |
| `enclo context add NAME USER@HOST` | Registers an existing remote enclo host as a context (`--port`, `--key`, `--remote-command`) |
| `enclo context rm NAME` | Removes a saved context |
| `enclo use CONTEXT` | Switches the active context (`local` returns to your local machine) |

## Setup, diagnostics, and maintenance

| Command | What it does |
| --- | --- |
| `enclo setup` | Registers `enclo mcp` with Claude Code and Codex. See [Connect your harness](../guide/harnesses) |
| `enclo doctor` | Checks installation prerequisites and boots a test sandbox |
| `enclo status` | Shows the active context, daemon status, sandbox counts, and committed host memory |
| `enclo node` | Prints host capacity, architecture, and supported network policies |
| `enclo config` | Lists, reads, and updates [configuration](./configuration) |
| `enclo mcp` | Runs the stdio MCP server started by a harness |
| `enclo uninstall` | Stops sandboxes, removes harness registrations, and deletes `ENCLO_HOME` (prompts unless `--yes` is passed) |
| `enclo version` | Prints the enclo version |

## Exit statuses

| Command | Status |
| --- | --- |
| `exec` and `run` | The command's exit status, `124` on timeout, or `125` if enclo failed (including invalid arguments) or the sandbox went down |
| Every other command | `0` on success, `1` on failure, `2` on usage error |

Interrupting `enclo exec` terminates only that command; the sandbox stays running along with any other processes inside it. Interrupting `enclo run` terminates the command and then removes the temporary sandbox.

## JSON output

Every command except `mcp` and `help` accepts `--json` and writes a single JSON document to stdout. On failure, the last line is:

```json
{"error": "no sandbox is called dev. `enclo ls` lists the ones there are", "error_code": "not_found"}
```

`enclo exec --json --stream` prints JSON lines as output arrives.

## Error codes

| Code | Meaning |
| --- | --- |
| `conflict` | Resource is busy (for example, a sandbox is currently stopping). Usually safe to retry |
| `not_found` | No sandbox, file, image, context, or config key exists with that name |
| `invalid_argument` | Invalid CLI argument or configuration value |
| `unavailable` | The VM failed to boot, went down during the operation, or its guest agent stopped responding |
| `quota_exceeded` | Too many concurrent commands or connections |
| `insufficient_storage` | Not enough disk space on the host or inside the sandbox |
| `image_not_found` | Required guest runtime or image files are missing |
| `not_supported` | Operation is unsupported on this platform or version |
| `unsafe_path` | An archive entry path was rejected |
| `host_full` | Booting the sandbox would exceed the host's CPU or memory capacity |
| `policy_denied` | Requested network policy is not permitted (for example, `open` when `network.open` is disabled) |
| `internal` | Any other unexpected error |
