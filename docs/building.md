# Building enclo from source

This page is for building enclo from a clone and for working on the pieces
under the `enclo` command. The [README](../README.md) has the short path for
someone who wants sandboxes in their agent harness, which on a Mac is a
Homebrew install with no build. Here you find the build
on macOS and on each Linux distribution tested, what to check on Linux,
running `enclo-shim` by hand with a spec file, the other commands, testing
on another architecture, and the repository layout.

You need an Apple Silicon Mac, a Linux machine with `/dev/kvm`, or Windows
x86-64 with the Windows Hypervisor Platform. Intel Macs are not supported.
Run every command from the root of your clone.

## On macOS

With [Homebrew](https://brew.sh) and Rust from [rustup](https://rustup.rs):

```
brew install erofs-utils e2fsprogs apko
rustup target add aarch64-unknown-linux-musl
make m0
```

## On Linux

On Debian 13 and Ubuntu 24.04. Your user must be able to open `/dev/kvm`. If
it cannot, run `sudo usermod -aG kvm "$USER"` and log in again.

```
sudo apt install gcc libc6-dev libclang-dev make pkg-config curl patchelf e2fsprogs \
    autoconf automake libtool liblz4-dev uuid-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/install-erofs-utils.sh ~/.local
scripts/install-apko.sh
export PATH="$HOME/.local/bin:$PATH"
make m0
```

The second and third lines install Rust from rustup, so skip them if you have
it. `install-apko.sh` puts [apko](https://github.com/chainguard-dev/apko),
which builds the Wolfi root image, in `~/.local/bin`, from the binary its
project publishes and checked against a pinned checksum. The two `export`
lines last for this shell, and every later build needs them, so add them to
your shell profile. Fedora and openSUSE need fewer steps, and Debian 12
and Ubuntu 22.04 need one more. [Linux in detail](#linux-in-detail) has those.


## On Windows

On Windows 11 x86-64, natively, with no WSL. D43 in the [decision
log](design/09-decisions.md) says how it differs from the other hosts.

The Windows Hypervisor Platform must be on. In an administrator's
PowerShell, then restart:

```
Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform
```

Rust from [rustup](https://rustup.rs), the Visual Studio Build Tools with
the C++ workload, LLVM's clang 19 or newer, and git:

```
winget install Microsoft.VisualStudio.2022.BuildTools LLVM.LLVM Git.Git
```

Then the VMM, `krun.dll` and `libkrunfw.dll`, from the same pins as on the
other hosts, and enclo:

```
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-vmm.ps1
cargo build --release -p enclo-cli -p enclo-shim
```

The build copies the two DLLs beside the binaries in `target\release`. The
guest images are not built on Windows: they come from a Linux x86-64
release. `scripts\release-windows.ps1 -Linux <tree>` makes a Windows
release from an unpacked one, and that release runs on its own, the way the
others do. For a build of your own, point `ENCLO_DIST` at a directory that
holds `enclo-shim.exe`, its two DLLs, `system.erofs`, `rootfs.erofs` and
`sandbox-template.ext4`, which `enclo-release unpack-sparse` makes from the
release's `sandbox-template.ext4.sparse`:

```
$env:ENCLO_DIST = 'C:\enclo-dist'
target\release\enclo.exe doctor
```

In place of `rootfs.erofs`, the release's `rootfs.json` beside
`system.erofs` pins the root image, and the first sandbox downloads it.

## What the build gives you

`make m0` builds the guest images and `enclo-shim`, then boots a sandbox: a
Wolfi guest that runs `uname -a`, writes a file, fetches a public URL and
shuts down. It needs internet access, and it ends with:

```
PASS: milestone 0 exit test
```

`make install` takes the same prerequisites. It builds the guest images,
`enclo-shim` and the `enclo` command, and installs them under `ENCLO_HOME`,
which defaults to `~/.enclo`. It is safe to run again. Run it in place of
`make m0` at the end of either block, or after it. The
[README](../README.md#1-install) has what to do next.

## What has been tested

Milestone 0, "prove the boot path", passes on macOS arm64 and on Linux
x86-64. On Linux arm64 it has passed only in a VM under nested
virtualization. Version 0.1.0 of the `enclo` command and both of its
end-to-end suites passed on macOS arm64, and on Linux arm64 in that same
kind of VM. Version 0.2.0, which keeps sandboxes up, has passed only on
macOS arm64. Its Linux host code is checked with
`cargo clippy --target aarch64-unknown-linux-musl` and has not run: the
`SO_PEERCRED` peer check of the control socket, the `/proc` listing of a
process group that `enclo stop` uses on a stuck supervisor, and
`cp --reflink` of a frozen disk. Linux x86-64 has not run the `enclo`
command.

enclo now builds against libkrun 2, from the commit of its main branch
that `scripts/build-vmm.sh` pins, and libkrunfw 6.0.0, whose guest kernel
is Linux 7.3.6 (D42). That pair has run `make smoke` and both end-to-end
suites on macOS arm64. Everything below that names another version ran
before the move, with the VMM's 1.19.4, 1.19.7 and 1.19.8 releases, the
guest kernel library's 5.5.0, 5.6.2 and 5.6.4, erofs-utils 1.7.1, 1.8.6
and 1.9.4, and Rust 1.98 to 1.100. The Linux arm64 runs had glibc 2.35 to 2.44. The
[roadmap](design/08-roadmap.md#status) has what milestone 0 measured and
what it changed.

## Linux in detail

These passed `make m0` and `make test` on 27 November 2026, with libkrun
1.19, before D42. None has run libkrun 2 yet:

| Distribution | Architecture | Where the VMM comes from | What differs |
| --- | --- | --- | --- |
| Debian 13 | x86-64, bare metal | `install-libkrun.sh` | Nothing |
| Debian 13 | arm64, in a container in a VM | `install-libkrun.sh` | Nothing |
| Ubuntu 24.04 | arm64, in a VM | `install-libkrun.sh` | Nothing |
| Fedora 43 | arm64, in a container in a VM | Fedora's packages | One `dnf` line, no VMM build |
| openSUSE Tumbleweed | arm64, in a container in a VM | openSUSE's packages | One `zypper` line, no VMM build |
| Debian 12 | arm64, in a container in a VM | `install-libkrun.sh` | `erofs-utils` built from source |
| Ubuntu 22.04 | arm64, in a container in a VM | `install-libkrun.sh` | `erofs-utils` built from source |

Every row ran before the root image moved from Alpine to Wolfi, so none of
them has run `install-apko.sh` or built the Wolfi image. The Wolfi build has
run on macOS arm64 only so far.

x86-64 has run on Debian 13 only, on bare metal. Every arm64 row comes from
one Ubuntu 24.04 VM under nested virtualization on an Apple Silicon Mac.
Ubuntu 24.04 is that VM, and the other five ran inside it in containers, as
root. Bare-metal Linux arm64, KVM nested inside KVM on x86-64, and rented
servers are untested.

Debian and Ubuntu do not package the VMM, so the steps in
[On Linux](#on-linux) build it from source. That needs a C compiler and
libclang.

`install-libkrun.sh` builds libkrun 2 from the pinned commit with the
block and network devices turned on, unpacks the 6.0.0 binary of the guest
kernel library that its project publishes, and puts both under the
directory you name. libkrun's build needs the musl Rust target of the
host, `rustup target add x86_64-unknown-linux-musl` or the aarch64 one,
for an init of its own that enclo does not run. Run as root with no argument, it installs to `/usr/local`, where the
build finds the VMM without `LIBKRUN_LIB_DIR`. Root then needs cargo on its
`PATH`, which `sudo` does not pass on.

Fedora 43 and openSUSE Tumbleweed package libkrun 1, which enclo no
longer builds against, so on those too the VMM comes from
`scripts/build-vmm.sh` or `install-libkrun.sh`.

Run that line first, since it installs curl, then the three Rust lines and
the two apko lines from [On Linux](#on-linux), then `make m0`. Both lines ran on arm64 only, in
containers as root, so without `sudo`. The `dnf` line pulls about 130
packages, 633 MiB on a minimal system, because Fedora builds the VMM with GPU
and sound support. `install-libkrun.sh` is untested on both.

`scripts/install-erofs-utils.sh` builds erofs-utils 1.9.4 from its pinned
source, and every Linux build needs it: Ubuntu 24.04 packages 1.7.1, Debian
12 packages 1.5 and Ubuntu 22.04 1.4. 1.7.1 writes the 4 GB root image
wrongly, marking some files as big pclusters without saying so in the
superblock, and the guest kernel refuses to read those files,
`/etc/sudoers.d/enclo` among them. The image build therefore asks for 1.9 or
newer, and reads every root image back with `fsck.erofs`, which 1.9.4
finds that fault with. If the build calls `mkfs.erofs` too old, its message
names the binary it found.

The benchmarks, `make bench` and `scripts/m0-bench.py`, need `python3`, and
so does the second half of `make e2e`. No package line on this page installs
it, and minimal and container images do not have it. `make m0` and
`make test` do not need it.

### Three things to check on Linux

Your user must be able to open `/dev/kvm`, which on most distributions means
being in the `kvm` group. `erofs-utils` must be 1.9 or newer. The build looks for `mkfs.erofs` in `/usr/sbin` and `/sbin` as well as
on `PATH`, because openSUSE installs it in `/usr/sbin` and keeps that off a
regular user's `PATH`. And Rust has to come from rustup, because the guest
agent needs the musl target.

### In a container

The five container rows in the table are the only container runs, all on
arm64 inside that one VM. The guest booted in each when the container was
started with `--device /dev/kvm` and the process was root. Root in a
container has no `sudo`, so drop `sudo` from every line on this page, and a
fresh Debian or Ubuntu image needs `apt-get update` first. The device had
group ID 994 and no group name, so joining the `kvm` group does not carry
over as written. A non-root user is untested on most of these distributions,
and in a container on all but Fedora. There, installing the packages set
`/dev/kvm` to mode 0666 inside the container, and a user with no extra
groups then booted the guest.

## Run enclo-shim by hand

`enclo-shim` is the process that boots one microVM. It has four modes:

- `enclo-shim serve --lock-fd N SPEC` is the supervisor of a sandbox that
  stays up. The `enclo` command starts it at a sandbox's first command. It
  holds the agent session, the network stack and the console, and answers
  on `run/ctl.sock`.
- `enclo-shim vm SPEC` is its child, the VM process, which runs the VMM and
  nothing else. Only `serve` and `run` start it.
- `enclo-shim run SPEC` boots, runs the spec's commands once, shuts down
  and writes `report.json`. This is how milestone 0 works, and how you run
  it by hand.
- `enclo-shim ctl RUN_DIR status | exec | kill | shutdown | stream | freeze`
  is a debugging client of a running supervisor's control socket.

The guest's agent also runs as a helper, `/enclo-agent fs tar-in DEST` and
`fs tar-out PATH`, which is how `enclo push` and `enclo pull` move files.

A spec file says what one sandbox boots and runs. Copy the example next to
itself, because the paths in a spec are relative to the spec file, and change
its `exec` list:

```
cp examples/m0/spec.json examples/m0/mine.json
```

```json
"exec": [
  { "argv": ["sh", "-c", "echo hello from the sandbox"] }
]
```

Then give the sandbox a fresh writable disk and run it:

```
cp guest/out/upper-template.ext4 guest/out/upper.ext4
./target/release/enclo-shim run examples/m0/mine.json
```

It prints what the commands print, then one line of timings:

```
hello from the sandbox
enclo-shim: 120.86 ms to hello, 136.14 ms to ready, guest kernel to agent 58.27 ms, result ok
```

The shim exits with status 0 when every command exited with 0, and with 1
when one did not. Each run leaves `console.log` and `report.json` in
`guest/out/run`. [The spec file](#the-spec-file) lists every field and the
other exit statuses.

## The spec file

You write the spec by hand for milestone 0, and the daemon writes one
whenever it boots a sandbox. Its `serve` table, for a supervisor that stays
up, also carries `expires_at_unix` for a sandbox with a time to live: the
supervisor stops the VM then, with or without a daemon.

| Field | Meaning | Default |
| --- | --- | --- |
| `vcpus` | Virtual CPUs | 2 |
| `memory_mib` | Guest memory in MiB | 1024 |
| `system_image`, `root_image`, `writable_disk` | The three disks, as paths relative to the spec file | Required |
| `run_dir` | Where a run leaves `console.log` and `report.json`, relative to the spec file | `run` |
| `hostname` | The guest's hostname | `enclo` |
| `boot_timeout_secs` | How long to wait for the guest to report ready | 30 |
| `exec` | Commands to run in order. Each has `argv`, and may have `env` as a list of `KEY=VALUE` strings, `cwd` and `timeout_secs` | None |
| `network` | `address`, `prefix_len`, `gateway` and `dns_upstream`, all four required. Leave `network` out for a sandbox with no network | None |
| `network.egress` | `public` keeps the guest off loopback and private ranges. `open` allows them | `public` |

The `enclo` command sets four more fields, all optional, that a hand-written
spec leaves out: `stdout_file` and `stderr_file` on an `exec` entry, and
`output_limit_bytes` and `stop_on_failure` at the top level.

Any other field is an error. A command that fails does not stop the ones
after it. The shim also exits with 1 when the spec does not load or the guest
does not boot. It exits with 2 for a usage error, and with 3 when the guest
shut down or restarted by itself before the run was over.

## Making a release

A release is one self-contained tarball for macOS arm64, and the Homebrew
cask in the [tap](https://github.com/Nsttt/homebrew-enclo) installs it.
[Releasing](releasing.md) has the steps, the key and the cask.

```
scripts/release.sh
```

The script refuses a tree with uncommitted changes, unless
`ENCLO_RELEASE_DIRTY=1` says to build anyway. It builds the VMM and the
guest kernel library with `scripts/build-vmm.sh`, the guest images with
`guest/build.sh`, and `enclo` and the shim with the build machine's paths
taken out. It gives the shim the rpath `@loader_path/../lib` and nothing
else, signs it with the hypervisor entitlement, writes a manifest of every
file and signs it, and writes `target/dist/enclo-<version>-darwin-arm64.tar.gz`.
The version is the workspace's, in `Cargo.toml`. It uploads nothing.

| In the tarball | What it is |
| --- | --- |
| `bin/enclo` | The `enclo` command |
| `libexec/enclo-shim` | The shim, signed ad hoc with the hypervisor entitlement |
| `lib/libkrun.1.dylib`, `lib/libkrunfw.5.dylib` | The project's own builds of the VMM and the guest kernel library |
| `share/enclo/system.erofs`, `share/enclo/rootfs.erofs` | The guest agent, and Wolfi |
| `share/enclo/sandbox-template.ext4.sparse` | The writable-disk template, packed |
| `share/enclo/files.sha256` and `.sig` | Every file in the tree, signed |
| `share/licenses/` | The licences of what is bundled, and where the kernel's source is |
| `LICENSE`, `VERSION` | The licence, and the version with the commit it was built from |

Without `ENCLO_RELEASE_SIGNING_KEY`, which only the release job of the `ci`
workflow has, the script makes a key for that one build and compiles its
public half into the binaries, so a release built by hand trusts itself
and nothing else.

`scripts/build-vmm.sh` builds libkrun from its pinned release tarball with
the block and network devices, and libkrunfw from the prebuilt kernel
bundle its project publishes for macOS builders, so no Linux kernel is
built. libkrun's guest init is cross-compiled with Apple's clang, a Debian
sysroot its Makefile downloads, and the `rust-lld` that comes with Rust.
It needs Rust and the Command Line Tools, nothing from Homebrew, and about
15 seconds on an M1 Max. On Linux it builds the same libkrun and takes the
project's prebuilt libkrunfw.

## The sandbox image

Every sandbox boots `rootfs.erofs`, a read-only image of
[Wolfi](https://wolfi.dev) with languages, Docker and coding agents in it,
which `guest/build.sh` builds. Four things in `guest/` decide what is in it:

| File | What it holds |
| --- | --- |
| `guest/wolfi.yaml` | The packages, by name, Wolfi's repository and signing key, and the `user` account. This is the file people edit |
| `guest/wolfi.lock` | Every package those names pull in, at an exact version, for aarch64 and x86-64. `guest/mkimage.sh lock` writes it |
| `guest/extras.lock` | What Wolfi does not package: Claude Code, OpenCode, the Cursor agent and Kotlin, each by URL and SHA-256. `guest/extras.sh lock` writes it |
| `guest/rootfs/` | Files enclo adds on top: the image's user and environment in `etc/enclo`, the sudo rule, Docker's settings, and `etc/enclo/boot`, which the agent runs at every boot to start Docker |

`guest/mkimage.sh wolfi` builds the root filesystem with
[apko](https://github.com/chainguard-dev/apko), asking for each locked
package at its exact version, so a build gives the same packages until the
lock changes. apko checks every package's signature against Wolfi's key.
Then it appends `guest/rootfs` and the tools `guest/extras.sh stage`
downloads, each checked against its pinned SHA-256, to the same tar.
`mkimage.sh rootfs` packs the tree into EROFS with `mkfs.erofs`. The
tarball is kept in `guest/out/cache` and built again only when one of the
locks or a file of `guest/rootfs` changes.

To change what a new sandbox comes with:

```
$EDITOR guest/wolfi.yaml    # add or remove a package name
guest/mkimage.sh lock       # resolve the names again, into guest/wolfi.lock
make install                # build the image and install it
enclo run "COMMAND THAT USES THE NEW PACKAGE"
```

Then commit both files. A build refuses a lock made from another version of
`wolfi.yaml`, so the two cannot drift apart. `apk search NAME` in a sandbox
finds a package's name, and so does https://github.com/wolfi-dev/os, where
each package is a YAML recipe. To take Wolfi's newer versions of the same
packages, run `guest/mkimage.sh lock` with no edit, and `guest/extras.sh
lock` for the newest coding agents.

The image is about 4 GB, from an 8 GB tree. It is shared read-only by every
sandbox and read as it is used, so its size costs a download and the disk
it sits on, not boot time: a command that boots its sandbox still took
0.17 s on an M4 Max. A release does not carry it.
`scripts/pack-rootfs.sh` compresses it with zstd, to 2.8 GB, cuts it into
parts that fit a GitHub release, and writes `rootfs.json`, the pin the
release carries instead. The first sandbox downloads the parts.
[Releasing](releasing.md) has the rest. `make install` and a source tree
use `guest/out/rootfs.erofs` as it is, and download nothing.

Three things in the guest make Docker work, and they are worth knowing
before changing the agent:

- The agent makes every mount private and gives commands a mount namespace
  of their own, whose root is the sandbox's root. runc's pivot_root needs
  both, and a process that joins a container with `docker exec` lands at
  its namespace's root, which in a chroot would be the agent's system
  image.
- `/var/lib/docker` is a directory of the sandbox's disk itself, bound in
  past the overlay, since Docker's own overlays cannot sit on another one.
- The guest kernel has nftables and no iptables compatibility layer, so
  Docker uses its nftables firewall, which `guest/rootfs/etc/docker` sets.

A sandbox made by an enclo that booted Alpine cannot run commands on this
image, because its disk holds Alpine's `/bin` and `/lib`, which hide
Wolfi's. `enclo pull` still copies its files out. D40 in the
[decision log](design/09-decisions.md) has why the image is Wolfi and how it
is built, and D41 why it holds this much and runs commands as `user`.

## Commands

The pieces of `make m0` and of `make install`, the tests, and the
measurements:

| Command | What it does |
| --- | --- |
| `make guest` | Cross-compiles the agent and builds `system.erofs`, `rootfs.erofs`, `upper-template.ext4` and `sandbox-template.ext4` |
| `make shim` | Builds `target/release/enclo-shim`, and signs it on macOS |
| `make cli` | Builds `target/release/enclo`, the `enclo` command |
| `make install` | Builds the guest images, the shim and the `enclo` command, and installs them under `ENCLO_HOME`. Safe to run again |
| `make uninstall` | Removes what `make install` wrote and nothing else. Sandboxes stay |
| `guest/mkimage.sh lock` | Resolves `guest/wolfi.yaml` with apko and writes `guest/wolfi.lock`. [The sandbox image](#the-sandbox-image) has when to run it |
| `guest/mkimage.sh wolfi TARBALL` | Builds the Wolfi root filesystem the locks pin, with `guest/rootfs` on top, for this machine's architecture, unless `TARBALL` was built from the same recipe |
| `guest/extras.sh lock` | Asks each vendor for its latest release of the tools Wolfi does not package and writes `guest/extras.lock` |
| `scripts/pack-rootfs.sh IMAGE OUT URL NAME` | Compresses the root image into release parts and writes their pin, `rootfs.json`. `scripts/release.sh` runs it |
| `scripts/install-apko.sh [PREFIX]` | Linux only. Installs the pinned apko release in `PREFIX/bin`, `~/.local/bin` by default |
| `scripts/release.sh` | macOS arm64 only. Builds the self-contained `target/dist/enclo-<version>-darwin-arm64.tar.gz` from a clean tree and prints its SHA-256. [Making a release](#making-a-release) has the rest |
| `scripts/build-vmm.sh [OUTDIR]` | Builds the release's libkrun and libkrunfw into `guest/out/vmm/<os>-<arch>/lib`, with install names relative to an rpath |
| `./target/release/enclo-shim run examples/m0/spec.json` | Boots the spec. It needs a writable disk at `guest/out/upper.ext4`, which is a copy of the template |
| `make test` | Unit tests, and the network stack's end-to-end tests, which need no VM |
| `make smoke` | `scripts/serve-smoke.sh`: drives one `enclo-shim serve` through its control socket on a real VM, with stand-in specs and no install |
| `make e2e` | The smoke test, then end to end tests of the `enclo` command and of its MCP server, `scripts/e2e-cli.sh` and `scripts/e2e-mcp.py`. They install into a temporary `ENCLO_HOME` and boot real VMs, so they need a machine that can, and a network. The MCP suite needs `python3`. On an M1 Max the whole run took 207 s. Each suite stops every VM of every home it made and ends by checking that no process of its temporary directory is left |
| `make bench` | The boot time and throughput measurements quoted in the design documents |
| `scripts/m0-bench.py syscalls` | Linux only, needs `strace`. The system calls one sandbox makes, for the seccomp filter |
| `scripts/m0-bench.py mem` | Linux only. The host memory an idle guest holds |
| `scripts/seatbelt-spike.sh` | macOS only. Boots a guest under the Seatbelt profile the VM process applies to itself, prints every denial the system logged, and runs the shim's own test of what the profile refuses |

Set `ENCLO_KRUN_LOG=debug` to see the VMM's own log.

## Testing on another architecture

A guest has the architecture of the host that boots it, so testing x86-64
from an Apple Silicon laptop takes a second machine. One command runs
anything from this checkout there:

```
scripts/remote-run.sh user@kvm-host                  # make m0
scripts/remote-run.sh user@kvm-host make test
scripts/remote-run.sh user@kvm-host scripts/m0-bench.py boot
```

It copies the working tree as it is, uncommitted changes included, to
`enclo-remote/<name of this directory>/` in the remote home directory, runs
the command, and copies the run's reports back to
`guest/out/remote/<destination>/`. Build output stays on the remote machine,
so the second run is quick. The remote machine needs everything
[On Linux](#on-linux) installs, and `rsync`. Set `ENCLO_REMOTE_DIR` to keep
the copy somewhere else.

This machine's environment does not travel with the command. If the VMM is
under a private prefix on the remote machine, export `LIBKRUN_LIB_DIR` in the
remote account's profile, or pass it:

```
scripts/remote-run.sh user@kvm-host env LIBKRUN_LIB_DIR=/home/user/.local/enclo/lib64 make m0
```

## Layout

```
crates/
  enclo-cli     the `enclo` command and its MCP server
  enclo-ctl     the control protocol between the command and a supervisor
  enclo-tar     tar streams, and an extractor that trusts no archive
  enclo-shim    the per-sandbox host processes, supervisor and VM
  enclo-vmm     the only crate that links the VMM
  enclo-net     the userspace network stack
  enclo-proto   the protocol between shim and agent
  enclo-agent   guest init, a static Linux binary
guest/          builds the guest disk images. `wolfi.yaml` and `wolfi.lock`
                say what the root image holds
examples/       spec files
scripts/        the installer behind `make install`, the release build,
                the end to end tests of the command and its MCP server,
                the exit test, the benchmarks, macOS signing, remote runs,
                the VMM installer, the Seatbelt spike
packaging/      the macOS entitlements file, for now
docs/           this page, and the design documents in docs/design
```
