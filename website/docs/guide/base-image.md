---
title: Base image and pre-installed tools
description: The OS image every sandbox boots and the versions of its languages, Docker, coding agents and utilities. The user, sudo, and how to install more.
---

# Base image and pre-installed tools

Every sandbox starts from the same image: [Wolfi](https://wolfi.dev) Linux
with glibc 2.44 on a Linux 7.3 kernel, for your host's architecture
(`aarch64` on Apple silicon, `x86_64` on Linux x86-64). The tools below are
ready when the first command runs.

## The first sandbox downloads it

The image holds about 4 GB, so it is not part of the enclo you install.
`enclo setup` downloads it while it checks the install, or else the first
sandbox you start does: about 2.8 GB compressed, checked against the
checksum your enclo release pins, and kept in `~/.enclo/data/rootfs/`. That
happens once: every later sandbox boots from the same copy, and an upgrade
that ships the same image downloads nothing.

While it downloads, `enclo exec` and `enclo run` say how far it is and wait.
An agent's `run` call answers that the image is downloading, and works when
it asks again. To download it ahead of time:

```sh
enclo image pull default
```

## The user and sudo

- Commands run as `user` (uid 1000), in `/home/user`.
- Passwordless `sudo` gives full root. Install more with
  `sudo apk add <package>`.
- `user` is in the `docker` group, so `docker` needs no `sudo`.
- Files you `push` belong to `user`, and `push` puts a directory in
  `~/<name>` unless you name another place.
- To keep what you install for new sandboxes, set up a sandbox once and
  make it the base. See
  [Sandboxes](./sandboxes#start-every-session-from-a-prepared-sandbox).

## Languages and runtimes

Versions measured on a new sandbox on 2026-12-02. Run `<tool> --version` in
your sandbox for the live value.

| Tool | Version | Notes |
| --- | --- | --- |
| `node` / `npm` / `npx` | Node.js 24.22, npm 12.2 | `npm install -g` installs into `~/.local`, no `sudo` needed |
| `nvm` | 0.41.0 | `nvm install 22`, or `nvm install` by an `.nvmrc`, makes that version the `node` of every later command. `nvm use system` returns to Node.js 24 |
| `pnpm` | 11.8 | |
| `bun` / `bunx` | 1.4.5 | |
| `deno` | 2.8.2 | |
| `python3` / `pip` | Python 3.12.16, pip 26.3 | Headers included, so wheels build |
| `uv` / `uvx` | 0.13.12 | |
| `go` | 1.27.4 | |
| `rustc` / `cargo` | 1.100.1 | |
| `java` / `javac` | OpenJDK 21.0.13 | `JAVA_HOME` is set |
| `mvn` / `gradle` / `sbt` | Maven 3.10.2, Gradle 8.14.3, sbt 2.1.2 | |
| `kotlin` / `kotlinc` | 2.4.21 | |
| `ruby` / `gem` / `bundle` | Ruby 4.0.10, Bundler 4.1 | |
| `php` / `composer` | PHP 8.5.13, Composer 2.11.3 | |
| `erl` / `elixir` / `mix` | Erlang/OTP 26, Elixir 1.17.3 | |
| `dotnet` | .NET SDK 10.0.114 | |
| `R` / `Rscript` | 4.6.2 | |
| `gcc` / `g++` / `clang` / `cmake` / `ninja` / `make` | GCC 16.2, Clang 19.1.7, CMake 4.5.1, GNU Make 4.4.1 | `build-base`, autotools and `pkgconf` too |

## Docker

| Tool | Version |
| --- | --- |
| `docker` | Docker 29.10.1 with BuildKit |
| `docker compose` | Compose 5.8.1 |
| `docker buildx` | 0.39.1 |

- Docker starts with the sandbox and is ready a few seconds after the first
  command. Wait for it in scripts:
  `until docker info >/dev/null 2>&1; do sleep 1; done`.
- Images, containers and the build cache are on the sandbox's own disk, so
  they persist across a shutdown, and a copy of a sandbox has them too.
- A container's published port answers inside the sandbox, on `127.0.0.1`.
- Docker's own log is `/var/log/docker.log`.

## Coding agents

The image pins these at the versions of its release. They do not update
themselves: a newer enclo brings newer ones. Each signs in with its own
`login` command.

| Tool | Version |
| --- | --- |
| `claude` | Claude Code 2.1.334 |
| `codex` | Codex CLI 0.172.0 |
| `opencode` | OpenCode 1.19.6 |
| `cursor-agent` / `agent` | Cursor CLI 2026.12.02 |

To run another version, install your own copy, for example with
`npm install -g`. It goes in `~/.local/bin`, which comes first in `PATH`, so
it hides the pinned one.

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
| `chromium` | Chromium 149, headless: `chromium --headless=new --no-sandbox` |
| `ffmpeg` | 9.1 |
| `sqlite3` | 3.54.1 |
| `vim` / `nano` / `less` | Vim 9.2 |
| `ip` / `dig` / `nc` | iproute2, BIND 9.20 tools, OpenBSD netcat |
| `htop` / `ps` / `strace` | procps, psmisc |
| `zip` / `unzip` / `xz` / `zstd` / `tar` | GNU tar |

Anything else is `sudo apk add` away. `apk search NAME` finds a package in
[Wolfi's repository](https://packages.wolfi.dev/os), the one the image is
built from. Wolfi follows upstream closely, so other versions are there by
name too: `sudo apk add nodejs-22` or `python-3.13`.

## Defaults that affect scripts

| Setting | Value | What to do |
| --- | --- | --- |
| `LANG` and `LC_ALL` | `en_US.UTF-8` | `sort` orders lines differently from a `C.UTF-8` machine. To match one, set `LC_ALL=C.UTF-8` in your job. |
| `PATH` | `~/.local/bin`, `~/.bun/bin`, `~/.cargo/bin` and `~/go/bin` first | Tools you install as `user` hide the image's. |
| `/bin/sh` | BusyBox `ash` | Scripts that need bash features need `#!/bin/bash`. |
| `localhost` | Resolves to `::1` first | A server listening only on IPv4 needs `127.0.0.1`. |

The defaults come from `/etc/enclo/env`, one `KEY=VALUE` a line. Edit it in
a sandbox to change that sandbox's environment.

## Starting from another image

To boot an OCI image instead, pass a reference: `enclo new --image
python:3.12`, or the `image` argument of the MCP `create` tool. Commands
then run as root, with the image's environment, and none of the tools above
are there. The first use pulls the image and can take a minute.

A sandbox made by an enclo that booted Alpine cannot run commands on this
image, because its disk hides the image's `/bin` and `/lib`. Copy its files
out with `enclo pull`, then remove it with `enclo rm`.

## Changing the image

The packages come from
[`guest/wolfi.yaml`](https://github.com/Nsttt/enclo/blob/main/guest/wolfi.yaml),
the coding agents and Kotlin from
[`guest/extras.lock`](https://github.com/Nsttt/enclo/blob/main/guest/extras.lock),
and the files enclo adds, such as the `sudo` rule and the script that
starts Docker, from
[`guest/rootfs`](https://github.com/Nsttt/enclo/tree/main/guest/rootfs).
[Building from source](./building) says how to build your own.
