# Building milestones 1 and 2

Working plan for branch `feat/deploy`. The owner asked on 1 December 2026
for milestones 1 and 2 of [the roadmap](design/08-roadmap.md) in full, with a
prebuilt Linux release and commits to this branch as pieces work. This file
tracks the order of the work and what is done. It is deleted before the
branch merges, and what it learned goes into the design documents and the
decision log.

The design documents are the specification. Where building shows a part of
them is wrong, the code follows what works and the document is corrected in
the same commit, with a decision log entry when a decision changes.

## Conventions every piece follows

- Dependencies follow the technology choices in
  [Architecture](design/01-architecture.md#technology-choices): tokio,
  axum and hyper for the daemon's HTTP and WebSocket, rustls for TLS,
  SQLite in WAL mode through `rusqlite` with its bundled build. The shim,
  the agent and the guest stay as small as they are. Any other new crate
  needs a reason in its commit message.
- Crates follow the [repository layout](design/01-architecture.md#repository-layout).
  Where building needs a different split, the layout section is corrected
  in the same commit.

## Tracks

Steps 1 to 5 run as four parallel tracks, each on its own branch cut from
`feat/deploy`, merged back into `feat/deploy` as they finish:

| Track | Branch | Steps | Owns |
| --- | --- | --- | --- |
| Daemon | `feat/deploy-daemon` | 1, 2 | `enclo-api`, `enclo-store`, `enclo-daemon`, `enclo-mcp`, `enclo-cli` |
| Images | `feat/deploy-images` | 3 | `enclo-image`, `guest/` image tooling |
| Network | `feat/deploy-network` | 4 | `enclo-net`, the network parts of `enclo-shim` |
| Release | `feat/deploy-release` | 5 | `packaging/`, `scripts/release*`, `.github/`, the Seatbelt parts of `enclo-shim` |

A track that needs a change in a crate another track owns keeps that change
small and says so in its commit message, so the merge stays easy.
- Every piece ships with unit tests, and with checks in `scripts/e2e-cli.sh`
  or `scripts/e2e-mcp.py` when it changes what a user sees.
  `make test`, `cargo clippy --all-targets -- -D warnings` and `make e2e`
  pass before a commit.
- Linux code runs on `enclo-dev` before its commit says it works there.
- Commit messages follow the repository's style: a conventional subject and
  a body that says what was run and what was not.

## Test machines

- This Mac (Apple M1 Max, macOS 27): macOS arm64.
- `enclo-dev`: Debian 13 x86-64 VM on lycoris, VM 130, 4 vCPUs with the
  host CPU and nested KVM, 6 GiB, 60 GiB disk, `root@192.168.100.40`
  reached with `ssh -J root@10.0.0.220`. Builds the Linux release and runs
  Linux tests.
- A second, fresh Debian 13 VM is made for milestone 2's exit test and
  deleted after it.

## Order

Each step names the design sections it implements.

### Milestone 1

1. [x] **Daemon core.** `enclo daemon`: per-user Unix socket in `~/.enclo`,
   started on demand under a lock by any client, idle exit, peer UID check,
   SQLite state store and schema, reconciler, adoption of running shims,
   `host_restarted`, capacity and admission, TTL and idle timeout, version
   handoff to a newer client. HTTP/1.1 `/v1` with JSON: sandboxes, execs,
   `run`, output by offset, signal, files (read, list, tar in and out,
   write, delete), logs, node. OpenAPI document generated and checked in.
   (05 API shape, Authentication, State store, Quotas; 01; D24.)
2. [x] **Clients on the API.** CLI and MCP server talk to the daemon through
   a `Backend` over HTTP. `enclo mcp` answers `initialize` and `tools/list`
   without the daemon. `enclo status`, `enclo node`, `enclo uninstall`.
   (05 Clients, CLI, MCP server; D30.)
3. [x] **Images.** OCI pull, flattening with whiteouts, hard links, xattrs
   and zstd layers, EROFS build with the bundled `mkfs.erofs` in tar mode,
   cache, `enclo image ls` and `rm`, the default image pulled by setup,
   arm64 refusal message. (03 Storage; roadmap "OCI flattening".)
4. [x] **Network policies.** `none`, `public`, `open` (config-gated, never
   from MCP), the floor with its host entry computed at each dial over the
   current interfaces and on-link subnets, the DNS gateway with rebinding
   protection and the fallback to system resolvers, doctor reporting the
   resolver. (04 Networking.)
5. [ ] **Release and macOS confinement.** Self-contained macOS arm64 tree
   with the project's own builds of the VMM and guest kernel library
   (kernel built in CI), relative library paths, signed checksum manifest
   with the public key compiled in, copy to `~/.enclo/dist/<version>/` on
   first use, Homebrew formula under its own `libexec`, the Seatbelt
   profile, entitlement repair in setup. (06 Operations; 07 Security; D29.)
6. [ ] **Milestone 1 exit test**, as the roadmap states it.

### Milestone 2

7. [x] **Linux local mode and release.** Linux x86-64 tarball with bundled
   libraries, `install.sh`, per-user daemon on Linux.
8. [ ] **Linux confinement.** `no_new_privs`, Landlock, seccomp deny-list
   (no IP sockets in the VM process) and the measured allow-list, cgroup per
   sandbox under the system unit, `enclo host fence` with its own nftables
   table. (07 Security.)
9. [x] **System daemon.** `enclod` systemd unit, `KillMode=process`,
   `Delegate=yes`, `User=enclo`, socket for the `enclo` group, the error
   that names the fix, no per-user daemon beside it. (06; D26.)
10. [x] **Contexts and SSH transport.** `enclo use`, `enclo context`,
    `ENCLO_CONTEXT`, `enclo mcp` resolving once, hidden `enclo dial-stdio`,
    forced-command deploy key, no fallback to local. (05 Contexts; D25.)
11. [x] **Deploy.** `enclo deploy <ssh-destination>` with preflight, release
    sent over SSH and checked against the manifest, doctor gate, smoke test,
    default image pull, upgrade in place, `--name`, `--no-use`, `--dry-run`,
    `--artifact`, `--no-key`, `--fence`, `--grant`, `--remove --purge`.
    (D26; roadmap milestone 2.)
12. [ ] **Streams and versions.** WebSocket attach for exec with PTY and
    stdin. Version check on `GET /v1/node` against deployed hosts, one minor
    version back. Context and architecture named in tool results and
    `enclo status`; the x86-64 memory range refused at admission.
13. [ ] **Measurements and hosts.** KVM-in-KVM boot time on x86-64, the
    tested host list.
14. [ ] **Milestone 2 exit test**, as the roadmap states it, against a fresh
    Debian 13 VM.

## Log

- 2026-12-01: branch made from `main` at `d4f6f10`. `enclo-dev` created.
- 2026-12-01: `make m0` passes on `enclo-dev`, the first guest booted under
  KVM inside KVM on x86-64 (Xeon E3-1245 v5 under Proxmox, VM with
  `cpu: host`): 748.11 ms to hello, 776.95 ms to ready, guest kernel to
  agent 315.88 ms, default m0 spec. One run. Step 13 measures it properly.
- 2026-12-01: the four milestone 1 tracks started. Four at once ran into
  the model provider's rate limits, so the Images, Network and Release
  tracks were stopped and the tracks now run one at a time, Daemon first.
  What the stopped tracks had pushed stays on their branches:
  `feat/deploy-network` at `4ab75b3` (the three policies, the floor, the
  rebinding filter, doctor naming the resolver), `feat/deploy-release` at
  `35e7881` (signed manifests, the dist copy, the Seatbelt profile; the
  signing key is the `ENCLO_RELEASE_SIGNING_KEY` Actions secret).
  `feat/deploy-images` had pushed nothing.
- 2026-12-01: steps 1 and 2 done on `feat/deploy-daemon`, D35. The daemon
  drives the interim sandboxes; `make e2e` passes 653 checks through it.
  Images and Network plug in at `enclo_daemon::images::resolve` and
  `enclo_daemon::policy::resolve`.
- 2026-12-01: subagents stopped at the owner's request; the work goes on in
  the main thread. Step 4 merged and finished there (`24aadab` and the
  measurement commit after it). Boot and throughput measured again on the
  two-process shim against `f07d8b0`, on this Mac and on `enclo-dev`.
- 2026-12-01: step 5 in the main thread. The release track's two commits
  merged (the Seatbelt decision renumbered D36). `scripts/build-vmm.sh`
  builds libkrun and libkrunfw with nothing from Homebrew; `release.sh`
  makes the self-contained, signed tarball; a fresh unpack with an empty
  home passed doctor with the bundled libraries and booted a sandbox.
  `ci.yml`, `docs/releasing.md` and the cask template written; setup
  re-signs a shim that lost its entitlement. Left in step 5: the first CI
  run, the tap PR once a release exists, a boot on a second Mac, macOS 26.
  The pinned `mkfs.erofs` moves to step 3, where images need it.
- 2026-12-01: step 3 in the main thread, D37. `enclo-image` pulls,
  flattens and builds; the daemon, CLI and MCP create take an image.
  make e2e passed every check on this Mac (686) and the images section on
  enclo-dev. Owed: a pinned `mkfs.erofs` in the release (pulls use the
  host's until then), and a real image with whiteouts.
- 2026-12-01: step 7. The Linux x86-64 release builds on enclo-dev with
  cargo zigbuild against glibc 2.34, ships install.sh, and works as a
  non-root user in the kvm group: install, doctor, a sandbox. The
  per-user daemon on Linux is the same code as on macOS. enclo-dev has a
  `tester` user, zig and cargo-zigbuild for this; remove them with it.
- 2026-12-01: steps reordered: 9, 10 and 11 (the system daemon, contexts
  and deploy) before 8 and 12, since deploy is what the owner asked for.
  Step 10's client side built, D38: contexts, `enclo use`, `--context`,
  `dial-stdio`, the system socket rule. A context from this Mac drove
  enclo-dev's per-user daemon: run, new, exec, ls, push and pull. The
  forced-command key comes with deploy.
- 2026-12-01: steps 9, 10 and 11, D39. From this Mac to enclo-target
  (VM 131, a fresh Debian 13 x86-64 with nested KVM, made for this):
  deploy in 12 s with doctor and the smoke test passing; the key gets no
  shell; the daemon runs as enclo with a 0660 socket and no TCP port; a
  sandbox kept running across `systemctl restart enclod` and an upgrade
  in place; --grant let a second user in, and one outside the group got
  the error with the fix and no daemon of its own; the MCP server ran a
  command there; a pulled image ran there; --remove --purge left nothing,
  authorized_keys byte for byte as before. Owed for step 14: the exit
  test as written (a harness session, the host's own address refused
  from a sandbox there), and `--fence`.
