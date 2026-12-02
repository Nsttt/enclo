# Security

Enclo exists to run code that should not be trusted. This document states who
the adversaries are, what stands between them and the host, and what remains
open. It is meant to be read skeptically.

The answers depend on where Enclo runs, so most sections below give them per
placement.

| Placement | Daemon | A shim runs as | Arrives in |
| --- | --- | --- | --- |
| Local on macOS, Apple Silicon | Per user, started on demand | The logged-in user | Milestone 1 |
| Local on Linux | Per user, started on demand | The logged-in user | Milestone 2 |
| A deployed Linux host | `enclod` under systemd, installed by `enclo deploy` | The unprivileged `enclo` user | Milestone 2 |

The deploy target is Linux x86-64 with KVM. Linux arm64 is not one. It has
booted a guest only in a VM under nested virtualization on Apple Silicon,
and a bare-metal run is still owed.

Of the layers described here, milestone 0 built the VM boundary and the
address check of the `public` policy. Everything else is an intention, and
each section says which milestone it belongs to. The interim `enclo`
command of D32 runs on those two layers and adds none.
[Known gaps](#known-gaps) lists what it leaves open.

## Adversaries

| Who | Assumed capability | In scope |
| --- | --- | --- |
| Code in a sandbox | Arbitrary code as root in the guest, including a modified kernel module or a replaced agent | Yes. This is the main case |
| A client of the API | In milestones 1 and 2, whoever can open the daemon's socket, directly or through SSH, with every API call at any rate. From milestone 3 also the holder of a token, with the calls its role permits | Yes for what the client sends, which the daemon validates. Before milestone 3 every client is an administrator, so nothing limits what it may ask for |
| The harness and its model | The harness is the API client. Through `enclo mcp` its model can make any tool call, with arguments a prompt injection chose. Through the harness's own shell tool, when the harness does not sandbox that tool, it can run `enclo` and anything else the user can | No. Enclo confines what runs in a sandbox. It does not confine the harness |
| Other processes of the same user on a laptop | Can open the daemon's socket, and read and rewrite everything under `~/.enclo`, binaries and keys included | No. Stated here and not solved |
| Someone who copies a deploy key from the laptop | The whole API of that deployed host, and no shell there | Partly. See [the deploy channel](#the-deploy-channel) |
| A network attacker | Can observe and modify traffic between a laptop and a deployed host, and between a host and the internet | Yes. Locally the client and the daemon share a Unix socket, and no network lies between them |
| A malicious image or registry | Controls the contents of an OCI image | Yes |
| The host operator or host root | Full control of the machine. On a laptop this is the user | No. Operators are trusted |
| Another sandbox on the same CPU | Timing and speculative execution side channels | Partly. See [side channels](#side-channels) |

## What each machine holds

A laptop holds its user's home directory, SSH keys, cloud credentials and
browser sessions. It is the machine with the most to lose, and in milestone 1
it is the only place Enclo runs.

After a deploy the laptop holds more. Under `~/.enclo/keys/` sits one deploy
key per deployed host, and each reaches that host's Enclo API. The user's own
SSH identity is usually on the laptop too, and deploy needed it to be root on
the host or able to become root. So one compromise of the user's account on
the laptop reaches every host deployed from it.

A deployed host holds whatever else its owner runs there, a place on some
network, and often a public address with sshd listening on it.

## What the adversary wants

1. Escape to the host.
2. Reach the private network the host sits on.
3. Read or change another sandbox, or another project's data.
4. Steal a secret bound to the sandbox.
5. Exhaust the host so other work stops.
6. Use the host as a relay for abuse.
7. Move from one machine to another through the deploy channel.

## Layers

### The VM boundary

The guest runs in a hardware-virtualized VM with its own kernel, under KVM on
Linux and Hypervisor.framework on Apple Silicon. It sees a handful of virtio
devices: block, network, vsock, console, balloon, and entropy. No device gives
it a host path or a host socket. The VMM's boot filesystem is a virtio-fs
device, a virtual one that holds the VMM's init and nothing from the host.
TSI, the mode that proxies guest sockets from inside the VMM, is off.

There are no host mounts in milestones 1 and 2, so no virtio-fs device
carries a host directory into a guest. The VMM's README warns that virtio-fs
does not confine the guest to the shared directory. On macOS nothing like
Landlock stands behind it. A mount also cannot follow a sandbox to a deployed
host. Files go in and out as tar through the files API. D31 in the
[decision log](09-decisions.md) records the choice.

This layer depends on the hypervisor and on the VMM's device emulation being
correct. Both are code we do not write. The VMM is younger and less audited
than Firecracker or QEMU. That is the largest inherited risk in the project,
and the next layer exists because of it. On macOS the next layer does not
exist yet, so there this one is all that stands between a guest and the
user's account.

### Shim confinement

The VMM's README says to treat the guest and the VMM as one security context
and to isolate the VMM with host mechanisms. So we plan for the case where the
guest controls the process that runs the VM.

#### Two processes

A sandbox is two processes from the `enclo-shim` binary, a supervisor and a
VM process. D28 in the decision log records the split.

| | Supervisor | VM process |
| --- | --- | --- |
| Does | Runs the network stack, the policy engine and the DNS gateway. Owns the control socket and the listening end of the agent socket. Drains the guest console. Enforces the hard time to live | Runs the VMM and nothing else |
| Holds | IP sockets to destinations the policy allowed. The secrets bound to this sandbox and no others | The hypervisor handle, the disk images, one end of the socket pair that carries guest frames, and its connection to the agent socket |
| Reads from the other side | Ethernet frames, DNS queries, TLS ClientHellos, agent protocol frames and console bytes. The guest writes them, or whoever controls the VM process does | Whatever the guest does to its virtio devices |

A guest that breaks out of the VM lands in the VM process. At that moment the
process holds no secret and no IP socket. What it can open next depends on the
platform, and the two sections below answer that for each.

The split inverts the roles milestone 0 has. In the spike, `enclo-shim vm`
holds the VMM, the network stack and the agent link in one process, and
`enclo-shim run` only starts it and reads its report. Moving the stack, the
agent socket and the session code into the supervisor is a rewrite of the
shim. The boot times and the throughput figures in these documents were
measured with the stack inside the VM process and must be measured again. So
must the system call list below.

What confines the two processes differs by placement.

| Mechanism | Deployed Linux host | Local Linux | macOS |
| --- | --- | --- | --- |
| User | `enclo`, unprivileged | The logged-in user | The logged-in user |
| `no_new_privs` | Both processes | Both processes | Does not exist |
| seccomp | Both processes. The VM process is also denied IP sockets | The same | Does not exist |
| Landlock | Both processes | Both processes | Does not exist |
| cgroup limits | Per sandbox | None. A per-user daemon has no cgroup to put a shim in | Does not exist |
| The fence | If the operator applied it | None. It is keyed on a cgroup | Does not exist |
| Seatbelt profile | Not used | Not used | On the VM process, applied by the process itself. A sandbox whose profile does not apply does not boot |

Milestone 1 ships on macOS only. Its sandboxes have the VM boundary, the
policy engine in the supervisor, and the Seatbelt profile on the VM process.
The two Linux columns arrive in milestone 2.

#### On Linux

Both processes of a shim that has finished starting:

- Run as the unprivileged `enclo` user on a deployed host, and as the
  logged-in user under a per-user daemon. `no_new_privs` is set either way.
- Sit behind a seccomp filter. No `execve`, no `ptrace`, no `mount`, no new
  namespaces.
- Are restricted by Landlock to their own sandbox directory and read-only
  access to the image store. The VM process also keeps `/dev/kvm`. Neither
  can read another sandbox's disk, the database, or the secret key. Under a
  per-user daemon the same rules keep them out of the rest of the user's home
  directory, SSH keys included.
- On a deployed host, live in a cgroup with CPU, memory, process, and I/O
  limits. A per-user daemon has no cgroup, so those limits do not exist
  there.

The VM process's filter also refuses `socket` for the IP address families. An
attacker who breaks out of the guest lands in a process that cannot open a
connection to any IP address. Its one path to the network is the socket pair
into the supervisor, where the policy that applied to the guest applies to it
too. On Linux the split contains the network.

On the minimum kernel, 5.15, and on Debian 12's 6.1, Landlock has no network
rules, so that seccomp filter is the only network control on the VM process.
`enclo doctor` prints which controls applied.

To go further the attacker needs a second bug. One kind is a host kernel bug
reachable through the filter. The other is a bug in how the supervisor reads
what the VM process sends it. The supervisor's frame parser is the remaining
path to the network: the length-prefixed Ethernet framing, smoltcp behind it,
the DNS forwarder, the ClientHello reader, and the agent protocol decoder.
The supervisor treats all of it as input from the adversary, whether the
guest wrote it or the VM process did.

An attacker who takes the supervisor as well holds IP sockets and the secrets
of that one sandbox. Landlock still keeps them in the sandbox directory. What
they can connect to is the next layer's problem.

#### On macOS

None of seccomp, Landlock, cgroups or the fence exists on macOS. Both
processes run as the logged-in user. Seatbelt is the one confinement macOS
offers a process, and the shim uses it on the VM process.

The VM process reads its spec, loads libkrun and the guest kernel library,
and then applies a deny-default profile to itself, before libkrun creates
the VM. If the profile does not apply, the process ends with the reason and
the sandbox does not boot. The profile is
`crates/enclo-shim/src/vm.sb`, and `seatbelt.rs` beside it applies it. It
allows:

- Reading the system image, the root image, and the two libraries, each by
  its real path.
- Reading and writing the sandbox's writable disk and its run directory.
- Connecting to Unix sockets in the run directory, which is how the VMM
  reaches the agent socket the supervisor listens on.
- Reading the metadata of any path.
- What Apple's `system.sb` allows every sandboxed process.

It has no rule for IP and none for starting processes. The VM's network
link is a socket pair the supervisor handed over before the process
started, and using a descriptor the process already holds needs no rule.

A guest that escapes the VM therefore lands in a process that cannot read
the user's home directory, SSH keys or `~/.enclo/keys`, cannot write
outside its own disk and run directory, cannot connect to or listen on any
IP address, cannot reach Unix sockets elsewhere, the daemon's included, and
cannot start a program. Going further needs a second bug, as on Linux: one
in the kernel reachable through what the profile allows, or one in how the
supervisor reads what the VM process sends it.

The supervisor is not confined. It holds the network stack and the IP
sockets, so a bug in its parsers still lands in the user's account. Before
the profile, both processes were in that position, and the split contained
nothing on macOS.

`enclo doctor` reports which confinement the VM process of its test
sandbox ran under, from a record that process writes once the profile is in
force.

Three cautions about Seatbelt.

- It is an unsupported private interface that an OS update can break. Apple
  does not document the profile language for third parties and has
  deprecated `sandbox-exec`. Codex and Claude Code both ship on it, which
  shows it works today and promises nothing about the next release.
- The VMM has booted under a deny-default profile on one Mac and one macOS
  version, 27.0.1. Apple documents Hypervisor.framework as usable from an
  entitled, sandboxed process, and the runs agree with that. They say
  nothing about macOS 26, which no Mac available to the project runs, or
  about the next release.
- The profile covers the VM process only. The supervisor on macOS stays
  unconfined. A bug in its parsers lands in the user's account with or
  without the profile.

#### The first run of the Seatbelt spike

`scripts/seatbelt-spike.sh` runs the milestone 0 `enclo-shim vm` under
`sandbox-exec` with a profile that denies by default. It ran on an M1 Max
with macOS 27.0.1, with the VMM at 1.19.8 and the guest kernel library at
5.6.4, both from Homebrew.

The profile imports `system.sb`, Apple's baseline for any sandboxed process,
and allows the following and nothing else.

- Executing and reading the shim binary.
- Reading the spec file, the system image, the root image and Homebrew's
  library tree.
- Reading and writing the writable disk and the run directory.
- Reading the metadata of any path.
- Unix sockets inside the run directory.

It has no rule for Hypervisor.framework. The entitlement on the binary was
enough.

| Run | Result |
| --- | --- |
| The profile as listed, with no rule for IP sockets | The guest booted, ran `uname` and wrote to its disk. The agent said hello after 162 ms and 122 ms in two runs. The guest's `wget` failed at the name lookup, because the milestone 0 VM process holds the network stack and the profile gave it no IP socket |
| The same profile plus IP sockets | The whole milestone 0 run passed, with hello after 124 ms and 123 ms |
| `ls` of the home directory under the first profile | Refused |

An unconfined run earlier in the same session said hello after 181 ms. These
few runs show no cost from the profile and cannot rule out a small one.

What the run does not show.

- **Other macOS versions.** macOS 26 was not tried.
- **A profile the shim applies to itself.** `sandbox-exec` is a deprecated
  wrapper. The shipped shim has to apply the profile from inside, before it
  loads the VMM, through an interface Apple does not support for third
  parties.
- **The two-process shim.** The run used the milestone 0 layout. The first
  row is the nearest thing to the designed VM process, which needs no IP
  socket.
- **What `system.sb` allows.** It is Apple's file and it grants some system
  services and read-only settings. Nobody has gone through it rule by rule.
- **A narrow library rule.** Homebrew's build of the VMM links graphics
  libraries from other formulae, so the profile lets the process read the
  whole Homebrew prefix. A release with its own build of the VMM would name
  one directory.
- **Hard use.** Three commands, a few runs. Nothing here is a test suite, and
  a guest that drives devices the run never touched could reach a rule the
  profile lacks.

#### The second run: the profile the shim applies itself

On 1 December 2026 the spike was run again with the profile built into the
shim, on the same M1 Max with macOS 27.0.1. `scripts/seatbelt-spike.sh`
repeats it. This time:

- The VM process applies the profile itself, through
  `sandbox_init_with_parameters`, which libSystem exports and Apple's
  headers leave out. Chromium has applied its renderer profiles this way
  for years. `sandbox-exec` plays no part.
- The shim is the two-process one. The supervisor holds the network stack,
  and the VM process holds no IP socket, so the profile has no rule for IP.
- The profile names single files: the two images, the writable disk, and
  libkrun and libkrunfw by real path. Homebrew's whole prefix is no longer
  readable. The guest kernel library is loaded before the profile goes on.

| Run | Result |
| --- | --- |
| Boot, `uname`, a write to the disk, `wget` of a public page, 256 MB written, synced and hashed | All passed. The guest said hello after 203 ms |
| `enclo doctor` from the source tree | Passed, and reported that the VM process ran under the profile |
| `make e2e`: the serving smoke test and both end-to-end suites, every sandbox under the profile | Passed |
| Denials the system logged for the shim during the boot | None. The log showed the profile being applied, so the capture worked |
| A confined child process, from the shim's unit tests | Reading and writing outside the sandbox's files, listing the home directory, a TCP connection to loopback, a UDP datagram to a public address, a Unix socket outside the run directory and starting `/bin/echo` were all refused. Its own files and the Unix socket in its run directory worked |

Three things the run showed about Seatbelt itself.

- The system does not log every denial. In a probe, a refused `bind` and a
  refused `fork` were logged, and a refused TCP `connect` and UDP `sendto`
  were not. "No denials logged" is therefore weaker than "nothing was
  refused". The guest working end to end is the stronger evidence.
- Creating an IP socket is not refused. Seatbelt checks `connect`, `bind`
  and `sendto`, so an escaped process can hold an IP socket and cannot use
  it.
- Paths are matched after symlinks are resolved. `/etc/hosts` is not
  `/private/etc/hosts` to a profile, so every parameter is a real path.

Still owed:

- **macOS 26.** No Mac with macOS 26 was available, and a CI runner has no
  hypervisor to boot a guest on. The release workflow runs the shim's unit
  test of the profile on GitHub's macOS runner, which shows the profile
  applies and refuses on that version without booting anything.
- **The release build.** The runs above used Homebrew's libkrun. A run with
  the bundled libraries is in the release section of the roadmap.
- **`system.sb`.** Still nobody has gone through it rule by rule.
- **Hard use.** More than before, and still a handful of commands.

#### What milestone 0 measured

Milestone 0 settled when the filter goes on. The call that starts the VM
takes over the process and never returns, so the filter has to be installed
before the VM exists, and the VMM opens the disk images and the console log
by path inside that call. The filter therefore has to admit VM setup as well
as steady state. That means opening files under the Landlock set, memory
mapping, thread creation, and the KVM ioctls that create a VM. It can still
refuse `execve`, `ptrace`, `mount` and new namespaces from the first
instruction.

It also produced the list, from `scripts/m0-bench.py syscalls` on Linux
x86-64 with the VMM's 1.19.8 release. One sandbox that boots, runs `uname`,
fetches a page over HTTPS and powers off makes 65 different system calls.
Thirteen of them happen only before the point where a filter can go on,
`execve` among them. That leaves 52 for the filter.

| Phase | Distinct calls | What is in it |
| --- | --- | --- |
| VM setup, from the filter to the agent's connection | 40 | 21 that nothing later makes: `clone3`, `prctl`, `mprotect`, `munmap`, `brk`, `eventfd2`, `epoll_create1`, `dup`, `tgkill`, `getrandom`, `rseq`, `set_robust_list`, `sigaltstack`, `rt_sigaction`, `rt_sigreturn`, `sched_getaffinity`, `getpid`, `gettid`, `fstat`, `fstatfs`, `statx`. The other 19 are also in the row below |
| A running guest, through to exit | 31 | `ioctl`, `epoll_wait`, `epoll_ctl`, `read`, `write`, `preadv`, `pwritev`, `fsync`, `futex`, `poll`, `close`, `fcntl`, `mmap`, `madvise`, `openat`, `rename`, `clock_nanosleep`, `sched_yield`, `rt_sigprocmask`, `exit`, `exit_group`, and the ten socket calls of the network stack: `socket`, `bind`, `connect`, `accept4`, `sendto`, `recvfrom`, `setsockopt`, `getsockopt`, `getpeername`, `shutdown` |

So a second, tighter filter is worth having. Applied to every thread once the
agent has connected, it takes away thread creation, `prctl` and `mprotect`
from a process the guest may by then control. The 31 still include `openat`
and `rename`, which the spike uses to write its report and the real shim will
not need, and `socket`, `connect` and `bind`, which the network stack needs
for as long as the guest runs.

Four limits on this list. It comes from one run of one workload, so it is a
floor: a filter built from it needs a test suite behind it before it kills
anything. It is the x86-64 list, and arm64 names some calls differently. It
says nothing about arguments. Of the 2,465 `ioctl` calls in the run, all
but five are KVM requests, 23 different ones, and 2,389 are `KVM_RUN`. A
filter that allows `ioctl` whatever the request allows far more than those.
And it was traced from one process that held both the VMM and the network
stack. With two processes the list divides. The ten socket calls belong to
the stack and move to the supervisor. The VM process keeps the socket pair
and one Unix socket connection, to the agent socket. It needs no IP socket,
which is what lets its filter refuse the IP families. Which of the 52 calls
each process needs is unmeasured, and each needs its own trace.

So seccomp arrives in two steps in milestone 2. A deny-list is enforced
first: `execve`, `ptrace`, `mount` and new namespaces in both processes, and
IP sockets in the VM process. An allow-list built from the traces logs what
it would have refused, and is enforced once it has a test suite behind it.

Two weaknesses to name.

All shims on a host run as the same user, `enclo` on a deployed host and the
logged-in user locally. On Linux, Landlock and seccomp separate them. On
macOS nothing does. Per-sandbox user IDs through user namespaces would add a
third separation on Linux, and they are planned for milestone 6.

The VM process keeps Unix sockets, because the VMM connects to the agent
socket itself when the guest first dials. The daemon's API socket is a Unix
socket too, and the daemon authorizes by peer user ID, which every shim
shares with it. Nothing in this design yet stops an escaped VM process on
Linux from connecting to that socket and calling the API as an
administrator. Whether Landlock or the filter can refuse the connection is
unverified. There are no host mounts, and the `open` policy exists only
where the config file enables it, so an API client cannot reach the host's
files or its private network. This is a way into other sandboxes. It is no
way out to the host.

### Network policy and the fence

The policy engine in the supervisor decides what a well-behaved supervisor
connects to. Part of it is the floor, whose `host` entry covers the host's
own addresses, a public one included. On a rented server that entry is what
keeps a `public` sandbox away from the host's own sshd. Milestone 2's exit
test checks it: from a sandbox on the deployed host, a connection to that
host's own public address is refused.

The host fence, an nftables rule set keyed on the shims' cgroup, decides what
a compromised supervisor can connect to. On Linux the VM process has no IP
socket, so the fence is the control that stops goal number two after an
attacker has taken the supervisor as well.

The fence exists in one placement only.

- On a deployed Linux host it is opt-in. `enclo deploy --fence` applies it in
  its own nftables table while root is in hand, and `enclo host fence` does
  the same later. Deploy does not apply it unasked, because it changes
  firewall state on a machine that may already run Docker or ufw. `enclo
  doctor` reports when it is absent. Without it, a compromised supervisor
  reaches whatever the host can.
- Under a per-user daemon on Linux there is no cgroup to key on, so there is
  no fence.
- On macOS there is no fence. Doctor says so as a fact about the platform,
  and does not print a warning nobody can act on.

Nothing else stands in for it. Landlock's network rules, on kernels that have
them, name TCP ports and not addresses, so they cannot say "public addresses
only" for the supervisor.

The fence has never been applied to a host. Whether its cgroup match works
for outgoing connections, and beside Docker's or ufw's rules, is unverified.

DNS on a laptop has one exception to the rule that a sandbox never uses the
host's resolver. When the fixed public upstreams cannot be reached, the
gateway falls back to the system resolvers, and doctor says which resolver is
in use. The rebinding filter still applies, so an answer that points into a
denied range is dropped and the sandbox cannot connect to an internal name it
looked up. Its queries do reach a resolver that knows internal names, which
they never do on the public upstreams.

The [networking document](04-networking.md) lists the limits of domain rules,
including domain fronting on shared edges.

### API authorization

Who may call the API depends on how the daemon is reached. D24, D25 and D30
in the decision log record the choices.

**Local.** `~/.enclo` has mode 0700 and the socket inside it 0600. The daemon
accepts a peer only when the peer's user ID equals its own. There is no
token, no certificate and no TCP port, and there is one implicit project.
This keeps other users of the machine out. It does nothing about the user's
own processes. Every process that runs as the user is an administrator of
that user's sandboxes, and can read and rewrite everything under `~/.enclo`.

**Deployed.** The system socket is `/run/enclo/enclod.sock`, mode 0660, group
`enclo`. Members of the group are administrators, and `enclo deploy --grant
<user>` adds one. A user who cannot open the socket gets an error that names
the fix. A per-user daemon is never started beside a system one, since it
would run with its own state and without cgroups. A client on another machine
reaches the same socket through SSH, and the daemon authorizes the request as
the Unix user the SSH key logs in as. Encryption and host authentication are
SSH's. No port is opened on the host.

**The opt-in listener.** Tokens, roles, TLS and the TCP listener arrive in
milestone 3 with `enclo remote expose`, for clients that cannot use SSH. From
then a token is bound to one project and one role. Every handler checks the
project on the resource against the project on the token, in one place,
before any work. The `runner` role limits a leaked agent token to the
sandboxes that token created. Until then no role is narrower than
administrator on any path. The container image, a later deploy path that D26
records, needs a network listener, so tokens come with it. That listener
binds to 127.0.0.1 by default and is reached through an SSH port forward, a
mesh VPN address or a reverse proxy.

**The harness.** It always runs the stdio command `enclo mcp`, which `enclo
setup` registers through the harness's own command. The harness's
configuration holds no address, certificate or token, so it has nothing in it
for a model to read out or for a prompt injection to send away. `enclo mcp`
opens no listener.

`enclo mcp` limits itself. It lists, runs in and removes only the sandboxes
that carry its session label. It cannot pick a network policy other than the
default, and it cannot publish a port. That narrows what a prompt-injected
model can ask for through the tools. It is a convention in the client and
protects nothing against a harness whose shell tool runs unsandboxed. Such a
harness can run `enclo` itself, or edit `~/.enclo/config.toml`.

The harness may close that path, and Enclo does not rely on it. Claude Code's
shell sandbox blocks Unix sockets unless configured to allow them, and
Codex's Linux sandbox blocks creating them by default. With those on, the
model cannot drive `enclo` from its shell tool. Both harnesses start MCP
servers outside that sandbox, which is why `enclo mcp` reaches the daemon
either way.

The `open` policy exists only where the config file enables it, and the MCP
server can never select it. A policy the API client can widen is a policy a
prompt-injected model can widen. Locally the config file is the user's own,
so this closes the tool path and leaves open any process that can write the
file.

The daemon never passes client input to a shell. Image references, paths, and
labels are validated against strict grammars. File API paths are resolved
inside the guest by the agent, so a traversal there stays in the guest. The
other direction needs the same care. A tar archive that comes out of a
sandbox is hostile input, and the client that unpacks it on the host refuses
absolute paths, `..` components, and links that point outside the target
directory.

### The deploy channel

`enclo deploy <ssh-destination>` installs the release as a systemd service on
a Linux host over SSH and makes that host the current context. D26 records
why this is the first deploy path. It is a new way between two machines, so
it gets a layer of its own.

Deploy runs the user's own `ssh`. The host key question and any password are
SSH's to ask, and deploy never passes an option that accepts a host key
without asking. It needs root on the target once. A read-only preflight runs
before anything is written. Deploy records every file, user, group and unit
it creates in a manifest, and refuses to write into a directory it did not
create. It opens no TCP port, forwards no agent, copies no secret from the
laptop, and never runs as a side effect of a harness tool call. A bug in the
install or the remove step is still a bug with root, on a machine that may
hold other things.

The CLI checks the release tarball against a signed checksum manifest before
it sends it, and the host checks it again. The host needs no outbound access
to install.

Afterwards the laptop holds a deploy key for that context under
`~/.enclo/keys/`. The harness's API calls use it, so they work with no agent,
passphrase or password. On the host, the key's line in the login user's
`authorized_keys` carries `restrict` and a forced command. Whatever command
the client asks for, sshd runs `enclo dial-stdio`, which copies bytes to and
from the daemon's socket. sshd allows that key no forwarding and no terminal.
The key reaches the Enclo API of that host and gets no shell.

What that does not cover:

- The key is an unencrypted file. Whoever copies it is an administrator of
  that host's sandboxes until its line is removed. No narrower role exists
  before milestone 3.
- It depends on sshd honoring the forced command, and on nothing else
  rewriting `authorized_keys`.
- `enclo deploy --no-key` skips the key and uses the user's own SSH identity
  for every API call. The harness's connection then rides a credential that
  can also open a shell, often as root.
- The user's own SSH identity was on the laptop before Enclo was. An attacker
  in the user's account has it, through the agent or as a file, and no key
  design of Enclo's changes that.

So the laptop is a way into every host deployed from it. A guest escape on
macOS, while it lands in the user's account, reaches all of them.

### Resource limits

What caps a sandbox depends on the placement.

On a deployed Linux host each sandbox's cgroup carries CPU, memory, process
and I/O limits, and admission refuses work the host cannot hold. Per-project
quotas arrive in milestone 3.

Under a per-user daemon on Linux, and on macOS, there are no cgroups.
Admission in the daemon is the only budget, computed from the machine when
the daemon starts. A guest is capped by its memory size and its disk size and
by nothing else. There is no hard CPU or I/O limit, so a sandbox can run its
vCPUs flat out, and on a laptop that drains the battery. `enclo doctor` says
which limits the placement has.

Three caps hold in every placement.

- The writable disk has one fixed size in milestones 1 and 2, and a request
  for another size is refused. A guest cannot fill more than that.
- The supervisor drains the guest console through a pipe with a size cap, on
  both platforms. In milestone 0 the VMM wrote the console log with no limit,
  so a guest could make it as large as the disk allowed.
- The supervisor enforces the hard time to live itself. Locally no service
  manager restarts a crashed daemon, and a timer that lived only in the
  daemon would stop with it. Idle timeouts stay in the daemon, which stays up
  while anything runs.

One thing is not capped. Images and stopped sandboxes pile up under
`~/.enclo/data` and are removed by hand until the garbage collector arrives in
milestone 5.

The image manager caps pull size and unpacked size, so a crafted image cannot
fill the disk. The API rate limits per token once tokens exist.

### Supply chain

Releases are built in CI from a tagged commit, with a signed checksum
manifest and a software bill of materials. The public key that verifies the
manifest is compiled into the CLI. A hash of the tarball could not be
compiled in, because the Linux tarball contains the Linux CLI.

A release is self-contained apart from its root image. It holds `enclo`,
`enclo-shim`, the project's own builds of the VMM and the guest kernel
library, the system image, a pinned `mkfs.erofs`, a writable-disk template,
and `rootfs.json`, the pin of the Wolfi root image that sandboxes and doctor
boot. That image is about 4 GB, so it is published beside the release in
parts and downloaded on first use (D41). The signed manifest covers the
pin, and the pin names the SHA-256 of every part and of the image, so the
image is trusted exactly as far as the release that pins it. An install
pulls in no other package, so it trusts one release and one signature. The
VMM, the guest kernel library, and `erofs-utils` are pinned by version and
hash. The guest kernel config is in the repository.

The install script of milestone 2 is weaker than that. It checks the tarball
against a checksum manifest it fetched from the same host, and it verifies no
signature. That catches a damaged download and not a compromised release
host. Only the CLI verifies the manifest's signature, which it does before a
deploy.

The shim finds the VMM and the guest kernel library by a path relative to
itself, which D29 records. Homebrew's own formula for the VMM owns the same
file names in its library directory, so on macOS the release installs under
the Enclo formula's libexec, and `enclo doctor` checks that the shim loaded
the bundled VMM. On first use the versioned shim, libraries and system image
are copied to `~/.enclo/dist/<version>/`, where a later `brew upgrade` cannot
remove files a running sandbox pinned. That copy belongs to the user, so any
process of the user can replace it. On a deployed host root installs the
release and the daemon runs as `enclo`, so a compromised daemon or shim
cannot rewrite the binaries the next sandbox boots.

Bundling makes the project the distributor of the VMM and of the Linux
kernel inside the guest kernel library. There is no upstream macOS binary of
the guest kernel library, so release CI builds that kernel. Two duties
follow. A security fix to either library reaches users only through an Enclo
release. And the guest kernel library's README requires a binary
distribution to be accompanied by the source of the bundled kernel and of
the library, so the plan is a source bundle with each release. Nobody
qualified has checked that reading of the licences. That check comes before
the first public artifact.

On macOS the shim is signed ad hoc in CI with the hypervisor entitlement.
Milestone 0 only ran binaries signed on the machine that ran them. Whether
releases move to a Developer ID is open in the roadmap.

Images come from registries the operator allows. The default allow-list is
empty apart from Docker Hub and GHCR, and a project can be restricted to
digests or to its own templates. Locally the operator is the user's config
file.

## Walkthrough of the goals

An attacker advances one process at a time. This table says what they hold
at each step and what is still in the way.

| The attacker controls | They hold | Still in the way |
| --- | --- | --- |
| The guest, on any platform | Root in the guest and its virtio devices | The VM boundary. The policy engine for anything they send to the network |
| The VM process on a deployed Linux host | The `enclo` user inside Landlock, the seccomp filter and a cgroup. The socket pair and the agent connection. Unix sockets. No IP socket and no secret | A host kernel bug reachable through the filter, or a bug in the supervisor's parsers. The daemon's API socket may be reachable, as [shim confinement](#shim-confinement) says |
| The VM process under a per-user Linux daemon | The same, as the logged-in user and with no cgroup. Landlock keeps the home directory out of reach | The same |
| The supervisor on Linux | IP sockets, the secrets of one sandbox, and the control socket | The fence, on a deployed host that has one. Nothing for the network anywhere else. Landlock for the filesystem |
| The VM process on macOS with no profile | The user's account | Nothing |
| The VM process on macOS with the profile | What the profile allows | The profile, which is a private interface, and the supervisor's parsers |
| The supervisor on macOS | The user's account | Nothing |

The same thing, by goal:

| Goal | Stopped by, on Linux | Stopped by, on macOS | Residual risk |
| --- | --- | --- | --- |
| Escape to host | KVM, then the confinement of the VM process | Hypervisor.framework, then the Seatbelt profile of the VM process | On Linux, a KVM or VMM bug plus a kernel bug reachable through the seccomp filter. On macOS, a Hypervisor.framework or VMM bug plus a kernel bug reachable through the profile, or a bug in the unconfined supervisor |
| Reach the private network | The policy engine and the floor. After an escape, the VM process has no IP socket. After the supervisor falls, the fence | The policy engine and the floor. After an escape, the profile refuses every IP connection | On Linux without the fence, and always under a per-user daemon, a compromised supervisor reaches whatever the host can. On macOS an escape reaches whatever the Mac can. On a laptop the floor misses VPN ranges in public address space |
| Cross sandboxes or projects | Separate VMs and Landlock. API checks by project from milestone 3 | Separate VMs | Shared user ID between shims. On Linux, the daemon's API socket from an escaped VM process. On macOS an escape reads every sandbox's disk under `~/.enclo/data`. Before milestone 3 every API client is an administrator. Side channels |
| Steal a secret | Secrets arrive in milestone 4. Their values never enter the guest or the VM process | The same | Misuse against the allowed host while the sandbox lives. Supervisor memory after a second bug. On macOS an escape runs as the user who owns the secret store and its key file |
| Exhaust the host | On a deployed host, cgroups and admission, and quotas from milestone 3. Under a per-user daemon, admission alone | Admission, the guest's memory size, the fixed disk size and the console cap | No hard CPU or I/O limit on macOS or under a per-user daemon. Shared page cache and host kernel memory are not fully accounted. Images and stopped sandboxes pile up until milestone 5 |
| Relay abuse | Egress limits, byte budgets and the decision log, from milestone 4 | The same | A sandbox with `public` policy can send traffic until it hits a limit. Outbound SMTP is denied by default. From a laptop that traffic carries the user's home or office address |
| Move between machines | On the deployed host, sshd's forced command, so the deploy key gets the API and no shell | On the laptop, the user's account is all that guards the key file | The key is an unencrypted file and opens the whole API. The user's own SSH identity may be root on the host. A macOS escape reaches both |

## Known gaps

These are open on purpose and should be closed or accepted in writing before
1.0.

- **Only Seatbelt confines the shim on macOS.** seccomp, Landlock, cgroups
  and the fence do not exist there. The VM process holds itself to a
  deny-default profile, and the supervisor is unconfined. A bug in the
  supervisor's parsers lands in the user's account. The profile has run on
  macOS 27.0.1 only.
- **Seatbelt is an unsupported private interface.** An OS update can break
  it. Because a sandbox does not boot when its profile fails to apply, such
  an update stops every sandbox on that Mac until a release fixes the
  profile.
- **Some figures predate the two-process shim.** The system call list was
  traced when milestone 0 ran the network stack inside the VM process, and
  has to be traced again for each process.
- **An escaped VM process may reach the daemon's API socket on Linux.** It
  runs as the daemon's user and keeps Unix sockets. Nothing designed so far
  refuses the connection.
- **No hard resource limits on macOS.** Admission and the size of the guest
  are the only caps. A sandbox can use its vCPUs fully.
- **No cgroups for a per-user Linux daemon.** So it has no CPU, process or
  I/O limits and no fence. A deployed host has both.
- **Every process of the local user is an administrator.** The daemon checks
  the peer's user ID and nothing else. That includes the harness, and its
  shell tool when the harness does not sandbox it.
- **No role narrower than administrator on the socket and SSH paths.** A
  deploy key opens the whole API of its host. What `enclo mcp` refuses to do
  is a convention in the client. Roles arrive with tokens in milestone 3.
- **The deploy key is an unencrypted file on the laptop.** One compromise of
  the laptop account reaches the API of every host deployed from it.
- **Deploy runs as root on the target.** The preflight, the manifest and the
  refusal to write into directories it did not create limit a bug there.
  They do not remove it.
- **The floor on a laptop has holes.** It denies private ranges and the
  machine's own on-link subnets. A VPN that routes ranges in public address
  space is outside both, and so is anything internal that is reached only
  through the default gateway. The [networking document](04-networking.md)
  has the detail.
- **DNS can fall back to the system resolver on a laptop.** Queries from a
  sandbox then reach a resolver that knows internal names. The rebinding
  filter still drops answers in denied ranges.
- **No memory encryption or attestation.** A host operator can read guest
  memory. Confidential computing is out of scope.
- **No per-sandbox network namespace.** Shims share the host's network stack
  and are separated by policy and the fence. A namespace per shim would be
  stronger and needs a privileged helper.
- **The fence is optional, and exists only on a deployed Linux host.** It
  needs root once and changes firewall state, and some operators will skip
  it.
- **Guest kernel updates need a sandbox restart.** A long-lived sandbox runs
  the kernel it booted with.
- **No independent audit.** One is on the roadmap before 1.0.

The interim `enclo` command, which the
[roadmap](08-roadmap.md#the-interim-command) describes, is what a harness
can run today. So these gaps are open now, and not in a later milestone.

- **The unconfined shim on macOS is in use.** The interim command boots the
  milestone 0 shim as the user with no profile. A guest escape on macOS
  lands in the user's account, and a harness can run code there today.
- **The caller is checked by user ID only.** The daemon of D35 accepts a
  connection to its socket only from its own user, and a sandbox's
  supervisor does the same on its control socket. Every process of that
  user can still run `enclo` against any sandbox. It protects the machine
  from code in a sandbox, not from the harness. No test has connected as a
  second user.
- **One egress mode.** A sandbox has milestone 0's `public` mode, which
  refuses loopback, private ranges and the cloud metadata address, or it has
  no network device. There is no floor computed from the host's interfaces
  and no other policy to choose.
- **Sandboxes pile up, more slowly.** There is no time to live. A VM shuts
  down after 15 minutes with no command running, and the MCP server removes
  unnamed session sandboxes unused for 14 days when it starts, but the disks
  of the rest stay until `enclo rm` or `enclo prune`, each sparse and able
  to grow to 64 GiB.
- **Memory is capped per sandbox only.** One sandbox gets at most the host's
  cores as vCPUs and half its memory. Nothing counts across sandboxes, and
  since D34 a sandbox holds its memory for as long as its VM stays up.
- **The VM processes live longer.** On macOS the supervisor and the VM
  process still run unconfined as the user, and since D34 they run for
  minutes between commands instead of for one command.
- **A hard stop loses the last writes.** Since D34 a timeout or the stop
  tool ends only the command, and a shutdown unmounts the disk. Only a VM
  process that has to be killed, after 35 s, or a host that loses power
  leaves the disk mounted, and then what was written in the last seconds
  is gone.

## Side channels

Sandboxes share physical CPUs. On a Linux host, Enclo's defaults leave kernel
same-page merging alone, which means off unless the operator turned it on,
and recommend it stay off. The host's speculative execution mitigations
should be enabled. For workloads that warrant it, the operator can disable
simultaneous multithreading, or pin a project's sandboxes to dedicated cores.
On macOS Enclo changes none of these settings and offers no pinning.

Enclo is designed for a person running their own agents on their own machine,
and for an operator running their own and their team's on a host they own. It
is not designed for mutually hostile strangers paying for neighboring VMs.
That needs the items in the list above, at least.

## What we log for security

- Every connection the daemon refuses on its socket, with the peer's user
  ID. From milestone 3, every token authentication failure, with the token
  prefix and source address.
- Every administrative change: secrets and policies, and from milestone 3
  tokens, roles and quotas.
- Every denied connection and every malformed frame from a guest.
- Every shim that exits unexpectedly, with its last log lines.
- Every deploy, as a manifest on the host of the files, users, groups and
  units it created.

Secret values, token values, key material, exec input, and file contents are
never logged.

Two limits. A login with a deploy key appears in sshd's log, which Enclo
does not write. And a per-user daemon logs to a file under `~/.enclo` that
any process of the user can edit. That log is evidence about code in a
sandbox and none about the user's other processes.

## Reporting vulnerabilities

The repository will carry a `SECURITY.md` with a private reporting address and
a commitment to acknowledge within three days. Fixes ship as patch releases
with an advisory. Because sandboxes pin their shim, every advisory says whether
running sandboxes must be restarted, and whether a deployed host needs
`enclo deploy` run again.
