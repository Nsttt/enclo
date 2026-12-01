---
title: What to know
description: Tested platforms, security boundaries, sandbox constraints, and host resource caveats.
---

# What to know

## Where it has run

- The Homebrew package supports Apple silicon Macs, and `brew upgrade` installs
  updates. On Linux, build from source.
- The release was built on one Mac and tested via the Homebrew tap on two
  machines: an M1 Max running macOS 27.0.1 and an M4 Max running macOS 27.2.1.
  It has not been run on any other Mac or earlier macOS version.
- Release 0.1.0 was tested on macOS arm64 and in a Linux arm64 VM. Version
  0.2.0, which adds persistent running sandboxes, has run only on macOS arm64
  so far; its Linux host code compiles but has not yet been run.
- On a Linux host running inside a virtual machine, boot is slower and scales
  with sandbox memory: about 15 s at the default 2048 MiB and under 2 s at
  1024 MiB on the VM we tested. `enclo doctor` warns when it detects this, and
  `enclo config set sandbox.defaults.memory 1024MiB` lowers the default.
- The `enclo` binary has not been run on Linux x86-64.

## Trust and security

- The macOS release is ad-hoc signed and not notarized by Apple. Because macOS
  blocks quarantined, unnotarized binaries downloaded by Homebrew casks, the
  cask removes the quarantine attribute from enclo's files. Installing it means
  trusting the tap and its checksum, as you would with a Homebrew formula from
  any tap.
- On macOS, the host process running the VM is not yet sandboxed, so a guest
  escaping the VM runs with your user account's permissions. See the
  [security document](https://github.com/Nsttt/enclo/blob/main/docs/design/07-security.md)
  for details.
- Any process running as your user can control enclo. The security boundary is
  between your host and code inside a sandbox; enclo does not restrict the
  agent harness itself.

## Inside a sandbox

- Docker and other container runtimes do not work inside a sandbox. Start
  services directly.
- The default guest is Wolfi Linux. Another image takes `--image` or the
  MCP `image` argument, and its first use waits on a registry pull.
- Sandboxes made while the default was Alpine cannot run commands on the
  Wolfi image. `enclo pull` still copies their files out.
- Output written by a background process after its starting command returns is
  discarded unless redirected to a file.
- A sandbox shuts down after 15 minutes with no active command, even if a
  background server is still listening. Use `enclo new --idle-timeout 0` to
  create a sandbox that stays running until you stop it.

## On your machine

- Each running sandbox holds its allocated memory until it shuts down, and
  enclo does not stop you from allocating more total memory than the host has.
  Run `enclo stop --all` to shut down all running sandboxes.
- Run `enclo stop --all` before `brew upgrade`. Running sandboxes continue
  using the version they booted with until stopped.
- `enclo setup` has only been tested against temporary Claude Code and Codex
  configuration directories, not live user configs.
