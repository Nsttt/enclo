---
title: Base image and pre-installed tools
description: The default Wolfi Linux image, pre-installed languages, Docker, coding agents, utilities, and custom OCI images.
---

# Base image and pre-installed tools

Every sandbox starts from the same default image: [Wolfi](https://wolfi.dev) Linux with glibc 2.44 on a Linux 7.3 kernel, matching your host architecture (`aarch64` on Apple silicon, `x86_64` on Linux and Windows x86-64). All of the tools below are ready when the first command runs.

## First-run download

Because the base image is about 4 GB unpacked, it is downloaded separately from the `enclo` binary. Either `enclo setup` or your first sandbox downloads it once (about 2.8 GB compressed), verifies it against the checksum pinned by your enclo release, and caches it under `~/.enclo/data/rootfs/`. Every sandbox boots from that shared copy, and upgrades that use the same image do not download it again.

While the download is running, `enclo exec` and `enclo run` display progress and wait. An agent's `run` tool waits up to 30 seconds and then reports download progress so it can retry once finished. To pull the image ahead of time:

```sh
enclo image pull default
```

## User account and sudo

- Commands run as `user` (uid 1000) in `/home/user`.
- Passwordless `sudo` is enabled. Install additional packages with `sudo apk add <package>`.
- `user` belongs to the `docker` group, so `docker` runs without `sudo`.
- Files copied with `push` are owned by `user` and land in `~/<name>` unless you specify a different destination.
- To reuse installed packages across future sessions, prepare a sandbox once and set it as `session.base`. See [Sandboxes](./sandboxes#starting-every-session-from-a-prepared-sandbox).

## Languages and runtimes

Versions shipped in the current default image (run `<tool> --version` inside a sandbox to confirm):

| Tool | Version | Notes |
| --- | --- | --- |
| `node` / `npm` / `npx` | Node.js 24.22, npm 12.2 | `npm install -g` installs into `~/.local` with no `sudo` needed |
| `nvm` | 0.41.0 | `nvm install 22` (or `nvm install` next to an `.nvmrc`) makes that version the default `node` for later commands; `nvm use system` returns to Node.js 24 |
| `pnpm` | 11.8 | |
| `bun` / `bunx` | 1.4.5 | |
| `deno` | 2.8.2 | |
| `python3` / `pip` | Python 3.12.16, pip 26.3 | Development headers included so native wheels build |
| `uv` / `uvx` | 0.13.12 | |
| `go` | 1.27.4 | |
| `rustc` / `cargo` | 1.100.1 | |
| `java` / `javac` | OpenJDK 21.0.13 | `JAVA_HOME` is preconfigured |
| `mvn` / `gradle` / `sbt` | Maven 3.10.2, Gradle 8.14.3, sbt 2.1.2 | |
| `kotlin` / `kotlinc` | 2.4.21 | |
| `ruby` / `gem` / `bundle` | Ruby 4.0.10, Bundler 4.1 | |
| `php` / `composer` | PHP 8.5.13, Composer 2.11.3 | |
| `erl` / `elixir` / `mix` | Erlang/OTP 26, Elixir 1.17.3 | |
| `dotnet` | .NET SDK 10.0.114 | |
| `R` / `Rscript` | 4.6.2 | |
| `gcc` / `g++` / `clang` / `cmake` / `ninja` / `make` | GCC 16.2, Clang 19.1.7, CMake 4.5.1, GNU Make 4.4.1 | Includes `build-base`, autotools, and `pkgconf` |

## Docker

| Tool | Version |
| --- | --- |
| `docker` | Docker 29.10.1 with BuildKit |
| `docker compose` | Compose 5.8.1 |
| `docker buildx` | 0.39.1 |

- Docker starts automatically on boot and is ready a few seconds after the first command. In scripts, wait for it with `until docker info >/dev/null 2>&1; do sleep 1; done`.
- Images, containers, and build caches live on the sandbox's own disk, so they persist across shutdowns and are included when cloning a sandbox.
- Published container ports are reachable inside the sandbox on `127.0.0.1`.
- Docker daemon logs are written to `/var/log/docker.log`.

## Coding agents

The image pins the coding agent CLIs to the versions below rather than auto-updating them. Newer enclo releases ship updated versions. Sign in with each tool's own `login` command.

| Tool | Version |
| --- | --- |
| `claude` | Claude Code 2.1.334 |
| `codex` | Codex CLI 0.172.0 |
| `opencode` | OpenCode 1.19.6 |
| `cursor-agent` / `agent` | Cursor CLI 2026.12.02 |

To use a different version inside a sandbox, install it as `user` (for example with `npm install -g`). It lands in `~/.local/bin`, which comes first on `PATH` and takes precedence over the pre-installed binary.

## Version control

| Tool | Version |
| --- | --- |
| `git` | 2.56.1 |
| `git lfs` | 3.8.1 |
| `gh` | 2.106.0 |
| `ssh` | OpenSSH 10.6p2 |

## Utilities

| Tool | Version |
| --- | --- |
| `rg` (ripgrep) | 16.0.0 |
| `fd` | 10.5.2 |
| `jq` | 1.8.2 |
| `curl` / `wget` | curl 8.23.0, GNU Wget 1.25 |
| `chromium` | Chromium 149 (headless: `chromium --headless=new --no-sandbox`) |
| `ffmpeg` | 9.1 |
| `sqlite3` | 3.54.1 |
| `vim` / `nano` / `less` | Vim 9.2 |
| `ip` / `dig` / `nc` | iproute2, BIND 9.20 tools, OpenBSD netcat |
| `htop` / `ps` / `strace` | procps, psmisc |
| `zip` / `unzip` / `xz` / `zstd` / `tar` | GNU tar |

Install additional packages with `sudo apk add <package>`. Search available packages with `apk search <name>` in [Wolfi's repository](https://packages.wolfi.dev/os), including alternate versions like `sudo apk add nodejs-22` or `python-3.13`.

## Environment defaults

| Setting | Value | Notes |
| --- | --- | --- |
| `LANG` and `LC_ALL` | `en_US.UTF-8` | `sort` orders lines differently from `C.UTF-8`; set `LC_ALL=C.UTF-8` in scripts that expect byte order |
| `PATH` | `~/.local/bin`, `~/.bun/bin`, `~/.cargo/bin`, and `~/go/bin` first | User-installed tools take precedence over pre-installed versions |
| `/bin/sh` | BusyBox `ash` | Use `#!/bin/bash` for scripts that rely on bash features |
| `localhost` | Resolves to `::1` first | Connect to `127.0.0.1` for servers listening only on IPv4 |

Defaults are loaded from `/etc/enclo/env` (`KEY=VALUE`, one per line). Edit that file inside a sandbox to change its environment.

## Booting another OCI image

To boot a public OCI image instead of the default Wolfi image, pass `--image` (for example `enclo new --image python:3.12`) or set the `image` argument in the MCP `create` tool. Commands run as `root` using that image's own environment and installed packages. The first use pulls the image from its registry.

## Customizing the image definition

The default image is defined by [`guest/wolfi.yaml`](https://github.com/Nsttt/enclo/blob/main/guest/wolfi.yaml), [`guest/extras.lock`](https://github.com/Nsttt/enclo/blob/main/guest/extras.lock), and [`guest/rootfs`](https://github.com/Nsttt/enclo/tree/main/guest/rootfs). See [Building from source](./building) if you want to build a custom image.
