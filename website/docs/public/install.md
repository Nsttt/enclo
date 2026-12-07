# Set up enclo for your coding agent

enclo runs local microVM sandboxes for agent harnesses like Claude Code,
Codex and OpenCode. Each sandbox is a Wolfi Linux VM on this machine with common languages,
Docker and git installed and outbound internet access. No host directory is
mounted in it, so the agent can clone repositories, install packages and run
code it has not read without touching the user's files. The agent reaches
sandboxes through nine MCP tools that `enclo mcp` serves over stdio.

Install the CLI, connect the harness you are running in, and verify that a
sandbox boots. Adding sandbox guidance to the project's agent instructions is
optional; ask before changing them.

## Before you start

- Supported hosts: Apple silicon Macs, Linux x86-64 with glibc 2.34 or newer,
  and Windows x86-64. Intel Macs are not supported. Linux arm64 has no prebuilt
  release; tell the user and point them to
  https://enclo.nstlopez.com/guide/building instead of building it yourself.
- enclo needs hardware virtualization on the host. If you are running inside a
  container, a cloud VM without nested virtualization, or a remote sandbox,
  sandboxes cannot boot there. Say so and stop rather than working around it.
- Ask the user before running anything with `sudo` or as administrator. The
  install itself never needs it.

## 1. Install

Check for an existing install first: run `enclo version`, and if `enclo` is not
found by name, try the per-user paths the installers use
(`~/.local/bin/enclo version`, or
`& "$env:LOCALAPPDATA\Programs\enclo\current\bin\enclo.exe" version` on
Windows). If one prints a version, enclo is installed: use that path and skip to
**Connect the harness** unless the user asked for an upgrade. To upgrade an
install that came from Homebrew (`brew list enclo` succeeds), use
`brew upgrade enclo`; otherwise rerun the installer below, which replaces the
current release.

Choose **one** method for this machine.

macOS (Apple silicon) and Linux x86-64:

```sh
curl -fsSL https://enclo.nstlopez.com/install.sh | sh
```

On a Mac that already uses Homebrew, this works too:

```sh
brew install nsttt/enclo/enclo
```

Windows x86-64, in PowerShell:

```powershell
irm https://enclo.nstlopez.com/install.ps1 | iex
```

The installers verify the download against `SHA256SUMS` and install without
`sudo`: into `~/.local` on macOS and Linux, and into
`%LOCALAPPDATA%\Programs\enclo` on Windows, added to the user `PATH`. If the
installer says `~/.local/bin` is not on `PATH`, call enclo by its full path
(`~/.local/bin/enclo`) for the rest of this guide and show the user the line
it printed for their shell profile; do not edit their profile without asking.

On Windows, your shell keeps the `PATH` it started with, so `enclo` is not
found by name until a new session. Call it by its full path for the rest of
this guide: `& "$env:LOCALAPPDATA\Programs\enclo\current\bin\enclo.exe"`.

Then check the platform prerequisites:

- **Linux:** the user must be able to open `/dev/kvm`. If `/dev/kvm` does not
  exist, virtualization is off or unavailable (disabled in firmware, or this
  is a VM without nested virtualization); run `enclo doctor`, show the user its
  output and stop. If it exists but `test -r /dev/kvm -a -w /dev/kvm` fails,
  ask the user to run `sudo usermod -aG kvm "$USER"` and log in again. You
  cannot finish setup until they have.
- **Windows:** sandboxes need the Windows Hypervisor Platform. If `enclo doctor`
  reports it missing, ask the user to run
  `Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform` in an
  elevated PowerShell window and restart.

## 2. Connect the harness

Register enclo with the harness you are running in, not every harness on the
machine:

```sh
enclo setup claude-code   # Claude Code (the CLAUDECODE env var is set)
enclo setup codex         # Codex (CODEX_* env vars are set)
```

`enclo setup` with no argument registers both, whichever are on `PATH`; use it
when the user asks for both.

`enclo setup` first runs `enclo doctor`, which boots a test sandbox, and stops
without registering anything if a check fails. On the first run it downloads
the base image, about 2.8 GB compressed, which can take several minutes. Give
the command a long timeout or run it in the background and wait for it; do not
cancel and retry it. Running it again later is safe: it replaces an existing
registration.

If doctor fails, show the user its output. It names the missing prerequisite
and how to fix it.

For OpenCode, which `enclo setup` does not register yet, add the server with
OpenCode's own CLI, using the full path to the `enclo` you verified in step 1
(for example `~/.local/bin/enclo` expanded to an absolute path, or
`%LOCALAPPDATA%\Programs\enclo\current\bin\enclo.exe` on Windows). Quote the
path, since it can contain spaces:

```sh
opencode mcp add enclo --global -- "/full/path/to/enclo" mcp
```

Run `enclo doctor` first, since this path skips the check `enclo setup` does.
Drop `--global` only if the user wants enclo in this project alone. If this
OpenCode version's `mcp add` takes no arguments and opens an interactive
wizard instead, ask the user to run `opencode mcp add` and choose a local
server named `enclo` with that same command.

For another MCP client, run `enclo setup --print` and add the JSON entry it
shows (command: the full path to `enclo`, args: `["mcp"]`) to that client's MCP
configuration.

If the user runs Codex non-interactively with `codex exec`, enclo's tools need
pre-approval. Registering enclo already created an `[mcp_servers.enclo]` table
in Codex's `config.toml`, under `$CODEX_HOME` when it is set and `~/.codex`
otherwise. Ask before adding this key to that existing table;
a second `[mcp_servers.enclo]` header makes the file invalid TOML:

```toml
default_tools_approval_mode = "approve"
```

## 3. Verify

- `enclo doctor` passes.
- `claude mcp list`, `codex mcp list` or `opencode mcp list` shows an `enclo`
  entry.

The current session does not load new MCP servers. Tell the user to start a new
session (in Claude Code, `/mcp` also lists the servers it loaded) and then try:

> Clone https://github.com/pypa/sampleproject in a sandbox and run its tests.

## 4. Ask before adding agent instructions

The MCP server already tells the model how to use its tools, so this step is
optional. Ask the user and **wait for their answer**:

> enclo is set up. Do you want me to add a short "Sandboxes" section to this
> project's AGENTS.md or CLAUDE.md so agents reach for a sandbox more
> consistently? I'll show you the text first.

No answer or "not now" means stop. If they say yes, take the exact block that
`enclo setup --print` prints, show it, and append it to the file they choose.
Do not rewrite or reorder existing instructions, and do not edit personal or
global agent profiles unless they ask for that file by name.

## Reference

- Quickstart: https://enclo.nstlopez.com/guide/quickstart
- Connect your harness: https://enclo.nstlopez.com/guide/harnesses
- MCP tools: https://enclo.nstlopez.com/reference/mcp-tools
- Security boundaries and limits: https://enclo.nstlopez.com/guide/limitations
- To remove enclo: `enclo setup --remove` unregisters it; `enclo uninstall`
  also deletes sandboxes and images, so confirm with the user before running it.
