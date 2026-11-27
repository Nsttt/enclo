# Enclo

Enclo is a sandbox runtime for AI agents. It runs each sandbox in a libkrun
microVM, so an agent harness has somewhere to run the code its model writes.
The plan is local first. Two commands put sandboxes on your own machine and
connect your harness to them, and one more moves them to a Linux machine you
own.

That product is not built. What exists today is milestone 0, a spike you build
from source.

"Enclo" is a working name. Nothing depends on it yet.

## Status

Milestone 0, "prove the boot path", passes on macOS arm64 and on Linux x86-64.
That milestone is a spike: `enclo-shim` boots one microVM from three block
devices with `enclo-agent` as init, runs commands in it, and gives it a
network through a userspace stack. There is no daemon, no API, and no policy
engine yet. There is also no `enclo` command, no release, no Homebrew
formula, no `enclo setup` and no `enclo deploy`. Every one of those is a plan
in the design documents.

The documents in [docs/design](docs/design/README.md) describe what we intend
to build and why. The [roadmap](docs/design/08-roadmap.md#status) has what
milestone 0 measured and what it changed.

What comes next, in the roadmap's order:

| Milestone | What it is | State |
| --- | --- | --- |
| 0 | Prove the boot path | Done |
| 1 | Local, from a release, on an Apple Silicon Mac. Install, run `enclo setup`, and a harness has sandboxes | Planned |
| 2 | Deploy. `enclo deploy <ssh-destination>` installs the release on a Linux x86-64 host with KVM over SSH | Planned |
| 3 to 6 | Tokens and management, network policy that holds, state that lasts, 1.0 | Planned |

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

## Try milestone 0

This is the only part you can run today, and it is a build from source. A
release is planned to carry its own libkrun and libkrunfw. This build uses the
ones you install below.

You need a machine that can run VMs: Apple Silicon with macOS, or Linux with
`/dev/kvm`. The guest has the same architecture as the host.

Install the dependencies. On macOS with Homebrew:

```
brew install libkrun libkrunfw erofs-utils e2fsprogs
rustup target add aarch64-unknown-linux-musl
```

On Linux the tested path is Debian 13, which has no libkrun package, so
libkrun is built from source. That needs a C compiler and libclang:

```
sudo apt install gcc libc6-dev libclang-dev make pkg-config curl erofs-utils e2fsprogs
rustup target add x86_64-unknown-linux-musl
scripts/install-libkrun.sh ~/.local/enclo
export LIBKRUN_LIB_DIR=~/.local/enclo/lib64
```

`install-libkrun.sh` builds libkrun 1.19.8 with the block and network devices
turned on, unpacks the libkrunfw 5.6.4 binary its project publishes, and puts
both under the directory you name. Run as root with no argument, it installs
to `/usr/local`, where the build finds libkrun without the variable. Root
then needs cargo on its `PATH`, which `sudo` does not pass on. On an arm64
host the Rust target is `aarch64-unknown-linux-musl`.

Fedora 43 and later package libkrun 1.19 and libkrunfw 5, so
`sudo dnf install libkrun-devel erofs-utils e2fsprogs gcc make curl` should
replace the apt line and the two libkrun lines. We have not run that.

Three things to check on Linux. Your user must be able to open `/dev/kvm`,
which on most distributions means being in the `kvm` group. `erofs-utils`
must be 1.7 or newer, which rules out the package in Debian 12. And Rust has
to come from rustup, because the guest agent needs the musl target.

Then, from the repository root:

```
make m0
```

That builds three guest images into `guest/out`, builds `enclo-shim`, signs it
if the host is macOS, and runs the exit test: boot Alpine from an EROFS image
with a writable overlay, run `uname -a` through the agent, fetch a public URL,
and shut down cleanly. It ends with `PASS: milestone 0 exit test`. It needs
internet access for the Alpine download and for the URL.

The pieces, if you want to run them by hand:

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

Each run leaves `console.log` and `report.json` in `guest/out/run`. Set
`ENCLO_KRUN_LOG=debug` to see libkrun's own log.

Tested with libkrun 1.19.4 and 1.19.8, libkrunfw 5.5.0 and 5.6.4, erofs-utils
1.8.6 and 1.9.4, and Rust 1.98 to 1.100.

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
so the second run is quick. The remote machine needs the same prerequisites
as above and `rsync`. Set `ENCLO_REMOTE_DIR` to keep the copy somewhere else.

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
