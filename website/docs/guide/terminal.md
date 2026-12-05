---
title: From a terminal
description: Run enclo sandbox operations directly from your terminal for debugging, scripting, and preparing base sandboxes.
---

# From a terminal

The `enclo` CLI runs the same sandbox operations that agents use over MCP. Use it for interactive work, scripting, troubleshooting, or setting up a reusable base sandbox.

```sh
enclo doctor                    # check the installation and boot a test sandbox
enclo new --name dev            # create a sandbox and print its ID (e.g. sb_k3m9x2pq)
enclo exec dev "python3 --version && docker info"
enclo exec dev -- ls -la /home/user
enclo push dev ~/code/app       # copy into ~/app, skipping .gitignore matches
enclo pull dev ~/app/dist .     # copy files back out
enclo ls
enclo kill dev                  # terminate the running command; keep the sandbox up
enclo stop dev                  # shut down the sandbox; keep its disk
enclo rm dev
enclo prune                     # remove unused temporary MCP sandboxes
enclo config set sandbox.defaults.memory 1024MiB
```

## Addressing sandboxes

Every command that targets a single sandbox accepts its ID (such as `sb_k3m9x2pq`), its name, or `current` for the most recently used sandbox.

## Running commands

Pass a command either as a single string (executed via `sh -c COMMAND`) or as separate arguments after `--`:

```sh
enclo exec current "sudo apk add htop && htop --version"
enclo exec current -- ls -la /home/user
```

`enclo run` creates a temporary sandbox, runs one command, and removes the sandbox when finished. Pass `--push DIR` to copy a local directory in first and run the command inside it:

```sh
enclo run --push . "make test"
```

## Targeting remote hosts

Use `enclo deploy user@host` to set up a remote Linux, macOS, or Windows host, then switch between hosts with `enclo use <context>` or pass `--context <name>` on individual commands. See [Remote hosts](./remote-hosts).

## Exit statuses

| Command | Status |
| --- | --- |
| `exec` and `run` | The command's exit status, `124` on timeout, or `125` if enclo failed or the sandbox went down |
| Every other command | `0` on success, `1` on failure, `2` on usage error |

## JSON output

Every command except `mcp` and `help` accepts `--json` and writes a single JSON document to stdout. Failures end with a line in the form `{"error": MESSAGE, "error_code": CODE}`. Pass `--stream` with `enclo exec --json` to receive output as newline-delimited JSON while the command runs.

See the [CLI reference](../reference/cli) for all commands, flags, and error codes.
