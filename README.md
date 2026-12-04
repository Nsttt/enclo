# Enclo

Enclo gives an AI agent harness sandboxes on your own machine. Each sandbox
is a microVM running [Wolfi](https://wolfi.dev) Linux with the usual
languages, Docker and coding agents installed, so Claude Code or Codex can
clone a repository, build it and run its tests with no access to your
files.

## Quickstart

### 1. Install

On an Apple silicon Mac, or Linux x86-64 with glibc 2.34 or newer:

```
curl -fsSL https://enclo.nstlopez.com/install.sh | sh
```

On Windows x86-64, in PowerShell:

```
irm https://enclo.nstlopez.com/install.ps1 | iex
```

The scripts pick the release for the machine, check it against the
release's `SHA256SUMS`, and install it with no sudo and no administrator:
under `~/.local` on macOS and Linux, which they say to add to `PATH` if it
is missing, and under `%LOCALAPPDATA%\Programs\enclo` on Windows, which
goes on the user `PATH`. On a Mac, `brew install nsttt/enclo/enclo`
installs the same release. The [quickstart](https://enclo.nstlopez.com/guide/quickstart)
has the options and what each system needs: a `/dev/kvm` your user can
open on Linux, the Windows Hypervisor Platform on Windows.

This needs internet access. The release carries the VMM and pins the
image sandboxes boot, which is about 4 GB: `enclo setup`, or else the first
sandbox, downloads it, about 3 GB compressed, and every later one starts
from that copy. `enclo image pull default` downloads it ahead of time.
Linux arm64 has no release yet: build from a clone, following [Building
from source](docs/building.md), and run `make install` in place of the
`make m0` that ends its steps.

### 2. Connect your harness

```
enclo setup
```

Setup boots a sandbox to check the install, which the first time waits for
the image to download, then registers `enclo mcp` as an MCP server with
Claude Code and Codex, whichever are on your `PATH`. It runs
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
| Type | A microVM running Wolfi Linux, with glibc and your machine's architecture. Commands run as `user`, with passwordless sudo. [The sandbox image](#the-sandbox-image) has what is in it |
| Size | By default 2 vCPUs, 2048 MiB of memory and a 64 GiB sparse disk. A fresh one takes about 5.5 MB on your disk |
| Network | The internet. Loopback, private ranges and the cloud metadata address are refused |
| Lifetime | The first command boots it, in about 0.2 s on Apple silicon, and it stays up. It shuts down after 15 minutes with no command running, and the next command boots it again |
| Kept between commands | Files and packages, always. Processes, while it is up |
| Your files | None. No directory of your machine is shared. `push` copies one in |

An agent's session has one sandbox, created on the first call and kept
afterwards. The agent gets nine tools:

| Tool | What it does |
| --- | --- |
| `run` | Runs a shell command as `user` and returns the exit code, stdout and stderr. Several can run at once. Past 45 seconds it returns an `exec_id`, and calling `run` again with it waits for more |
| `write_file` | Writes text to a file, up to 5 MiB, and creates its parent directories |
| `read_file` | Reads a text file, or with `encoding: "base64"` any file |
| `push` | Copies a directory of your machine into the sandbox, leaving out what `.gitignore` does |
| `create` | Makes another sandbox, empty or a copy of an existing sandbox's disk, running or not |
| `list` | Lists the sandboxes the tools made. Yours are counted and not shown |
| `stop` | Ends a command and leaves the sandbox up |
| `shutdown` | Powers a sandbox off. Its files stay, and the next `run` boots it |
| `remove` | Deletes a sandbox the tools made, and everything on its disk |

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
into `AGENTS.md` for Codex or `CLAUDE.md` for Claude Code. `enclo setup
--print` prints it too:

```markdown
## Sandboxes

Use the enclo tools to run code you have not read, to install packages,
and for builds and tests that should not touch this computer.

- A sandbox is a Wolfi Linux microVM. Commands run with bash as `user` in
  /home/user, with passwordless sudo. Node.js, Python, Go, Rust, Java, Ruby,
  PHP, .NET, Docker, git and gh are installed, and `sudo apk add` installs
  more. It uses glibc and this computer's CPU, arm64 on Apple silicon, so
  most prebuilt Linux binaries for that CPU run as they are.
- Node.js is 24. `nvm install 22`, or `nvm install` by an .nvmrc, switches
  every later command to another version, and `nvm use` between them.
- It has internet access and no access to this computer: no directory of it
  is shared. Copy a project in with `push`, which leaves out what .gitignore
  does, and read files back with `read_file`, with `encoding: "base64"` for
  binary ones.
- The sandbox stays up between calls. The first `run` boots it and later
  ones start at once. Files and packages always persist.
- For a big build, `create` one with more `cpus` and `memory_mib` before
  the first `run`. `create` with a `name`, set it up and `shutdown` to keep
  it: a later session starts from a copy with `create` and `from`.
- Background processes persist while the sandbox is up, and it shuts down
  after 15 minutes with no command running, even if a server in it is still
  serving. Start a server with `nohup CMD > /tmp/server.log 2>&1 &` and use
  it from later calls. What a background process prints after its command
  returned is lost unless it is redirected.
- Several commands can run at once.
- A command that takes over 45 seconds comes back with an `exec_id`. Call
  `run` again with it to wait for more.
- `stop` ends a command and leaves the sandbox up. `shutdown` powers the
  sandbox off, and the next `run` boots it again with its files.
- Docker and Compose run inside the sandbox, a few seconds after it boots.
- The first sandbox downloads enclo's image, which takes a few minutes once.
  A call that says so works when you try it again a little later.
```

## From a terminal

The same thing by hand, which helps when something goes wrong:

```
enclo doctor                    # checks the install and boots a sandbox
enclo new --name dev            # prints an id such as sb_k3m9x2pq
enclo exec dev "python3 --version && docker info"
enclo exec dev -- ls -la /home/user
enclo push dev ~/code/app       # to ~/app, without what .gitignore leaves out
enclo pull dev ~/app/dist .     # back out, as cp would
enclo ls
enclo kill dev                  # ends the running command, the sandbox stays up
enclo stop dev                  # shuts it down, keeping its disk
enclo rm dev
enclo prune                     # removes old unnamed sandboxes the tools made
enclo config set sandbox.defaults.memory 1024MiB
```

Every command takes `--json` and prints one JSON document. A failure ends
with a line `{"error": ..., "error_code": ...}`, and `enclo exec --json
--stream` prints the output as JSON lines while it runs. `enclo help` has
the rest.

## The sandbox image

Every sandbox boots [Wolfi](https://wolfi.dev) unless you ask for another
image. Wolfi is the Linux distribution Chainguard builds its container
images from. It uses glibc and `apk`, and its packages are rebuilt soon after
upstream releases and security fixes. Since it is glibc, the prebuilt Linux
binaries that release pages and installers hand out run as they are.

The image holds what an agent reaches for: Node.js 24 with npm, pnpm, bun
and deno, Python 3.12 with pip and uv, Go, Rust, Java 21 with Maven, Gradle
and Kotlin, Ruby, PHP, Elixir, .NET 10, R, GCC and Clang, Docker with
Compose and BuildKit, git and gh, Chromium and ffmpeg, and the Claude Code,
Codex, OpenCode and Cursor command lines. Commands run as `user`, who has
passwordless sudo, and Docker starts with the sandbox.
[Base image and pre-installed tools](https://enclo.nstlopez.com/guide/base-image)
lists every version. Anything else is one command away:

```
enclo exec dev "sudo apk add postgresql-17"
```

The image is about 4 GB, so a release does not carry it. It pins it, by
checksum, and the first sandbox downloads it, 2.8 GB compressed, into
`~/.enclo/data/rootfs`. A release that pins the same image downloads
nothing.

A sandbox can boot any public OCI image instead: `enclo new --image
python:3.12`, `enclo run --image node:22-bookworm-slim COMMAND`, or the
`image` argument of the MCP `create` tool. The first use pulls the image
and builds a root image from it, which can take a minute. Commands then run
as root with the image's environment. `enclo image ls` lists what is built,
`enclo image pull REF` builds one ahead of time and `enclo image rm REF`
removes it. `wolfi` and `default` name the image that comes with enclo, and
`alpine` is Docker Hub's Alpine, pulled like any other.

What the default image holds is pinned in the repository: Wolfi's packages
in `guest/wolfi.yaml` and `guest/wolfi.lock`, the coding agents Wolfi does
not package in `guest/extras.lock`, and enclo's own files, such as the sudo
rule and the script that starts Docker, in `guest/rootfs`.
[Building from source](docs/building.md#the-sandbox-image) says how to
change what a new sandbox comes with.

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
- Release 0.1.0 was tested on macOS arm64, and on Linux arm64 in a virtual
  machine. Version 0.2.0, which keeps sandboxes up, ran only on macOS arm64.
  On a Linux host that is itself a virtual machine, boot is slow and grows
  with the sandbox's memory: about 15 s at the default 2048 MiB and under
  2 s at 1024 MiB on the one we tried. `enclo doctor` says so when it sees
  it, and `enclo config set sandbox.defaults.memory 1024MiB` changes the
  default.
- Release 0.3.0 for Linux x86-64 was installed with its `install.sh` on one
  Debian 13 virtual machine with nested KVM, where `enclo doctor` passed and
  a sandbox booted in under a second. Bare metal and other distributions
  have not run it yet.
- Release 0.4.0, the full image on libkrun 2, ran from its tarballs on
  an M4 Max with macOS 27 and, for Linux x86-64, under WSL2 on Windows 11
  with nested KVM. On both `enclo doctor` passed, commands ran as `user`
  with sudo, and Docker ran. Its image downloaded on first use from the
  release. It has not run through `brew upgrade` or on bare-metal Linux.
- Native Windows x86-64, with no WSL, on the Windows Hypervisor Platform,
  is built from source and ran on one Windows 11 machine: `enclo doctor`
  passed, sandboxes booted in under a second, and the CLI and the MCP
  server worked. Release 0.5.1 is the first with a Windows zip, which
  `install.ps1` installs. CI builds it and checks its files against the
  signed manifest, but it has not been booted on Windows yet. [Building
  enclo](docs/building.md#on-windows) has the steps to build it.
- `enclo setup` was run against temporary Claude Code and Codex
  configuration directories, never a real one. A Claude Code session then
  used the server as setup registered it. For Codex, setup wrote the
  expected entry, and the session that used the tools got the same settings
  on its command line.
- Each running sandbox holds its memory until it shuts down, and nothing
  stops you from starting more than the machine has. `enclo stop --all`
  powers every one off.
- A sandbox shuts down after 15 minutes with no command running, even if a
  server in it is still serving. `enclo new --idle-timeout 0` makes one
  that stays up until it is stopped.
- What a background process prints after its command returned is
  discarded, unless the command redirected it to a file.
- A command that times out is ended, and the sandbox goes on running with
  its files and its other processes.
- Run `enclo stop --all` before `brew upgrade`. A sandbox that is up keeps
  the version it booted with until it is stopped.
- Docker runs inside a sandbox, and so do containers' published ports, on
  the sandbox's own `127.0.0.1`. Its images and build cache are on the
  sandbox's disk.
- A sandbox made before the default image became Wolfi cannot run commands
  any more: its disk holds Alpine's `/bin` and `/lib`, which hide Wolfi's,
  so a command fails with `cannot run sh`. `enclo pull` still copies its
  files out, since it needs nothing from the image. Then remove it with
  `enclo rm` and make a new one.
- No directory of your machine is shared with a sandbox. Code gets in with
  `git clone`, `push` or `write_file`, and results come out through command
  output, `read_file` or `enclo pull`. The MCP tools cannot write to your
  machine.
- A sandbox gets at most your machine's cores as vCPUs and half its memory.
- The MCP `list` and `remove` tools see only the sandboxes the tools made.
  When a harness session starts, its server removes the unnamed ones nobody
  used for 14 days. `enclo prune` does the same by hand, and
  `enclo rm --all` removes every sandbox.
- On macOS nothing confines the process that runs the VM yet, so a guest
  that escapes the VM lands in your user account. The
  [security document](docs/design/07-security.md) has the detail.
- Every process of your user can drive enclo. It protects the machine from
  code in a sandbox, not from the harness itself.

## How it works

A sandbox is a private disk under `~/.enclo`. The first command boots a
microVM on that disk, with a supervisor process beside it that runs
commands and records their results, and the VM stays up until it is stopped
or has had nothing to do for its idle timeout. On an Apple M1 Max a cold
command takes about 0.25 s with the boot, and a warm one about 5 ms. Moving
a 70 MiB file in takes about 0.3 s. `enclo mcp` is an MCP server on stdio
that does the same for a harness.

Both talk to a daemon of your own, on a socket in `~/.enclo` that only your
user can open. The first command starts it, and it exits after ten minutes
with nothing to do. It keeps track of the sandboxes, removes an unnamed one
a day after it was made, and refuses to boot more than the machine has
memory for. Killing it interrupts nothing: each sandbox that is up has its
own supervisor, and the next command starts a daemon that finds it.
`enclo status` says whether the daemon runs, `enclo node` what the machine
has and holds, and `enclo uninstall` takes everything off again.

## Where this is going

This is an interim shape. The [design documents](docs/design/README.md)
describe where it is headed, and the
[roadmap](docs/design/08-roadmap.md) says what comes first and what is
built already.

## Development

```
make test    # unit tests and the network stack's tests, no VM needed
make m0      # boots one guest through enclo-shim and runs commands in it
make e2e     # drives the enclo command and its MCP server on real VMs
```

The documentation site is in `website/`, built with Rspress. Run
`pnpm install` and `pnpm dev` there to work on it, and `pnpm build` writes
it to `website/doc_build`. Pushes to `main` that change `website/` deploy
it to https://enclo.nstlopez.com through Workers Builds.

[Building from source](docs/building.md) has every distribution tested,
running `enclo-shim` by hand, the other commands and the repository layout.

## License

MIT.
