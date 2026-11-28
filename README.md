# Enclo

Enclo gives an AI agent harness sandboxes on your own machine. Each sandbox
is a libkrun microVM running Alpine Linux, so Claude Code or Codex can clone
a repository, install packages and run code with no access to your files.

## Quickstart

### 1. Install

On an Apple Silicon Mac with [Homebrew](https://brew.sh):

```
brew install nsttt/enclo/enclo
```

This needs internet access and no sudo. Homebrew installs libkrun, and the
install downloads Alpine's root filesystem from Alpine and builds the guest
image from it.

On Linux there is no package yet, so you build from a clone on a machine
with `/dev/kvm`. [Building from source](docs/building.md) has the steps for
each distribution tested. Run `make install` in place of the `make m0` that
ends them. It installs under `~/.enclo` and prints the `PATH` line to add
to your shell's startup file.

### 2. Connect your harness

```
enclo setup
```

Setup boots a sandbox to check the install, then registers `enclo mcp` as an
MCP server with Claude Code and Codex, whichever are on your `PATH`. It runs
these for you, with the path of your `enclo`. After a build from source
that path is `~/.enclo/bin/enclo`:

```
claude mcp add --scope user enclo -- /opt/homebrew/bin/enclo mcp
codex mcp add enclo -- /opt/homebrew/bin/enclo mcp
```

Any other harness that takes its MCP servers as JSON gets this entry:

```json
{"mcpServers":{"enclo":{"command":"/opt/homebrew/bin/enclo","args":["mcp"]}}}
```

`enclo setup --print` prints all three with your paths and registers
nothing, and `enclo setup --remove` takes the registration out again.
`claude mcp list` and `codex mcp list` show the entry once it is there. Now
start a new session of your harness, because it loads its tools when it
starts.

### 3. Use it

Ask your agent for a sandbox in plain words:

```
Clone https://github.com/pypa/sampleproject in a sandbox and run its tests.
Run this script in a sandbox first and show me what it prints.
Download that installer in a sandbox, run it, and tell me what it changed.
```

The first is the one we ran. Claude Code 2.1.332 and Codex CLI 0.172.0 each
installed git and python3 in a sandbox, cloned that repository and ran its
unit tests through the enclo tools.

| Property | Value |
| --- | --- |
| Type | A microVM running Alpine Linux 3.24.4, with your machine's architecture |
| Size | By default 2 vCPUs, 2048 MiB of memory and an 8 GiB sparse disk. A fresh one takes about 5 MB on your disk |
| Network | The internet. Loopback, private ranges and the cloud metadata address are refused |
| Kept between commands | Files, and packages installed with `apk add` |
| Not kept | Processes. Each command is one boot, about 0.2 s of overhead on Apple silicon |
| Your files | None. No directory of your machine is shared |

An agent's session has one sandbox, created on the first call and kept
afterwards. The agent gets seven tools:

| Tool | What it does |
| --- | --- |
| `run` | Runs a shell command as root and returns the exit code, stdout and stderr. Past 45 seconds it returns an `exec_id`, and calling `run` again with it waits for more |
| `write_file` | Writes text to a file, up to 5 MiB, and creates its parent directories |
| `read_file` | Reads a text file, or returns only the size when the file is binary |
| `create` | Makes another sandbox, empty or a copy of an existing sandbox's disk |
| `list` | Lists the sandboxes on this machine |
| `stop` | Ends the command that is running in a sandbox |
| `remove` | Deletes a sandbox and everything on its disk |

## Run Codex unattended

`codex exec`, the non-interactive mode, refused the tools with "MCP tool
call requires approval, but approval policy is never". It worked once they
were approved ahead of time. Add the last line here to the
`[mcp_servers.enclo]` table in `~/.codex/config.toml`:

```toml
[mcp_servers.enclo]
default_tools_approval_mode = "approve"
```

The test passed that setting on the command line, as
`-c 'mcp_servers.enclo.default_tools_approval_mode="approve"'`, so the file
form is untested. So is an interactive Codex session, which can ask you.

## Tell your agent when to use it

This is optional, since the server describes itself to the agent. Paste it
into `AGENTS.md` for Codex or `CLAUDE.md` for Claude Code:

```markdown
## Sandboxes

Use the enclo tools to run code you have not read, to install packages,
and for builds and tests that should not touch this computer.

- A sandbox is Alpine Linux and you are root. Install tools with `apk add`.
  Binaries built for glibc do not run as they are.
- Files and packages stay between calls. Processes do not, so start a
  server and use it inside one `run` command.
- A command that takes over 45 seconds comes back with an `exec_id`. Call
  `run` again with it to wait for more, or `stop` to end it.
```

## From a terminal

The same thing by hand, which helps when something goes wrong:

```
enclo doctor                    # checks the install and boots a sandbox
enclo new                       # prints an id such as sb_k3m9x2pq
enclo exec current "apk add git && git --version"
enclo exec current -- ls -la /root
enclo ls
enclo rm current                # current is the last one `enclo new` made
```

## What to know

- The Homebrew package is for Apple Silicon Macs, and `brew upgrade` brings
  later versions. On Linux you build from source.
- The release is signed ad hoc and Apple has not notarized it. Homebrew
  marks what a cask downloads as quarantined, and macOS refuses to run such
  a file unless it is notarized, so the cask takes that mark off enclo's
  own files. You are trusting the tap and the checksum in it, as you would
  with a Homebrew formula from any tap.
- The release was built on one Mac and installed from the tap on two, an M1
  Max with macOS 27.0.1 and an M4 Max with macOS 27.2.1. No other Mac and no
  earlier macOS has run it.
- It is tested on macOS arm64, and on Linux arm64 in a virtual machine. On
  a Linux host that is itself a virtual machine, boot is slow and grows with
  the sandbox's memory: about 15 s at the default 2048 MiB and under 2 s at
  1024 MiB on the one we tried. `enclo doctor` says so when it sees it, and
  `ENCLO_MEMORY_MIB=1024` changes the default. Linux x86-64 has not run the
  `enclo` command.
- `enclo setup` was run against temporary Claude Code and Codex
  configuration directories, never a real one. A Claude Code session then
  used the server as setup registered it. For Codex, setup wrote the
  expected entry, and the session that used the tools got the same settings
  on its command line.
- Processes do not persist between commands, so a dev server or a watcher
  cannot stay running in a sandbox across calls.
- The guest is Alpine only, with no way yet to start from another image.
  Tools built for glibc run only when installed in a compatible form.
- No directory of your machine is shared with a sandbox. Code gets in with
  `git clone` or `write_file`, and results come out through command output
  or `read_file`.
- A sandbox runs one command at a time. It gets at most your machine's
  cores as vCPUs and half its memory.
- A command that times out or is stopped loses what it wrote in its last
  seconds, because the VM ends with the disk mounted. The sandbox itself
  stays usable.
- Nothing removes old sandboxes. Each harness session that uses a tool
  leaves one behind until `enclo rm`. `enclo ls` lists them, and
  `enclo rm --all` removes every one.
- On macOS nothing confines the process that runs the VM yet, so a guest
  that escapes the VM lands in your user account. The
  [security document](docs/design/07-security.md) has the detail.
- Every process of your user can drive enclo. It protects the machine from
  code in a sandbox, not from the harness itself.

## How it works

A sandbox is a private disk under `~/.enclo`. For each command, enclo boots
a libkrun microVM on that disk, runs the command as root and shuts the VM
down, which is why files persist and processes do not. On an Apple M1 Max,
the check in `enclo doctor` booted a sandbox in 140 ms and ran a command,
212 ms in all. `enclo mcp` is an MCP server on stdio that does the same for
a harness. No daemon runs between commands.

## Where this is going

This is an interim shape. The [design documents](docs/design/README.md)
describe a daemon, long-lived sandboxes, images from OCI registries and
deploy to a remote machine, and none of that is built. The
[roadmap](docs/design/08-roadmap.md) says what comes first. "Enclo" is a
working name.

## Development

```
make test    # unit tests and the network stack's tests, no VM needed
make m0      # boots one guest through enclo-shim and runs commands in it
make e2e     # drives the enclo command and its MCP server on real VMs
```

[Building from source](docs/building.md) has every distribution tested,
running `enclo-shim` by hand, the other commands and the repository layout.

## License

Apache-2.0, to match libkrun and the projects around it.
