# Operations

Enclo runs in two places. On your own machine nobody operates it. Clients
start the daemon when they need it, and it exits when idle. On a host you
deploy to it is a systemd service, and whoever ran `enclo deploy` is its
operator. Most of the time that is the same person.

The goal in both places is that one person can run Enclo without reading its
source. This document covers install, configuration, upgrades, monitoring,
backup, and the commands to reach for when something is wrong.

A context is a named place where sandboxes run. `local` is one, and each
deployed host is another.

Little of this is built. The per-user daemon is, D35 in the decision log,
and [The per-user daemon](#the-per-user-daemon) says how it differs. There
is no `enclo deploy`, and the release this document describes does not
exist. What runs today is the milestone 0 spike and the `enclo` command on
top of it, with `enclo setup`, `enclo mcp`, `enclo doctor`, `enclo status`,
`enclo node` and `enclo uninstall`. It
installs with Homebrew on an Apple Silicon Mac, from a smaller release that
D33 in the [decision log](09-decisions.md) describes, or with `make install`
from source by the steps in [Building from source](../building.md). It is
not the product this document describes. The
[roadmap](08-roadmap.md#the-interim-command) says what it does. Each section
below names the milestone its content arrives in, and the parts that were
run are marked as milestone 0 findings.

## Requirements

### Local

Milestone 1 runs on one platform.

- A Mac with Apple Silicon. The VMM runs there through Hypervisor.framework,
  and on macOS it supports no other processor.
- Homebrew, which is how the release arrives.
- A harness to connect, if you want one. `enclo setup` knows Claude Code and
  Codex.

It needs no Rust toolchain, no VMM library, no `erofs-utils`, no `e2fsprogs`,
no sudo and no password. Milestone 0 ran on macOS 26. The oldest macOS
version a release supports is not settled.

A guest has the architecture of its host. A sandbox on a Mac is an arm64
guest, so an image with no arm64 manifest cannot run there, and the same
request can succeed in a context whose host is x86-64.

Linux local mode arrives in milestone 2, through the install script.

- Linux x86-64, kernel 5.15 or newer.
- glibc at or above the release baseline, which is not set yet.
- `/dev/kvm` that your user can open. On Debian and Ubuntu the device belongs
  to group `kvm` with mode 0660, and the one extra step is
  `sudo usermod -aG kvm $USER`. A distribution that keeps systemd's own
  default of 0666 needs nothing.
- A filesystem with sparse file support.

A per-user daemon on Linux gets no cgroups, so it has no CPU, process or I/O
limit to apply. `enclo doctor` says so.

### Deploy target

`enclo deploy` arrives in milestone 2. The host it installs onto needs:

- Linux x86-64, kernel 5.15 or newer, with `/dev/kvm`. Linux arm64 is not a
  deploy target. An arm64 host has booted a guest only in a VM under nested
  virtualization on Apple Silicon, and milestone 0 still owes a bare-metal
  run.
- systemd and cgroup v2.
- glibc at or above the release baseline. The aim is one tarball that runs on
  Debian 12 and 13, Ubuntu 22.04 and 24.04, and Fedora. Nobody has checked
  that. A build from source has passed the milestone 0 exit test on each
  of them, with Fedora 43 as the Fedora. That was on Linux arm64 only, in
  one VM under nested virtualization and in containers inside it. The
  oldest glibc among them was 2.35, on Ubuntu 22.04. That is not one
  tarball carried between them. The
  [roadmap](08-roadmap.md#the-linux-arm64-run) has the table.
- `sh`, `tar` and `sha256sum`.
- SSH access as root, or as a user with sudo. The first version has no
  rootless install.
- A filesystem with sparse file support. XFS or Btrfs for free clones.
- In a VM, nested virtualization. On Proxmox and other QEMU hosts that means a
  CPU type that passes the virtualization flag through, such as `host`. A
  generic CPU model hides it, and `/dev/kvm` will not exist.

It needs no compiler, cargo, libclang, rsync, curl or distribution package,
and no outbound network access for the install itself.

A host where you have no root is reached another way. Run the install script
there, then `enclo context add <name> ssh://user@host` on your own machine.
That host runs a per-user daemon, with the limits of one.

A Mac or a Windows machine is a deploy target too, and is that second kind
of host, set up by deploy:

- An Apple silicon Mac with Hypervisor.framework, reached over Remote Login.
- Windows x86-64 with the Windows Hypervisor Platform on, reached over its
  OpenSSH Server. Deploy starts nothing but `tar` and `powershell` there,
  which cmd and PowerShell run alike, whichever is sshd's DefaultShell. It
  has run with cmd.

Neither needs root, sudo or an administrator, except that Windows keeps the
keys of a member of Administrators in `administrators_authorized_keys`, which
only an elevated session writes. An administrator's SSH session is
elevated, so this matters only for a session that is not, and `--no-key`
avoids it. Deploy installs the release for the login user the way the
platform's install script does: `~/.local/lib/enclo/<version>` linked from
`~/.local/bin/enclo` on a Mac, `%LOCALAPPDATA%\Programs\enclo\<version>`
behind the junction `current` and on the user PATH on Windows. The forced
command of the key it authorizes starts that user's own daemon on demand, as
any client does on a workstation, and a user who already runs enclo there
shares it. There is no system service, no `enclo` user and no `--grant`.
`--remove` takes off the versions deploy installed, points the link or
junction back at the newest version left, and removes the key line.
`--purge` takes the home only when deploy made it, and otherwise says that
it left it.

The client can be any of the three platforms. Windows' OpenSSH has no
ControlMaster, so a client there logs in once per request instead of
sharing one connection.

Many rented servers have no `/dev/kvm`, and a deploy to one of them ends at
the preflight with the reason. The table below was read in each provider's
documentation. None of it was run.

Milestone 0 measured boot time on one nested host, and it was none of these
providers. A Linux arm64 VM on an Apple M4 Max, run by
Virtualization.framework, took about 1.4 seconds from process start to the
agent's hello. The same machine takes 91 ms without nesting, and the target
is 150 ms. KVM inside KVM on x86-64, which is what a rented x86 server
gives, is not measured. So a guest on a rented VM may boot far slower than
the bare-metal figures in these documents, and nobody knows yet by how
much. The [roadmap](08-roadmap.md#the-linux-arm64-run) has the run.

| Where | Nested virtualization |
| --- | --- |
| A dedicated server | Not needed. `/dev/kvm` is the machine's own |
| Hetzner Cloud | Not available on cloud servers |
| AWS EC2 | On some Intel instance families, among them M7i, C7i, R7i, M8i, C8i and R8i. Off until `NestedVirtualization=enabled` is set in the instance's CPU options |
| Google Cloud | Enabled per VM with `--enable-nested-virtualization`. Not on the E2 series and not on Arm |
| Azure | Documented as supported on the Dv3 series |

No provider we read offers it on an arm64 VM. A list of providers and plans
that someone deployed to comes before deploy is advertised.

### macOS on Apple Silicon

macOS on Apple Silicon is a shipped target and the platform of milestone 1.
D27 in the [decision log](09-decisions.md) records that. Two things differ
there, both found in milestone 0.

- The shim binary must be code signed with the `com.apple.security.hypervisor`
  entitlement, or Hypervisor.framework refuses to create the VM. An ad-hoc
  signature is enough. Linking replaces the signature, so a build has to sign
  the binary every time.
- The VMM loads the guest kernel library by bare file name. Homebrew's
  library directory is not on the default search path, so the shim carries a
  runtime search path for it, added at build time.

The second point holds on Linux too whenever the VMM was installed with its
own `make install`, which puts it in `/usr/local/lib64`. The shim carries the
path there as well. A package that installs both libraries into the system
library directory needs none of this.

Both findings come from binaries built and signed on the machine that ran
them. [Signing and library paths](#signing-and-library-paths) says what a
release does about each.

### What macOS does not have

None of seccomp, Landlock, cgroups or the fence exists on macOS, and both
processes of a sandbox run as the logged-in user.

- **Confinement.** The VM process holds itself to a deny-default Seatbelt
  profile, and a sandbox whose profile fails to apply does not boot. It
  has run on macOS 27.0.1 and on no other version. The supervisor is not
  confined. Seatbelt is an unsupported private interface that an OS update
  can break, and an update that breaks it stops sandboxes from booting
  until a release fixes the profile. The
  [security document](07-security.md#shim-confinement) has the detail.
- **Resource limits.** Admission in the daemon is the only budget. Guest
  memory and the fixed disk size are the caps. There is no hard CPU or I/O
  limit, so a sandbox can run its vCPUs flat out and drain a battery.
- **Sleep.** A laptop suspends under running guests. Time to live counts wall
  time across sleep, idle timers do not count it, and the agent sets the
  guest clock again on wake. None of this has been tested.
- **Restart.** No service manager brings anything back after a reboot. A
  sandbox that was running becomes `failed` with reason `host_restarted`.

Whether macOS would ship without a profile, if a macOS release broke it, is
still open in the [roadmap](08-roadmap.md#open-questions).

## Install

One artifact per platform, reached three ways.

| Method | For | Arrives |
| --- | --- | --- |
| Homebrew | A Mac with Apple Silicon | Milestone 1 |
| The install script | Linux local mode, or a Mac without Homebrew | Milestone 2 |
| `enclo deploy <ssh-destination>` | A Linux host with KVM, an Apple silicon Mac or a Windows x86-64 machine that you own, installed from your own machine, of any of the three, over SSH | Milestone 2 |

A container image with a compose file is a fourth way. It is written down in
[its own section](#a-container-image-later) and not built now. deb and rpm
packages are not planned unless someone asks. `enclo deploy` does with the
tarball what a package would do, which is a system user, a systemd unit and a
default config.

### What a release holds

A release is one self-contained tarball,
`enclo-<version>-<os>-<arch>.tar.gz`.

| Part | What it is |
| --- | --- |
| `bin/enclo` | The CLI, the daemon and the MCP server in one binary. It does not link the VMM, so it starts when the libraries are broken and can say what is wrong |
| `libexec/enclo-shim` | The binary both processes of a sandbox run from. On macOS, release CI signs it with the hypervisor entitlement |
| `lib/` | The project's own builds of the VMM library and the guest kernel library, with the block and network devices and nothing else |
| The system image | The read-only image that holds the agent, one per release |
| The Wolfi root image | The image every sandbox boots unless it names another, and the one doctor and the smoke tests boot, so none of them waits on a registry. 57 MiB, from the packages `guest/wolfi.lock` pins (D40) |
| `mkfs.erofs` | Pinned, and built with LZ4 only, since the guest kernel reads nothing else. On Linux it can be a static binary. On macOS it links lz4 statically and the system library dynamically, because Apple does not support static binaries |
| A writable-disk template | One pre-formatted ext4 disk, compressed |

`enclod` is still the name of the daemon role and of the systemd unit. The
command that runs it is `enclo daemon`.

The release ships one disk template and no `mke2fs`, so milestones 1 and 2
have one writable-disk size, and a create request that asks for another is
refused. `GET /v1/node` and `enclo doctor` report the size. Which size it is
has not been chosen. Milestone 0 measured a 1 GiB template, described under
[Storage](03-storage.md#sandbox-disks), and the interim command uses a
64 GiB sparse one since D34.

The install downloads nothing beyond the release. The root image, which
the release pins rather than carries (D41), and the first image pull both
happen in `enclo setup`, whose checks boot a sandbox.

**Why the libraries are bundled.** The pins today are libkrun 2, from a
commit of its main branch, and libkrunfw 6.0.0 (D42). Nobody packages
libkrun 2 yet: Homebrew, Fedora and openSUSE have libkrun 1, whose API is a
different one. Before D42 the reason was the same in a milder form:
Homebrew upgrades the VMM without a pin, and the VMM's C API keeps
changing. D29 in the [decision log](09-decisions.md) has the reasoning.

**What bundling costs in CI.** Less than these documents first expected.
The guest kernel library's project publishes no macOS library, but it does
publish `libkrunfw-prebuilt-aarch64.tgz`, the kernel already turned into
`kernel.c` for macOS builders. `scripts/build-vmm.sh` compiles that into
`libkrunfw.5.dylib` in under a second, and builds the VMM from its release
tarball, cross-compiling its guest init with Apple's clang and `rust-lld`.
No Linux kernel is built, and the release job of the `ci` workflow needs
nothing beyond Rust, the Command Line Tools and, for the guest images,
Homebrew's `erofs-utils` and `e2fsprogs`. The prebuilt bundle is
upstream's build of the kernel tag the release names, not ours, so
reproducing that kernel from its source is still owed.

**What bundling costs in licences.** The VMM is Apache-2.0. The guest
kernel library is LGPL-2.1 library code around a GPL-2.0 kernel, and its
README requires a binary distribution to be accompanied by the source of that
kernel and of the library. So each release comes with a source bundle that
holds the kernel tag, the guest kernel library with its patches and config,
and the licence texts. The guest kernel library stays a separate file in
`lib/` that a user can replace. The licence of `erofs-utils` changed between
its 1.8 and 1.9 releases, so the notice file is written from the per-file
headers of the pinned version. Nobody qualified has checked any of this.
Bundling, with these duties, is the working assumption. The owner has not
confirmed it, and a licence check comes before the first public artifact.

**Integrity.** Each release has a checksum manifest signed with the release
key, and the public half of that key is compiled into the CLI. A hash
compiled into the CLI cannot do this job. The Linux tarball contains the
Linux CLI, and a binary cannot hold the hash of the archive it sits in.
Releases are built in CI from a tagged commit.

### Signing and library paths

Milestone 0 left two requirements on macOS, listed under
[requirements](#macos-on-apple-silicon). A release has to meet both on a
machine that never built the project.

**The entitlement.** Release CI signs the shim ad hoc with the hypervisor
entitlement. Milestone 0 only showed that an ad-hoc signature works on the
machine that made it. Two shipping projects sign this way on one machine and
run on another. krunkit signs ad hoc with the entitlement at build time and
Homebrew's core tap distributes the result as bottles. Microsandbox's tap
formula installs a prebuilt binary that carries the entitlement, and reports
describe its signature as ad hoc. The cask release of D33 was signed this
way on an M1 Max and ran on an M4 Max that had never built the project. That
release bundles no libraries, so the same test with bundled ones still comes
before the daemon work in milestone 1.

Homebrew can sign a binary again when it installs one. Its current source
keeps the entitlements when it does, and the formula installs the shim as a
prebuilt file and does not touch it. `enclo setup` checks the entitlement
anyway. If it is gone, setup signs the shim again with `/usr/bin/codesign`,
or prints the one command that does. That repair is best effort. Whether
`codesign` works on a Mac without the Command Line Tools is not known. Under
Homebrew they are always present.

Ad-hoc signing is the assumption for milestone 1 and the owner has not
confirmed it. A Developer ID with notarization changes two things here. The
bundled libraries would need the same Team ID as the shim, or the shim would
need an entitlement that turns library validation off. And the repair above
would destroy a Developer ID signature, so the choice comes before the repair
is built. Whether notarization accepts a binary with the hypervisor
entitlement and no provisioning profile is unverified. We found no statement
from Apple either way.

**Quarantine.** The risk is Gatekeeper blocking an ad-hoc signed binary that
carries the `com.apple.quarantine` attribute. Homebrew formulae run ad-hoc
signed binaries today, krunkit among them. For a file fetched with `curl` we
found no statement from Apple that it stays unmarked. So Homebrew is the main
channel on macOS, the install script relies on behaviour nobody documents,
`enclo doctor` checks the attribute and prints the fix, and there is no
macOS tarball to download in a browser.

**Library paths.** A release shim finds its libraries by a path relative to
itself. On macOS it links `@rpath/libkrun.1.dylib` and carries the runtime
path `@loader_path/../lib`. On Linux it carries `$ORIGIN/../lib`, still as
`DT_RPATH`, for the reason milestone 0 found. The loader on each platform
documents that such a path also covers a library that another library opens
by bare name, which is how the VMM opens the guest kernel library. The
`enclo` binary resolves its own path through symlinks before it derives the
shim's path from it, because Homebrew's `bin/enclo` is a symlink.

The bundled VMM library has to name itself `@rpath/libkrun.1.dylib`, which
the project's VMM build sets. Changing that name invalidates the library's
signature, so CI signs it again. Nobody has run those two steps. Today a shim
built on the development Mac records
`/opt/homebrew/opt/libkrun/lib/libkrun.1.dylib` and the runtime path
`/opt/homebrew/lib`. Developer builds keep absolute directories like those,
as D21 decided. For releases D29 supersedes it.

`enclo doctor` checks that the running shim loaded the bundled VMM and
not Homebrew's.

### Homebrew

```
brew install <tap>/enclo
enclo setup
```

The tap is `nsttt/enclo`. It holds a cask for the interim command, which
D33 describes and which differs from the list below:
it depends on Homebrew's VMM formula, builds the Alpine image during the
install, and runs sandboxes from Homebrew's directory. The product name and
the release host of the designed release are the owner's to settle and are
open.

- The formula installs the whole release tree under its own `libexec` and
  links only `bin/enclo`. Homebrew's formulae for the VMM and the guest
  kernel library already own `libkrun.1.dylib` and `libkrunfw.5.dylib` in
  Homebrew's `lib` directory, and a second formula that installed those
  names there would collide with them.
- Nothing starts. There is no sudo and no `PATH` edit.
- On first use, the versioned shim, both libraries and the system image are
  copied to `~/.enclo/dist/<version>/`, as an APFS clone where that works,
  and sandboxes run from there. The Homebrew directory is only a source. A
  later `brew upgrade` or `brew cleanup` cannot remove files a running
  sandbox pinned.

### The install script

```
curl -fsSL https://<domain>/install.sh | sh
```

It arrives in milestone 2. It unpacks the same tarball to
`~/.enclo/dist/<version>/` and links `~/.local/bin/enclo`. It needs no sudo.
On Linux it may print the `kvm` group step from [requirements](#local).

The script checks the tarball against the checksum manifest it downloads
beside it. That catches a damaged download. It does not protect against a
compromised release host, since the script came from the same place.

### First run

`enclo setup` is the second and last command of a local install.

1. It runs the doctor checks. They boot the Wolfi root image, downloading
   it first when it is not there yet, so they need no registry.
2. It creates `~/.enclo` with mode 0700.
3. It starts the per-user daemon, the way any client does. On the first
   start of a version, the daemon copies that release's shim, libraries and
   system image into `~/.enclo/dist/<version>/`.
4. It pulls and flattens the default image, with a progress bar, so no tool
   call waits on a download later. If the pull fails, setup says so and
   carries on. Which image is the default is open.
5. For each harness it finds, it registers the stdio command `enclo mcp`
   through that harness's own command, prints the command it ran, and records
   the entry in `~/.enclo/setup-manifest.json`. On a Homebrew install those
   are `claude mcp add --scope user enclo -- /opt/homebrew/bin/enclo mcp` and
   `codex mcp add enclo -- /opt/homebrew/bin/enclo mcp`. The entry holds no
   address, certificate or token.
6. It prints, in one paragraph, what confines a sandbox on this machine.

`enclo setup --print` only prints the entry. `enclo setup --remove` undoes
exactly what the manifest lists.

Setup installs no service, token, certificate or TCP port. `enclo run` works
without it, because any client starts the daemon.

### The per-user daemon

A client that cannot connect to `~/.enclo/run/enclod.sock` takes a lock on
`~/.enclo/run/enclod.lock`, checks again, and starts `enclo daemon` in its
own session with its output in `~/.enclo/log/enclod.log`. Two clients that
race get one daemon.

- It exits after `idle_exit`, ten minutes by default, with no request and no
  sandbox that is running or changing state. It stays up while anything runs.
- Sandboxes outlive it. A crash, an idle exit or an upgrade leaves every shim
  running, and the next daemon adopts them.
- Nothing restarts it after a crash except the next client. So the supervisor
  of each sandbox enforces the hard time to live itself, and a sandbox left
  behind still ends on time.
- There is no launchd agent and no login item.
- `~/.enclo` is 0700 and the socket is 0600. The daemon accepts a peer only
  when its user ID is the daemon's own. That keeps other users out. Every
  process of the same user is an administrator of local sandboxes, the
  harness included.

As built, a client starts `enclo daemon --home <home>`, so a process listing
says whose daemon it is, without the client's `ENCLO_CPUS`,
`ENCLO_MEMORY_MIB` and `ENCLO_IDLE_TIMEOUT_SECS`, which each client sends in
its own requests. The daemon holds `run/enclod.pid` for its life, and
`state.db` is in `data/`. The idle period is
`ENCLO_DAEMON_IDLE_EXIT_SECS`, since `config.toml` does not exist yet and
`config.json` has no key for it. A home deep enough that the socket's path
passes the limit still works: the daemon binds the socket, and a client
connects to it, from a child process that changes into `run/` first.

The directory name is short on purpose. A Unix socket path on macOS has room
for 104 bytes, and doctor reports a home directory deep enough to exceed it.
D24 in the decision log has the reasons for a daemon here at all.

### Deploy over SSH

```
enclo deploy root@203.0.113.10
```

This is the first deploy path, and D26 records the choice. It installs the
release as a systemd service on a Linux host with KVM and makes that host the
current context. The destination is anything `ssh` accepts. The options are
`--name <context>`, `--no-use`, `--dry-run`, `--artifact <tarball>`,
`--no-key`, `--fence`, `--grant <user>`, and `--remove` with `--purge`.

It is `scripts/remote-run.sh` and `scripts/install-libkrun.sh` from milestone
0 made into a product command, with every build step taken out. What the
host needs is listed under [deploy target](#deploy-target). Deploy asks for
no confirmation. You typed the destination, and `--dry-run` prints the plan.

Each step prints one line.

1. **Connect.** Deploy uses the system `ssh` with one shared connection, as
   `remote-run.sh` does. Your `~/.ssh/config`, agent, jump hosts and password
   prompts all work, and each question is asked once. Deploy never passes an
   option that accepts a host key without asking. The connection's control
   socket sits in a private directory under `/tmp`, because a socket path has
   room for about a hundred bytes. This connection is deploy's own.
2. **Preflight.** Read only. It checks the architecture, the glibc and
   systemd versions, the CPU's virtualization flag, that `/dev/kvm` exists
   and opens, cgroup v2, free disk, whether the login user is root or has
   sudo, and whether an earlier deploy left a manifest. A failure stops here
   with the fix, and nothing on the host has changed. A host without KVM gets
   one of three messages. The CPU has no virtualization flag, which means the
   provider does not pass it through, and the message names the switch for
   AWS, Google Cloud and Proxmox. Or the flag is there and `/dev/kvm` is not.
   Or the device is there and cannot be opened. `--dry-run` ends after this
   step and prints every path and every root command the install would use.
3. **Artifact.** The CLI takes the Linux tarball of its own version from
   `~/.enclo/cache` or from the release host, checks it against the signed
   manifest, and streams it over the SSH connection. The host checks the hash
   again. The version on the host therefore equals the CLI's.
   `--artifact <path>` sends a local build.
4. **Install.** As root, it unpacks to `/opt/enclo/<version>/`, points
   `/opt/enclo/current` at that directory and links `/usr/local/bin/enclo`.
   It creates the system user and group `enclo`, and adds that user to `kvm`
   where the device needs it. It creates `/var/lib/enclo` and
   `/etc/enclo/config.toml` only if they are absent, and the config has no
   `listen` line. It adds the login user to group `enclo` unless that user is
   root, and every user named with `--grant`. It writes
   `/opt/enclo/manifest.json`, which lists each file, user, group and unit
   deploy created.
5. **Start.** It writes the [unit](#the-systemd-unit) and runs
   `systemctl enable --now enclod`. The daemon listens on
   `/run/enclo/enclod.sock`, mode 0660, group `enclo`. No TCP port opens and
   no firewall rule changes.
6. **Gate.** It runs `enclo doctor` on the host, which boots the bundled
   Wolfi image. A non-zero exit stops the deploy and shows the report.
7. **Credential.** It generates `~/.enclo/keys/<name>` on your machine, an
   ed25519 key with mode 0600 and no passphrase, and appends one line to the
   login user's `~/.ssh/authorized_keys` on the host. `--no-key` skips this
   step and leaves the context on your own SSH identity.
8. **Target.** It writes the context to `~/.enclo/config.toml` and makes it
   current unless `--no-use` was given. It pulls the default image on the
   host, as setup does locally. That pull is the first thing in a deploy that
   needs the host to reach the internet, and a failure there is reported and
   does not stop the deploy. It closes its own connection. Then it runs
   `uname -m` in a sandbox from the bundled image, through the new context.

Its last line says what changed. New sessions run sandboxes on that host,
running sessions keep their context, and `enclo use local` switches back.

Three details of the install step are there to protect the host.

- Deploy refuses to write into a directory it did not create. A marker file
  says which ones it did, which is the rule `remote-run.sh` already follows.
- Names derived from the destination are checked against a fixed character
  set before they reach a command line.
- Deploy never handles a sudo password. When the login user is not root and
  sudo asks for one, the prompt needs a terminal to appear on.
  `remote-run.sh` asks `ssh` for a terminal in that case, and deploy is
  expected to do the same. How it then sends the install script is one of
  the roadmap's [open questions](08-roadmap.md#open-questions).

Step 8 closes deploy's connection before the smoke test for a reason. `ssh`
picks a shared connection by host, port and user, and the key plays no part.
A smoke test that rode deploy's connection would skip the forced command and
would carry the group list from before step 4.

**The key line.** Step 7 appends this to `authorized_keys`:

```
restrict,command="/opt/enclo/current/bin/enclo dial-stdio" ssh-ed25519 ...
```

sshd runs that command whenever the key authenticates and ignores what the
client asked for. `restrict` turns off forwarding and terminals. So the key
reaches the Enclo API and gets no shell, and it works with no agent, password
or terminal, which is what a harness needs. It is also an unencrypted file on
your machine. Whoever copies it can create and remove sandboxes on that host.

**What deploy never does.** It does not open a TCP port. It does not change
firewall rules unless you pass `--fence`, which applies the
[fence](04-networking.md#the-host-fence) in its own nftables table. It does
not edit `sshd_config` or sudoers, forward your SSH agent, install
distribution packages, change sysctls, load a kernel module other than `kvm`,
build anything from source, run the daemon as root, or copy a secret from
your machine. It never runs as a side effect of a harness tool call.

**What it leaves on the host.**

| Path or object | Purpose |
| --- | --- |
| `/opt/enclo/<version>/`, `/opt/enclo/current` | The release, and a link to the version in use |
| `/opt/enclo/manifest.json` | Everything deploy created, for upgrade and removal |
| `/usr/local/bin/enclo` | The CLI on the host's `PATH` |
| User and group `enclo` | The daemon's identity, and who may open its socket |
| `/var/lib/enclo` | The data directory |
| `/etc/enclo/config.toml` | Daemon config, created only if absent |
| `/etc/systemd/system/enclod.service` | The unit |
| `/run/enclo/enclod.sock` | The API socket, while the daemon runs |
| One line in `~/.ssh/authorized_keys` | The restricted key, unless `--no-key` |
| One nftables table | The fence, only with `--fence` |

**Reaching the host afterwards.** A client whose context is the deployed host
runs `ssh` with that key and the hidden command `enclo dial-stdio`, which
copies its standard input and output to the daemon's Unix socket. Encryption
and host authentication are SSH's. Authorization is the socket's, by peer
user. There is no certificate, no token and no listening port, and D25
records why. If the host cannot be reached, the call fails with an error that
names the context. Nothing falls back to local by itself.

**Which machine targets it.** These documents assume the laptop that ran
deploy. A harness on the deployed host itself works at no extra cost, and
[users on a deployed host](#users-on-a-deployed-host) says how. A third
machine or a CI job needs a command that enrols a second client, and none is
planned yet. Running deploy from that machine is no substitute, because it
would reinstall the host at that machine's CLI version. Which of the three
the owner means is among the roadmap's
[open questions](08-roadmap.md#open-questions).

### The systemd unit

Deploy writes `/etc/systemd/system/enclod.service`. It starts
`/opt/enclo/current/bin/enclo daemon --system`. Four settings in it matter.

- `KillMode=process`, so restarting the daemon leaves shims alive. systemd's
  documentation advises against this setting because processes escape the
  service manager. Here that is the purpose. It also means that stopping the
  unit stops no sandbox.
- `Delegate=yes`, so the daemon can create a cgroup per sandbox without root.
  A daemon that sits in the unit's own cgroup cannot enable controllers for
  child cgroups, so it moves itself into a leaf cgroup when it starts. Newer
  systemd has `DelegateSubgroup=` for this. The daemon does it itself because
  Debian 12 and Ubuntu 22.04 ship an older systemd.
- `User=enclo`, with membership in the `kvm` group where the device needs
  it. The daemon never runs as root.
- `RuntimeDirectory=enclo`, which gives the daemon `/run/enclo` for its
  socket.

Nobody has run this unit. The cgroup behaviour was read in systemd's
documentation.

### Users on a deployed host

The system socket is mode 0660, group `enclo`. Deploy adds the user it logged
in as, unless that user is root. `enclo deploy --grant <user>` adds another.

A user outside the group who runs `enclo` or `enclo setup` on the host gets
an error with the fix, which is that command, or
`sudo usermod -aG enclo <user>` on the host and a new login. The client never
starts a per-user daemon beside a system one. A second daemon would have its
own state, no cgroups and no fence, and nothing would tell the user.

A user in the group runs `enclo setup` on the host and has a harness there
connected to the system daemon, with no SSH hop.

### Remove

| Command | What it removes | What it keeps |
| --- | --- | --- |
| `enclo deploy --remove <name>` | Sandboxes first, through the API, then everything in `/opt/enclo/manifest.json`, the key line, the fence table if there is one, and the context | Volumes and snapshots under `/var/lib/enclo` |
| `enclo deploy --remove <name> --purge` | The same, and `/var/lib/enclo` | Nothing deploy created |
| `sudo /opt/enclo/current/bin/enclo uninstall --system` | The same as `--remove`, run on the host when the laptop is gone | Volumes and snapshots, and the context on the lost laptop |
| `enclo setup --remove` | The harness entries in the setup manifest | Everything else |
| `enclo uninstall` | The harness entries, the daemon, running sandboxes and `~/.enclo` | The Homebrew formula, which `brew uninstall` removes |

Removal stops sandboxes through the API because stopping the unit leaves
shims alive.

### A container image, later

A container image with a documented docker compose file is a later deploy
path. It is not built now, and it is a candidate for milestone 3. D26 records
why `enclo deploy` comes first. The shape would be the release in an image,
`/dev/kvm` passed in as a device, a volume for the data directory, and no
`--privileged`. Nobody has run that shape.

What it buys:

- No root installer to maintain. Deploy's install and remove steps run as
  root on someone else's machine, and a bug in them is a bug with root.
- The image carries the VMM and the guest kernel library with the libraries
  they need, so the host has no glibc baseline to meet.
- It suits hosts where everything runs in containers.
- A URL plus a token works from CI or from a third machine, neither of which
  holds an SSH key for the host.

What it costs:

- Recreating the container ends every sandbox in it, and upgrading an image
  is a recreate. On this path the rule that an upgrade never touches a
  running sandbox does not hold.
- It needs a network listener, so tokens come with it. That is why it cannot
  arrive before milestone 3. TLS is kept off the user by binding to
  `127.0.0.1` by default. The client then reaches it through an SSH port
  forward, a mesh VPN address or a reverse proxy, and each of those is
  something the user sets up.

What is tested and what is not. Everything tested here ran on Linux arm64,
in containers started by nerdctl as root inside a VM under nested
virtualization on Apple Silicon. Those containers built the project from
source, so none of them is the image described above. The
[roadmap](08-roadmap.md#the-linux-arm64-run) has the run.

- A guest boots inside a container when the container is started with the
  KVM device and the process is root. That held in the containers of five
  distributions.
- Opening `/dev/kvm` as a non-root container user is mostly untested.
  Inside the containers the device's group ID was 994 with no group name,
  so joining the `kvm` group by name does not carry over. One non-root case
  ran. On Fedora the package install changed the device to mode 0666 inside
  the container, and an unprivileged user with no extra groups booted the
  guest. Nobody tried a non-root user on any other distribution.
- Per-sandbox cgroups inside a container are still untested.

## Configuration

One file per mode, in one format. Every setting has a default that is safe on
a fresh machine, and neither file has to exist.

| Mode | File | Holds |
| --- | --- | --- |
| Per-user daemon | `~/.enclo/config.toml` | Daemon settings for this user, and the client's contexts and `current` |
| System daemon | `/etc/enclo/config.toml` | Daemon settings for the host |

The paths that differ by mode:

| | Per-user daemon | System daemon |
| --- | --- | --- |
| The shim, libraries and system image sandboxes run from | `~/.enclo/dist/<version>/` | `/opt/enclo/<version>/` |
| Data directory | `~/.enclo/data` | `/var/lib/enclo` |
| API socket | `~/.enclo/run/enclod.sock`, mode 0600 | `/run/enclo/enclod.sock`, mode 0660, group `enclo` |
| Daemon log | `~/.enclo/log/enclod.log` | journald |

### The per-user file

```toml
current = "box"

[daemon]
idle_exit = "10m"

[contexts.box]
ssh = "root@203.0.113.10"
key = "~/.enclo/keys/box"
version = "0.3.0"

[sandbox.defaults]
cpus = 1
memory = "1GiB"
ttl = "2h"
idle_timeout = "20m"

[network.floor]
deny = ["host", "169.254.0.0/16"]
dns_upstream = ["1.1.1.1", "9.9.9.9"]
```

`local` is a context that needs no entry. `enclo deploy` writes the context
table, and `enclo use <name>` rewrites `current`. A client reads `current`
once when it starts, so a running harness session keeps the context it
started with. `ENCLO_CONTEXT` and `--context` choose one for a single
process.

A machine that only reaches deployed hosts still has this file, for its
contexts.

The network policy `open` does not exist under a per-user daemon until this
file enables it. No API call does, so a model cannot widen its own network.
[Networking](04-networking.md) says how little that protects against a
harness that can edit the file.

### The system file

```toml
[storage]
data_dir = "/var/lib/enclo"
image_store_max = "100GiB"
reserved_free = "10GiB"

[capacity]
cpu_overcommit = 2.0
memory_overcommit = 1.0

[sandbox.defaults]
cpus = 1
memory = "1GiB"
ttl = "2h"
idle_timeout = "20m"

[sandbox.limits]
cpus = 8
memory = "16GiB"
ttl = "7d"

[network.floor]
deny = ["host", "169.254.0.0/16", "10.60.0.0/24"]
dns_upstream = ["1.1.1.1", "9.9.9.9"]
```

There is no `listen` line, and neither file has one by default. The daemon
listens on its Unix socket and opens no TCP port.

### Budgets come from the machine

A constant sized for a server fits neither an 8 GiB Mac nor a 2 GiB rented
VM. So the daemon computes its budgets when it starts, and a line in the
config file only overrides what it computed.

- **Memory.** The reserve kept back for the host is a share of physical
  memory. The example above has no `reserved_memory` line for that reason.
- **Disk.** A per-user daemon shares its disk with everything else the user
  owns, so it derives the image store limit and the reserved free space from
  that disk. A system daemon takes the two values from its file. The defaults
  there are sized for a server, and `reserved_free` is what protects a small
  disk.
- **Ceilings.** A sandbox limit above what the machine has is cut to what the
  machine has.

The shares are not settled. `enclo doctor` prints the budgets in use, and
`enclo deploy` prints them for the host when it finishes.

One rule holds for every computed default. On an x86-64 host, the VMM fails
to boot a guest with 3290 to 3328 MiB of memory, and `enclo-vmm` refuses 3073
to 3328 MiB. No computed default may land in that range, and admission
returns a request inside it as an API error. The same request succeeds on an
arm64 Mac.

### What the defaults leave out

- **Disk size.** There is no `disk` line. Milestones 1 and 2 have the one
  size of the template in the release.
- **Host mounts.** There is no setting that mounts a host directory into a
  sandbox in milestones 1 and 2. Files go in and out as tar through the files
  API. D31 has the reasons.
- **DNS on a laptop.** A sandbox resolves names through `dns_upstream`. Some
  networks block those servers. When a per-user daemon cannot reach them, the
  DNS gateway falls back to the system resolvers and still drops answers that
  point into denied ranges. `enclo doctor` says which resolver is in use.
- **`host` in the floor.** It is computed at each dial from the interfaces
  the machine has at that moment, so the line does not need editing when a
  laptop changes networks.

### The listener, when you ask for one

Tokens, roles, TLS and the TCP listener arrive in milestone 3, and only on a
host where someone turns them on. `enclo remote expose` does that for clients
that cannot use SSH, such as a CI job. It makes a certificate and a token and
writes lines like these:

```toml
[server]
listen = "203.0.113.10:7443"
tls_cert = "/etc/enclo/tls/cert.pem"
tls_key = "/etc/enclo/tls/key.pem"
```

No default binds every interface.

### Checking and reloading

`enclo daemon --check-config` validates the file and exits. The daemon
reloads most settings on `SIGHUP` and logs the ones that need a restart.

Projects, quotas, policies, and templates are resources, not daemon config.
They live in YAML and go through `enclo apply`, which arrives in milestone 3
with projects and quotas. Policy rule lists follow in milestone 4 and
templates in milestone 5. See
[declarative resources](05-control-plane-api.md#declarative-resources).
Until then there is one implicit project, and its defaults and ceilings are
the `[sandbox]` tables above.

## Upgrades

The rule: upgrading Enclo must not interrupt a running sandbox. It holds for
all three install paths. It would not hold for the
[container image](#a-container-image-later).

- Every install puts a release in a versioned directory, next to the old
  one. That is `~/.enclo/dist/<version>/` locally and `/opt/enclo/<version>/`
  on a deployed host. A running sandbox keeps the shim, the libraries and the
  system image it booted with.
- The daemon restarts, reconnects to every shim, and speaks the shim protocol
  of the current and the previous minor version.
- An old version's directory is deleted when the last sandbox using it is
  gone. A stopped sandbox counts as using it.
- Database migrations run forward at start, after a copy of the file.
- A VMM or guest kernel security fix reaches a sandbox only when it
  restarts. `enclo sandbox list --outdated` shows which ones still run old
  versions, and an event fires for each.

Skipping more than one minor version is unsupported. The daemon refuses to
start against shims it cannot speak to and says which sandboxes to stop.

Downgrades are not supported after a migration. Restore the database copy and
the previous release together.

### Locally, with Homebrew

```
brew upgrade enclo
```

Homebrew replaces its own copy of the release and may delete the old one.
Sandboxes do not run from that copy. They run from
`~/.enclo/dist/<version>/`, which Homebrew does not know about, so a running
sandbox keeps running and a stopped one can start. Whether a running binary
would survive `brew cleanup` deleting its file was never checked, and with
the copy it does not have to be.

The next client after the upgrade reads the daemon's version from
`GET /v1/node`, sees an older daemon, asks it to exit and starts the new
one. The new daemon copies its shim, libraries and system image into `dist`,
migrates the database and adopts the running shims.

A harness session that was open during the upgrade still runs the old
`enclo mcp`, which is now an older client of a newer daemon. What a client
does in that case has no rule yet. The roadmap lists it as owed in
milestone 1.

### On a deployed host

```
enclo deploy <ssh-destination>
```

Upgrading a host is running deploy again, against the same destination, from
a newer CLI. It installs the new versioned directory, repoints
`/opt/enclo/current`, and restarts `enclod`. `KillMode=process` leaves every
shim on the binary it booted with.

Homebrew upgrades the local side without asking, so a client ahead of its
hosts is the normal state.

- A client works with a daemon one minor version behind it, and names the
  contexts that are behind.
- Outside that window the client refuses and prints the command that
  upgrades the host.
- CI tests this from the first deploy release. It deploys version N, starts
  sandboxes, deploys N+1, and checks that they survive and stay
  controllable.

## Monitoring

Milestones 1 and 2 have two commands for this. `enclo status` prints the
current context, how it is reached, the daemon's version, the running
sandboxes and committed memory. `enclo node` prints capacity. Metrics, the
dashboard, alert rules and events arrive in milestone 3.

### Metrics

`/metrics` in Prometheus format, on a separate listener so it can stay off the
public interface. It is off until the config file turns it on, because a
default install opens no TCP port.

| Area | Examples |
| --- | --- |
| Capacity | Committed and available vCPUs and memory, running sandboxes, admission rejections by reason |
| Sandboxes | Count by state and project, create duration histogram, boot stage timings, failures by reason |
| Per sandbox, by label | CPU seconds, memory, disk used, network bytes, exec count. Off by default above a cardinality limit |
| Network | Connections allowed and denied by policy and reason, DNS queries and denials, bytes by project |
| Storage | Bytes by kind, image cache hits and misses, pull duration, collector reclaim |
| API | Requests by route and status, latency, in-flight streams |
| Health | Shims unreachable, reconcile duration, database size |

The repository ships a Grafana dashboard and alert rules for the conditions
that need a human: host nearly full, disk nearly full, sandboxes failing to
boot, a sandbox near its egress budget, and the fence missing.

### Logs

The daemon writes JSON lines to stdout. Under systemd that goes to journald
or a collector. A per-user daemon has nobody reading its stdout, so the
client that starts it points the output at `~/.enclo/log/enclod.log`. Each
line carries the request ID and, where relevant, the sandbox and project.

Per sandbox there are three logs. The console log holds guest kernel and init
output. The decision log records network verdicts. The shim log records what
the supervisor and the VM process did. `enclo logs <sandbox>` reads all of
them.

The console log has a size cap on both platforms. The VMM writes whatever
the guest prints, with no limit of its own, so the supervisor takes the
console through a pipe, drains it, and stops writing to the file at the cap.
Without that, a guest could fill the host's disk by printing, and on a
laptop that disk is the user's.

### Traces

OpenTelemetry export is optional. A create call produces one trace with spans
for admission, image resolve, disk setup, shim start, and guest boot, which is
how you find out where a slow create spent its time.

## Backup and restore

This section is about a deployed host from milestone 3 on, when it holds
things worth keeping. `enclo backup` and tokens arrive then, secrets in
milestone 4, and volumes and snapshots in milestone 5. Back up three things,
all under the data directory.

| What | How | Why |
| --- | --- | --- |
| `state.db` | `enclo backup` writes a consistent copy using SQLite's online backup | Projects, tokens, policies, secrets, and the record of volumes |
| The secret key | Copy the file, store it apart from the database | Without it the secrets in the backup are unreadable |
| `volumes/` and `snapshots/` | Filesystem snapshots, or copy while detached | User data |

Images and blobs are a cache and need no backup. Running sandboxes are not
backed up. After a restore the reconciler marks any sandbox whose directory is
missing as `failed` with reason `lost`.

A local install in milestones 1 and 2 has little to back up. Its sandboxes
are disposable and its images are a cache. `~/.enclo/config.toml` and
`~/.enclo/keys/` are what connect the machine to its deployed hosts. Losing
them costs one `enclo deploy` per host, which makes a new key and writes the
context again. A backup that includes `~/.enclo/keys/` holds a credential for
each host's API, so it deserves the care an SSH key gets.

## Doctor

`enclo doctor` checks the machine it runs on and prints what is wrong and
what to do about it. `enclo setup` runs it first, and `enclo deploy` runs it
on the host as a gate. It arrives in milestone 1 with the checks setup needs
and grows with each platform.

On every machine:

- The shim starts, and it loaded the bundled VMM and guest kernel library,
  not a copy from somewhere else on the system.
- The data directory is writable, supports sparse files, and whether clones
  work.
- The guest kernel has the features the system image needs.
- A test sandbox boots from the bundled Wolfi image, resolves a name,
  reaches a public address, and is refused a private one. On a laptop the
  refused addresses are `127.0.0.1`, the machine's own LAN address and the
  default gateway. On a deployed host they include the host's own public
  address.
- Which DNS resolver the gateway is using, the configured upstreams or the
  system's.
- The budgets the daemon computed for memory and disk, and the one
  writable-disk size.
- The socket path fits the platform's limit.
- The client's version against the daemon's, and which contexts are behind.
- Clock, entropy, file descriptor limits, and free space.

On macOS:

- The processor is Apple Silicon.
- The shim carries the hypervisor entitlement. If it does not, doctor says
  how to sign it again.
- No release file carries the quarantine attribute.
- Which confinement the VM process of its test sandbox ran under, from a
  record that process writes once its Seatbelt profile is in force, and
  that it ran the libraries bundled with the release.
- What is not limited. There is no hard CPU or I/O limit, and admission, the
  guest's memory and the fixed disk size are the caps.

On Linux:

- `/dev/kvm` exists and the daemon's user can open it. The check opens the
  device and does not look at group membership. If it is missing inside a
  VM, the message names the nested virtualization setting.
- Which confinement applied: Landlock, the seccomp filter, or both. Landlock
  has no network rules on the 5.15 kernel these documents name as the
  minimum, so there the seccomp filter is the only thing that keeps IP
  sockets from the VM process.
- For a system daemon, that cgroup v2 is mounted and delegated, and that the
  systemd version is one the unit works on.
- For a per-user daemon, that there are no cgroups and no fence.
- For a system daemon, whether the host fence is installed. The fence is
  optional, so doctor reports its absence and does not fail on it. It tests
  a fence that is there with a live connection the fence should refuse,
  since a rule set that is loaded can still match nothing.
- A system socket exists that this user cannot open, with the fix.

Doctor ends with one paragraph that says what confines a sandbox on this
machine. On macOS without a Seatbelt profile that paragraph says a guest
escape lands in the user's account. Doctor reports that as a fact and does
not fail on it, because nothing the user can do would clear it.

It exits non-zero on failures, so it can gate a deploy.

## Capacity planning

Rough numbers to start from, to be replaced with measurements.

- Memory is the limit on most hosts. Budget the sum of sandbox memory limits
  divided by the memory overcommit ratio, plus about 30 MiB per sandbox for the
  shim, plus the reserve. The 30 MiB matches what Linux x86-64 shows. An idle
  Alpine guest configured with 1 GiB holds 76 MiB of host memory, of which
  43 MiB is guest memory and 33 MiB is everything else. Half of that rest is
  the guest kernel image inside the guest kernel library, which every shim
  holds a private copy of. `scripts/m0-bench.py mem` prints the split. The
  same guest took 96 MiB on macOS arm64, measured as a whole process.
- CPU overcommits well for agent workloads, which mostly wait on a model.
- Disk is the image store limit plus the real usage of writable disks. Sparse
  files make the second number much smaller than the sum of virtual sizes.

Those memory figures come from milestone 0, where one process per sandbox
held both the VMM and the network stack. The design makes a sandbox two
processes, a supervisor and a VM process, and D28 records why. The
supervisor's own footprint has not been measured, so the 30 MiB has to be
measured again on the two-process shim.

`GET /v1/node` and `enclo node` report committed against available for each.

### On a laptop

The daemon computes its memory budget from the machine, as
[Configuration](#budgets-come-from-the-machine) describes, and admission is
the only thing that enforces it. macOS has no cgroups, so nothing caps what a
sandbox's processes use beyond the guest memory and the disk size they were
given.

- A guest can run every vCPU it has at full load for as long as it lives.
  Time to live and idle timeout end it. Nothing slows it down.
- Guest memory is backed lazily, so admission by configured size is
  cautious. The 96 MiB above is what an idle 1 GiB guest held.
- Images and stopped sandboxes pile up under `~/.enclo/data`. The garbage
  collector is milestone 5. Until then `enclo image ls` and `enclo image rm`
  are how the space comes back.

The same holds for a per-user daemon on Linux, which has no cgroups either.

## Troubleshooting map

Start with `enclo status`. It names the context, and several of these
symptoms are a command that ran on a different machine than the user thought.

| Symptom | First command | Usual cause |
| --- | --- | --- |
| A tool call fails with an error that names a context | `enclo status` | The deployed host is down or unreachable, or the key line was removed from its `authorized_keys`. `enclo use local` switches back. Nothing falls back by itself |
| An image that works locally is `image_not_found` on a deployed host, or the other way round | `enclo status` | The guest architecture differs. A Mac runs arm64 guests and the deployed host x86-64 ones |
| A memory size the Mac accepts is refused on a deployed host | `enclo status` | 3073 to 3328 MiB is refused on x86-64 |
| `enclo` on a deployed host says it cannot open the system socket | The command in the error | The user is not in group `enclo`. `enclo deploy --grant <user>`, then a new login |
| No sandbox boots on a Mac | `enclo doctor` | The shim lost its entitlement, a release file is quarantined, or the shim loaded Homebrew's VMM |
| Deploy stops at the preflight | Read its message | No `/dev/kvm`. The provider does not pass virtualization through, or the plan cannot |
| Names do not resolve in a sandbox on a laptop | `enclo doctor` | The network blocks the configured DNS upstreams. Doctor says which resolver is in use |
| Create is refused over its disk size | `enclo node` | Milestones 1 and 2 have one writable-disk size |
| Create fails with `host_full` | `enclo node` | Leaked sandboxes, or limits too generous. Check `enclo sandbox list --sort age` |
| Create is slow | `enclo sandbox inspect <id> --timings` | Image pull. The second create will be fast |
| A tool inside the sandbox cannot connect | `enclo net log <id>` | A domain missing from the policy, or pinned certificates under inspection |
| Sandbox is `failed` | `enclo logs <id>` | Out of memory in the guest, or a boot error in the console log |
| Sandbox is `failed` with reason `host_restarted` | None needed | The machine rebooted under it. Nothing restarts a sandbox |
| Daemon will not start after upgrade | `journalctl -u enclod` on a deployed host, `~/.enclo/log/enclod.log` locally | Shims from a version too old to speak to |
| Disk filling | `enclo image ls` in milestones 1 and 2, `enclo storage df` from milestone 5 | Stopped sandboxes kept past their use, images nobody removed, or an image store limit set too high |
