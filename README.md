# Enclo

Enclo is a sandbox runtime for AI agents. It runs each sandbox in a libkrun
microVM, so an agent harness has somewhere to run the code its model writes.
The plan is local first. Two commands put sandboxes on your own machine and
connect your harness to them, and one more moves them to a Linux machine you
own.

That product is not built. What exists today is milestone 0, a spike you build
from source. It boots a sandbox and runs commands in it.

"Enclo" is a working name. Nothing depends on it yet.

## How to use

You need an Apple Silicon Mac, or a Linux machine with `/dev/kvm`. Intel Macs
are not supported, and Windows is not supported yet. Run every command from
the root of your clone.

### On macOS

With [Homebrew](https://brew.sh) and Rust from [rustup](https://rustup.rs):

```
brew install libkrun libkrunfw erofs-utils e2fsprogs
rustup target add aarch64-unknown-linux-musl
make m0
```

### On Linux

On Debian 13 and Ubuntu 24.04. Your user must be able to open `/dev/kvm`. If
it cannot, run `sudo usermod -aG kvm "$USER"` and log in again.

```
sudo apt install gcc libc6-dev libclang-dev make pkg-config curl erofs-utils e2fsprogs
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/install-libkrun.sh ~/.local/enclo
export LIBKRUN_LIB_DIR=~/.local/enclo/lib64
make m0
```

The second and third lines install Rust from rustup, so skip them if you have
it. The `export` lasts for this shell, and every later build needs it, so add
it to your shell profile. Fedora and openSUSE need fewer steps, and Debian 12
and Ubuntu 22.04 need one more. [Linux in detail](#linux-in-detail) has those.

### What you get

`make m0` builds the guest images and `enclo-shim`, then boots a sandbox: an
Alpine guest that runs `uname -a`, writes a file, fetches a public URL and
shuts down. It needs internet access, and it ends with:

```
PASS: milestone 0 exit test
```

### Run your own commands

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
otherwise. Each run leaves `console.log` and `report.json` in
`guest/out/run`. [The spec file](#the-spec-file) lists every field.

## Status

Milestone 0, "prove the boot path", passes on macOS arm64 and on Linux
x86-64. On Linux arm64 it has passed only in a VM under nested
virtualization. That milestone is a spike: `enclo-shim` boots one microVM
from three block devices with `enclo-agent` as init, runs commands in it, and
gives it a network through a userspace stack. There is no daemon, no API, and
no policy engine yet. There is also no `enclo` command, no release, no
Homebrew formula, no `enclo setup` and no `enclo deploy`. Every one of those
is a plan in the design documents.

The documents in [docs/design](docs/design/README.md) describe what we intend
to build and why. The [roadmap](docs/design/08-roadmap.md#status) has what
milestone 0 measured and what it changed.

Tested with libkrun 1.19.4, 1.19.7 and 1.19.8, libkrunfw 5.5.0, 5.6.2 and
5.6.4, erofs-utils 1.7.1, 1.8.6 and 1.9.4, and Rust 1.98 to 1.100. The Linux
arm64 runs had glibc 2.35 to 2.44.

The milestones, in the roadmap's order:

| Milestone | What it is | State |
| --- | --- | --- |
| 0 | Prove the boot path | Done |
| 1 | Local, from a release, on an Apple Silicon Mac. Install, run `enclo setup`, and a harness has sandboxes | Planned |
| 2 | Deploy. `enclo deploy <ssh-destination>` installs the release on a Linux x86-64 host with KVM over SSH | Planned |
| 3 to 6 | Tokens and management, network policy that holds, state that lasts, 1.0 | Planned |

## What is planned

The product will not be a build from source. On an Apple Silicon Mac it is
meant to be two commands, after which a new session of your agent harness has
sandbox tools:

```
brew install nsttt/enclo/enclo
enclo setup
```

Neither works yet, because there is no release. The
[Homebrew tap](https://github.com/Nsttt/homebrew-enclo) is where the formula
will be published, and it has a block of instructions you can hand to your
agent to do the setup for you.

## The one-paragraph pitch

Hosted sandbox services are easy to use and run on someone else's computers.
The local microVM tools are fast and safe, and a sandbox there lives inside one
process on one machine. The plan is for Enclo to start on that one machine and
move past it. On your own machine a per-user daemon starts when a client needs
it and exits when idle, with no service to run and no token to hold. Your
harness reaches it through one stdio command, `enclo mcp`. Sandboxes outlive
the harness session, and they cannot reach private networks unless you allow
it. `enclo deploy` installs the same daemon as a systemd service on a Linux
box with KVM and sends new sandboxes there, with no change to the harness
configuration. Tokens, projects, quotas and metrics come after that. It needs
no Kubernetes, no Nomad, and no external database. All of this paragraph is
intent, and the status above says what exists.

One limit belongs next to the pitch. On macOS nothing confines the process
that runs the VM yet, so a guest that escapes the VM lands in your user
account. The [security document](docs/design/07-security.md) says what is
planned and what stays open.

## Where to start

Read the [design overview](docs/design/00-overview.md), then the
[architecture](docs/design/01-architecture.md). The
[roadmap](docs/design/08-roadmap.md) says what gets built first.

## Linux in detail

These passed `make m0` and `make test` on 27 November 2026:

| Distribution | Architecture | Where libkrun comes from | What differs |
| --- | --- | --- | --- |
| Debian 13 | x86-64, bare metal | `install-libkrun.sh` | Nothing |
| Debian 13 | arm64, in a container in a VM | `install-libkrun.sh` | Nothing |
| Ubuntu 24.04 | arm64, in a VM | `install-libkrun.sh` | Nothing |
| Fedora 43 | arm64, in a container in a VM | Fedora's packages | One `dnf` line, no libkrun build |
| openSUSE Tumbleweed | arm64, in a container in a VM | openSUSE's packages | One `zypper` line, no libkrun build |
| Debian 12 | arm64, in a container in a VM | `install-libkrun.sh` | `erofs-utils` built from source |
| Ubuntu 22.04 | arm64, in a container in a VM | `install-libkrun.sh` | `erofs-utils` built from source |

x86-64 has run on Debian 13 only, on bare metal. Every arm64 row comes from
one Ubuntu 24.04 VM under nested virtualization on an Apple Silicon Mac.
Ubuntu 24.04 is that VM, and the other five ran inside it in containers, as
root. Bare-metal Linux arm64, KVM nested inside KVM on x86-64, and rented
servers are untested.

Debian and Ubuntu have no libkrun package, so the steps in
[On Linux](#on-linux) build libkrun from source. That needs a C compiler and
libclang.

`install-libkrun.sh` builds libkrun 1.19.8 with the block and network devices
turned on, unpacks the libkrunfw 5.6.4 binary its project publishes, and puts
both under the directory you name. Run as root with no argument, it installs
to `/usr/local`, where the build finds libkrun without `LIBKRUN_LIB_DIR`. Root
then needs cargo on its `PATH`, which `sudo` does not pass on.

Fedora 43 packages libkrun 1.19.8 and libkrunfw 5.6.2, and openSUSE
Tumbleweed had 1.19.7 and 5.5.0 on 27 November 2026. On those, one package
line replaces the `apt` line in [On Linux](#on-linux), and the
`install-libkrun.sh` and `LIBKRUN_LIB_DIR` lines are not needed:

```
sudo dnf install libkrun-devel erofs-utils e2fsprogs gcc make curl      # Fedora
sudo zypper install libkrun-devel erofs-utils e2fsprogs gcc make curl   # openSUSE
```

Run that line first, since it installs curl, then the three Rust lines from
[On Linux](#on-linux), then `make m0`. Both lines ran on arm64 only, in
containers as root, so without `sudo`. The `dnf` line pulls about 130
packages, 633 MiB on a minimal system, because Fedora builds libkrun with GPU
and sound support. `install-libkrun.sh` is untested on both.

Debian 12 packages `erofs-utils` 1.5 and Ubuntu 22.04 packages 1.4, and both
are too old. Debian's backports have nothing newer, and the Debian 13 package
does not install on Debian 12. Follow [On Linux](#on-linux), and build 1.8.6
from source before `make m0`:

```
sudo apt install autoconf automake libtool liblz4-dev zlib1g-dev uuid-dev
curl -fsSLO https://git.kernel.org/pub/scm/linux/kernel/git/xiang/erofs-utils.git/snapshot/erofs-utils-1.8.6.tar.gz
tar -xzf erofs-utils-1.8.6.tar.gz && cd erofs-utils-1.8.6
./autogen.sh && ./configure --prefix=/usr/local --disable-fuse && make && sudo make install
```

`zlib1g-dev` is required. Without it `mkfs.erofs` builds and cannot read a
`.tar.gz`, and the guest build refuses it. `uuid-dev` is optional. If the
build still calls `mkfs.erofs` too old, its message names the binary it
found.

The benchmarks, `make bench` and `scripts/m0-bench.py`, need `python3`. No
package line above installs it, and minimal and container images do not have
it. `make m0` and `make test` do not need it.

Three things to check on Linux. Your user must be able to open `/dev/kvm`,
which on most distributions means being in the `kvm` group. `erofs-utils`
must be 1.7 or newer and built with zlib. The build looks for `mkfs.erofs` in
`/usr/sbin` and `/sbin` as well as on `PATH`, because openSUSE installs it in
`/usr/sbin` and keeps that off a regular user's `PATH`. And Rust has to come
from rustup, because the guest agent needs the musl target.

The five container rows in the table are the only container runs, all on
arm64 inside that one VM. The guest booted in each when the container was
started with `--device /dev/kvm` and the process was root. Root in a
container has no `sudo`, so drop `sudo` from every line here and in
[On Linux](#on-linux), and a fresh Debian
or Ubuntu image needs `apt-get update` first. The device had group ID 994 and
no group name, so joining the `kvm` group does not carry over as written. A
non-root user is untested on most of these distributions, and in a container
on all but Fedora. There, installing the packages set `/dev/kvm` to mode 0666
inside the container, and a user with no extra groups then booted the guest.

## The spec file

The spec is a hand-written file for this milestone. The daemon will write it
when there is one.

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

Any other field is an error. A command that fails does not stop the ones
after it. The shim also exits with 1 when the spec does not load or the guest
does not boot.

## More commands

The pieces of `make m0`, and the measurements:

| Command | What it does |
| --- | --- |
| `make guest` | Cross-compiles the agent and builds `system.erofs`, `rootfs.erofs` and `upper-template.ext4` |
| `make shim` | Builds `target/release/enclo-shim`, and signs it on macOS |
| `./target/release/enclo-shim run examples/m0/spec.json` | Boots the spec. It needs a writable disk at `guest/out/upper.ext4`, which is a copy of the template |
| `make test` | Unit tests, and the network stack's end-to-end tests, which need no VM |
| `make bench` | The boot time and throughput measurements quoted in the design documents |
| `scripts/m0-bench.py syscalls` | Linux only, needs `strace`. The system calls one sandbox makes, for the seccomp filter |
| `scripts/m0-bench.py mem` | Linux only. The host memory an idle guest holds |
| `scripts/seatbelt-spike.sh` | macOS only. Boots the guest with the VM process under a sandbox profile that denies by default |

Set `ENCLO_KRUN_LOG=debug` to see libkrun's own log.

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
so the second run is quick. The remote machine needs everything [On
Linux](#on-linux) installs, and `rsync`. Set `ENCLO_REMOTE_DIR` to keep the
copy somewhere else.

This machine's environment does not travel with the command. If libkrun is
under a private prefix on the remote machine, export `LIBKRUN_LIB_DIR` in the
remote account's profile, or pass it:

```
scripts/remote-run.sh user@kvm-host env LIBKRUN_LIB_DIR=/home/user/.local/enclo/lib64 make m0
```

## Layout

```
crates/
  enclo-shim    the per-sandbox host process
  enclo-vmm     the only crate that links libkrun
  enclo-net     the userspace network stack
  enclo-proto   the protocol between shim and agent
  enclo-agent   guest init, a static Linux binary
guest/          builds the guest disk images
examples/       spec files
scripts/        the exit test, the benchmarks, macOS signing, remote runs,
                the libkrun installer, the Seatbelt spike
packaging/      the macOS entitlements file, for now
docs/design/    the design documents
```

## License

Apache-2.0, to match libkrun and the projects around it.
