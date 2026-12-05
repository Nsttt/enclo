---
title: Configuration
description: Reference for enclo config keys, environment variables, and precedence rules.
---

# Configuration

`enclo config` reads and updates persistent defaults stored in `$ENCLO_HOME/config.json`.

```sh
enclo config                                    # list every key, its value, and its source
enclo config get sandbox.defaults.memory
enclo config set sandbox.defaults.memory 1024MiB
enclo config unset sandbox.defaults.memory
```

## Keys

| Key | Value | Default |
| --- | --- | --- |
| `sandbox.defaults.cpus` | Number of vCPUs | `2` |
| `sandbox.defaults.memory` | `2048MiB`, `2GiB`, or a bare number of MiB | `2048MiB` |
| `sandbox.defaults.idle_timeout` | `90s`, `15m`, `2h`, `1d`, or a bare number of seconds (`0` disables timeout) | `15m` |
| `session.base` | Name or ID of an existing sandbox to clone for every new session | None (sessions start fresh) |
| `prune.older_than` | `14d`, or a bare number of days | `14d` |
| `network.open` | `true` or `false`; allows `--network open` on CLI sandboxes (never enabled for MCP sandboxes) | `false` |

Example configuration file:

```json
{
  "sandbox": { "defaults": { "cpus": 2, "memory": "2048MiB", "idle_timeout": "15m" } },
  "session": { "base": "dev" },
  "prune": { "older_than": "14d" },
  "network": { "open": false }
}
```

Unknown keys inside a known section fail validation and name the offending file and key so typos are caught early. `enclo config unset` edits the raw file directly, so you can remove an invalid key even if the file fails to load.

## Environment variables

| Variable | What it sets |
| --- | --- |
| `ENCLO_HOME` | Directory for sandboxes and configuration (default `~/.enclo`) |
| `ENCLO_CONTEXT` | Context name to target instead of the active context |
| `ENCLO_CPUS` | Overrides `sandbox.defaults.cpus` |
| `ENCLO_MEMORY_MIB` | Overrides `sandbox.defaults.memory`, in MiB |
| `ENCLO_IDLE_TIMEOUT_SECS` | Overrides `sandbox.defaults.idle_timeout`, in seconds |
| `ENCLO_MEMORY_OVERCOMMIT` | Multiplier applied to the host memory capacity budget (default `1.0`) |
| `ENCLO_KRUN_LOG` | Set to `debug` to print VMM diagnostic logs |

## Precedence

Command-line flags override environment variables, and environment variables override `config.json`. For example, `enclo new --memory 4096` allocates 4096 MiB regardless of `ENCLO_MEMORY_MIB` or `config.json`.

Regardless of configuration, a single sandbox is capped at your host's core count for vCPUs and half of host memory.
