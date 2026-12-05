---
title: What to know
description: Supported platforms, security boundaries, sandbox behavior, and host resource limits.
---

# What to know

## Supported platforms

- **macOS (Apple silicon)**: Supported via the install script or Homebrew. Intel Macs are not supported.
- **Linux (x86-64)**: Supported via the install script on distributions with glibc 2.34 or newer (Debian 12+, Ubuntu 22.04+, RHEL 9+) and `/dev/kvm` access, including WSL2 with nested KVM. Linux arm64 is supported by [building from source](./building).
- **Windows (x86-64)**: Supported via the PowerShell install script with the Windows Hypervisor Platform enabled.
- **Remote hosts**: `enclo deploy` installs enclo from any supported client onto Linux x86-64 (with KVM and systemd), Apple silicon macOS (with Remote Login), or Windows x86-64 (with OpenSSH Server and the Windows Hypervisor Platform). See [Remote hosts](./remote-hosts).

### Platform notes

- **Linux inside a VM**: Running sandboxes under nested virtualization is slower to boot and scales with allocated memory. `enclo doctor` warns when it detects a nested environment; lowering the default memory with `enclo config set sandbox.defaults.memory 1024MiB` keeps boot times fast.
- **Windows SSH clients**: Windows OpenSSH does not support connection sharing (`ControlMaster`), so each request to a remote host opens a new SSH connection. Run remote commands from a local desktop terminal or agent harness rather than inside another SSH session, where Windows' `ssh.exe` can hang on piped input.

## Trust and security

- **macOS code signing**: The macOS release is ad-hoc signed and not Apple-notarized. The Homebrew cask removes the macOS quarantine attribute during installation, so installing via Homebrew means trusting the tap and its checksums.
- **VM process isolation**: On macOS, the host process running the microVM is not yet sandboxed, so a guest escaping the VM would run with your user account's permissions. See the [security design document](https://github.com/Nsttt/enclo/blob/main/docs/design/07-security.md) for details.
- **Local access model**: Any process running as your user can talk to your local enclo daemon. The security boundary is between your host and code running inside a sandbox; enclo does not restrict the agent harness itself.

## Inside a sandbox

- **User and privileges**: Commands in the default Wolfi image run as `user` with passwordless `sudo`.
- **Docker**: Docker starts automatically inside each sandbox a few seconds after boot and uses about 117 MiB of sandbox memory while idle.
- **Base image download**: The first sandbox downloads the default base image (about 2.8 GB compressed, ~4 GB on disk) once and caches it for all future sandboxes. While downloading, an agent's `run` call waits up to 30 seconds before reporting progress.
- **Custom OCI images**: Passing `--image` (or the MCP `image` argument) pulls the image from a registry on first use and runs commands as `root` with that image's environment.
- **Background process output**: Output written by a background process after its starting command exits is discarded unless redirected to a file.
- **Idle shutdown**: A sandbox shuts down automatically after 15 minutes with no active command, even if a background server is still listening. Use `enclo new --idle-timeout 0` to keep a sandbox running until you stop it manually.

## On your machine

- **Host resource limits**: Running sandboxes reserve their configured memory and vCPUs against the host's capacity (up to host memory and 4× host CPU cores in total; a single sandbox can take up to host cores and half of host memory). Starting a sandbox past either budget fails with `host_full`. Stopped sandboxes use only disk space. Run `enclo stop --all` to free memory immediately.
- **Upgrading**: Run `enclo stop --all` before upgrading enclo. Already-running sandboxes stay on the version they booted with until stopped.
