---
title: Remote hosts
description: Deploy enclo to a Linux, macOS, or Windows machine over SSH and run sandboxes on it from any client.
---

# Remote hosts

You can run sandboxes on another machine you own (a Linux server with KVM, an Apple silicon Mac, or a Windows x86-64 workstation) and drive them from your local CLI or agent harness over SSH.

## Deploy to a host

```sh
enclo deploy user@host
```

`enclo deploy` works from any supported client (macOS, Linux, or Windows) to any supported host over your existing `ssh` setup. The remote host does not need outbound internet access to install enclo: your local machine downloads and verifies the matching release, transfers it over SSH, and verifies its checksum on the host.

During deployment, enclo:

1. Runs a read-only preflight check to detect the host OS, architecture, and virtualization support.
2. Installs the matching release on the host.
3. Configures a dedicated restricted SSH key under `~/.enclo/keys/` that can only invoke `enclo dial-stdio` (no interactive shell). Pass `--no-key` to use your existing SSH identity instead.
4. Runs `enclo doctor` and boots a smoke-test sandbox through the new connection.
5. Saves the host as a named context and switches to it (pass `--no-use` to keep your current context).

Use `--dry-run` to run the preflight check and inspect what `enclo deploy` would do without changing anything on the host.

### Host requirements

| Host OS | Requirements | How enclo runs |
| --- | --- | --- |
| **Linux x86-64** | `/dev/kvm`, systemd, glibc 2.34+, and root or passwordless `sudo` | System service (`enclod`) running as the `enclo` user with sandboxes under `/var/lib/enclo`. Use `--grant USER` to give additional local users access via the `enclo` group |
| **macOS (Apple silicon)** | Remote Login (SSH) enabled | Per-user install under `~/.local/lib/enclo` with the user's daemon started on demand |
| **Windows (x86-64)** | OpenSSH Server and Windows Hypervisor Platform enabled | Per-user install under `%LOCALAPPDATA%\Programs\enclo` with the user's daemon started on demand |

On Windows, OpenSSH stores keys for accounts in the `Administrators` group in `administrators_authorized_keys`, which requires an elevated SSH session to write (standard administrator SSH sessions are elevated). If your session is not elevated, pass `--no-key`.

## Switch contexts

Once a host is deployed, all CLI commands and `enclo mcp` target the active context:

```sh
enclo context ls                # list configured contexts
enclo use my-server             # switch the active context
enclo use local                 # switch back to your local machine
enclo --context my-server ls    # target a context for one command
```

You can also set `ENCLO_CONTEXT=my-server` in your environment.

If enclo is already installed on a remote machine (for example, via the install script on a Linux box where you do not have root), register it without deploying:

```sh
enclo context add my-server user@host
```

## Remove a deployment

To uninstall enclo from a deployed host and remove its context:

```sh
enclo deploy user@host --remove
```

`--remove` removes the versions installed by deploy, restores any previous installation symlink, and removes the authorized key entry. Add `--purge` alongside `--remove` to also delete sandbox data created by the deployment.
