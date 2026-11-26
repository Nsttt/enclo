# Enclo

Enclo is a self-hosted sandbox service for AI agents. It runs each sandbox in a
libkrun microVM and puts an authenticated API in front of them, so an agent
harness on another machine can create a sandbox, run commands in it, and throw
it away.

"Enclo" is a working name. Nothing depends on it yet.

## Status

Milestone 0, "prove the boot path", passes on macOS arm64 and has not been run
on Linux yet. That milestone is a spike: `enclo-shim` boots one microVM from
three block devices with `enclo-agent` as init, runs commands in it, and gives
it a network through a userspace stack. There is no daemon, no API, and no
policy engine yet.

The documents in [docs/design](docs/design/README.md) describe what we intend
to build and why. The [roadmap](docs/design/08-roadmap.md#status) has what
milestone 0 measured and what it changed.

## The one-paragraph pitch

Hosted sandbox services are easy to use and run on someone else's computers.
The local microVM tools are fast and safe, and they stop at the edge of one
process on one machine. Enclo sits between them. One daemon on a Linux box with
KVM gives you a remote API with tokens, projects, quotas, network policy,
metrics, and an upgrade path. It needs no Kubernetes, no Nomad, and no external
database.

## Where to start

Read the [design overview](docs/design/00-overview.md), then the
[architecture](docs/design/01-architecture.md). The
[roadmap](docs/design/08-roadmap.md) says what gets built first.

## Try milestone 0

You need a machine that can run VMs: Apple Silicon with macOS, or Linux with
`/dev/kvm`. The guest has the same architecture as the host.

Install the dependencies. On macOS with Homebrew:

```
brew install libkrun libkrunfw erofs-utils e2fsprogs
rustup target add aarch64-unknown-linux-musl
```

On Linux, install libkrun 1.19.x and libkrunfw 5.x with their development
files, `erofs-utils`, `e2fsprogs`, and the Rust target for the guest:
`x86_64-unknown-linux-musl` or `aarch64-unknown-linux-musl`. The Linux path is
untested so far.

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

Each run leaves `console.log` and `report.json` in `guest/out/run`. Set
`ENCLO_KRUN_LOG=debug` to see libkrun's own log.

Tested with libkrun 1.19.4, libkrunfw 5.5.0, erofs-utils 1.9.4 and Rust 1.98.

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
scripts/        the exit test, the benchmarks, macOS signing
packaging/      the macOS entitlements file, for now
docs/design/    the design documents
```

## License

Apache-2.0, to match libkrun and the projects around it.
