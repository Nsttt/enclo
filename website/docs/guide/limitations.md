---
title: What to know
description: Tested platforms, security boundaries, sandbox constraints, and host resource caveats.
---

# What to know

## Where it has run

- The Homebrew package supports Apple silicon Macs, and `brew upgrade` installs
  updates. Linux x86-64 has a release tarball with an `install.sh`. Linux
  arm64 builds from source.
- Release 0.2.0 was tested via the Homebrew tap on two machines: an M1 Max
  running macOS 27.0.1 and an M4 Max running macOS 27.2.1. Releases 0.3.0
  and 0.4.0 have run from their tarballs on the M4 Max, and not yet through
  `brew upgrade`. None has been run on any other Mac or earlier macOS
  version.
- Release 0.1.0 was tested on macOS arm64 and in a Linux arm64 VM. Version
  0.2.0, which added persistent running sandboxes, ran only on macOS arm64.
- On a Linux host running inside a virtual machine, boot is slower and scales
  with sandbox memory: about 15 s at the default 2048 MiB and under 2 s at
  1024 MiB on the VM we tested. `enclo doctor` warns when it detects this, and
  `enclo config set sandbox.defaults.memory 1024MiB` lowers the default.
- Release 0.3.0 for Linux x86-64 was installed with its `install.sh` on one
  machine, a Debian 13 virtual machine with nested KVM, where `enclo doctor`
  passed and a sandbox booted in under a second. Release 0.4.0 for Linux
  x86-64 ran from its tarball under WSL2 on Windows 11 with nested KVM,
  where `enclo doctor` passed and commands and Docker ran. Bare metal and
  other distributions have not run either yet.
- `enclo deploy` ran between three machines, each one deploying to each,
  itself included: an M4 Max Mac, a Debian 13 VM with nested KVM, and a
  Windows 11 x86-64 machine with the Windows Hypervisor Platform. All nine
  passed `enclo doctor` on the host and a sandbox through the new context,
  and `--remove` and `--purge` undid them. The builds were 0.6.0 from
  source, signed with a test key, not a published release. It has run on
  no other host.
- A Windows client runs `ssh.exe`, which hangs reading a pipe when it
  runs inside another SSH session. From a desktop session, as a terminal
  or a harness starts it, it works. Windows' OpenSSH also has no
  connection sharing, so each request to a deployed host logs in again.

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

- Commands run as `user`, with passwordless sudo. Sandboxes made before
  this release kept their files in `/root`, which now needs `sudo`.
- Docker runs inside a sandbox and starts a few seconds after it boots. Its
  daemon holds about 117 MiB of the sandbox's memory while idle.
- The first sandbox downloads the image, 2.8 GB compressed and about 4 GB
  on disk, once. Until it is there, a command waits up to 30 seconds and
  then says how far the download is.
- The image of release 0.4.0 has booted on macOS arm64, and its x86-64
  build under WSL2 on Windows 11 with nested KVM, where its tools and
  Docker ran. Bare-metal Linux has not booted it yet.
- The default guest is Wolfi Linux. Another image takes `--image` or the
  MCP `image` argument, runs its commands as root, and its first use waits
  on a registry pull.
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
