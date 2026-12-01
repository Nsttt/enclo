# Networking

A sandbox runs code nobody has read. What that code can reach is the most
important thing Enclo decides. This document describes the network path, the
policy model, and the limits of each control.

Two flowcharts draw the egress decision path. One follows
[a TCP connection](#the-checks-on-a-connection) and the other follows
[a DNS query](#dns).

## Path of a packet

A sandbox is two processes from the shim binary, by D28 in the
[decision log](09-decisions.md). The VM process links the VMM library and
does nothing else. The supervisor owns the network stack, the policy engine,
the DNS gateway and the secrets. Wherever this document says the shim does
something to traffic, the supervisor is the process that does it.

The guest has one virtio-net interface. The VMM connects it to a socket
pair. The VM process holds one end for the VMM and the supervisor holds the
other. The supervisor runs a userspace TCP/IP stack built on smoltcp and
acts as the guest's gateway, DNS server, and only neighbor.

No guest packet reaches a host network interface. When the guest opens a TCP
connection, the policy engine first looks at the destination address. If no
rule could ever allow it, the stack answers the SYN with a reset and the guest
sees a refused connection. Otherwise the stack completes the handshake itself,
gives the engine whatever else it needs for a verdict, such as the TLS server
name, and only then opens a real socket from the supervisor to the
destination. Bytes are copied between the two.

Milestone 0 has the roles the other way round. Its `vm` process holds the
stack and the agent link, and its `run` process only starts `vm` and reads its
report. Moving the stack into the supervisor is a rewrite of the shim, and it
is milestone 1 work.

Answering the handshake before dialing has one visible effect. When the real
destination refuses or times out, the guest sees a connection that opened and
was then reset, not a refused one. smoltcp 0.14 can hold back its SYN-ACK,
which would let the supervisor dial first for rules that need nothing but the
address. That is an option for the milestone 1 rewrite, not something built.

Consequences:

- No tap device, no bridge, no iptables rules, and no root.
- The policy engine sees every connection before any byte leaves the host.
- All sandbox traffic leaves the host from supervisor processes. On a Linux
  host with a system daemon the operator can match those processes in a host
  firewall, which gives a second, independent layer. macOS has no such layer.
  See [the host fence](#the-host-fence).
- The VM process needs no IP socket. What that is worth depends on the
  platform. On Linux, from milestone 2, seccomp denies the VM process IP
  sockets, so a guest that takes it over still has to get through the
  supervisor to reach a network. On macOS nothing takes sockets away from the
  VM process unless a Seatbelt profile ships, so there the split contains
  nothing.
- On a laptop, sandbox traffic leaves from the user's own address, on
  whatever network the laptop has joined.
- ICMP is limited to echo, which the supervisor answers or relays as an
  unprivileged ping socket. Raw sockets in the guest reach nothing.

The guest gets an IPv4 address from a private range that exists only inside the
supervisor. IPv6 inside the guest is out of scope for version one.

The stack also dials IPv4 only. It could dial an IPv6 destination on the
guest's behalf when a name resolves to one. It will not until it can classify
IPv6 addresses as it classifies IPv4 ones, on-link global prefixes included.
The classifier in `enclo-net` takes an IPv4 address and nothing else, and a
machine on the local network can hold a global IPv6 address that no list of
private ranges would catch. Until then a name that has only IPv6 addresses
cannot be reached from a sandbox. The roadmap places IPv6 destinations in
milestone 4.

Because the guest's range exists only inside the supervisor, the stack never
dials an address in it, under any policy. The same numbers on the host's side
would be some unrelated machine.

### The checks on a connection

The flowchart follows one TCP connection from the guest's SYN to the
supervisor's dial. Every check runs in the supervisor, and the supervisor
opens no socket to the destination until the last check passes.
[The floor](#the-floor), [the pin table](#dns) and
[the three steps of a domain rule](#how-a-domain-rule-is-enforced) have their
own sections below.

```mermaid
flowchart TD
    guest(["Guest opens a<br/>TCP connection"])
    vm["VM process<br/>the VMM passes the frame on"]
    dest(["Destination"])
    log[("Decision log")]

    subgraph supervisor ["Supervisor process"]
        floor{"Does the floor deny the<br/>address, or is it in the<br/>guest's own range?"}
        policy{"Could any rule ever<br/>allow this address?"}
        reset["Answer the SYN with<br/>a reset. The guest sees<br/>a refused connection"]
        shake["Complete the handshake<br/>with the guest"]
        tls{"Is it TLS under<br/>a domain rule?"}
        sni{"Is the server name<br/>readable and allowed,<br/>and is the address<br/>pinned to it?"}
        inspect{"Is the rule inspected?"}
        mitm["Terminate TLS with a<br/>certificate from the<br/>per-sandbox CA and read<br/>the HTTP request"]
        host{"Does Host or :authority<br/>equal the server name?"}
        deny["Deny and dial nothing"]
        relay["Open a real socket and<br/>copy bytes both ways"]
        verified["Open a verified TLS<br/>connection and replace<br/>secret placeholders in<br/>the request headers"]
        pins[("Pin table")]
    end

    guest -- "SYN on virtio-net" --> vm
    vm -- "socket pair" --> floor
    floor -- "yes" --> reset
    floor -- "no" --> policy
    policy -- "no" --> reset
    policy -- "yes" --> shake
    shake --> tls
    tls -- "no" --> relay
    tls -- "yes" --> sni
    sni -- "no" --> deny
    sni -- "yes" --> inspect
    inspect -- "no" --> relay
    inspect -- "yes" --> mitm
    mitm --> host
    host -- "no" --> deny
    host -- "yes" --> verified
    pins -. "pinned addresses" .-> policy
    pins -. "pinned names" .-> sni
    reset -- "denial record" --> log
    deny -- "denial record" --> log
    relay --> dest
    verified --> dest
```

The flowchart leaves out ICMP echo, the rules for ports 53 and 853 that the
[DNS](#dns) section states, the connection and bandwidth limits, and the
[host fence](#the-host-fence), which works in the host kernel and not in the
supervisor.

### How the link works

The VMM's socket-backed virtio-net speaks the framing passt uses. On a Unix
stream socket, each Ethernet frame is preceded by its length as a big-endian
32-bit number. The supervisor creates a socket pair, keeps one end, and passes
the other to the VM process when it starts it. The VM process hands that end
to the VMM, and the supervisor reads frames from its own. In milestone 0 both
ends sit in one process.

The device is added with no offload features, so the guest computes and checks
its own checksums and never sends a frame over 1514 bytes. The smoltcp
interface runs in any-IP mode. It accepts packets for every destination and
answers ARP for every address, which is how one interface stands in for the
whole internet. smoltcp only accepts a connection on a socket that is already
listening on that address and port, so the supervisor reads each incoming
frame for a TCP SYN and creates the socket just before the stack sees the
packet.

Unix socket buffers default to 8 KiB on macOS. Left alone, every frame is a
context switch. The shim raises them to 4 MiB on both ends before it gives one
to the VMM. The VMM then asks for 16 MiB, which macOS refuses, and carries on
with what the shim set.

Linux never refuses. It accepts any size and gives at most
`net.core.wmem_max` and `net.core.rmem_max`, doubled. With the stock value of
212992 that is 416 KiB, a tenth of what the shim asked for, and only root can
go past it. An operator who wants throughput raises those two settings. The
shim does not, because it runs unprivileged.

### Measured

Milestone 0, from `scripts/m0-bench.py net`. The server runs on the host and
is reached through one of the host's own addresses, so the path is guest,
virtio-net, socket pair, smoltcp, shim, loopback. The macOS machine is an
Apple M4 Max and moved 2 GiB each way. The Linux machine is a Xeon E3-1245 v5
from 2015 with the stock socket buffer limit, and moved 1 GiB each way.

| Path | macOS arm64 | Linux x86-64 |
| --- | --- | --- |
| Host to host, no VM | 13.4 GB/s | 2.1 GB/s |
| Guest download | 1.4 GB/s, 11 Gbit/s | 350 MB/s, 2.8 Gbit/s |
| Guest upload | 1.4 GB/s, 11 Gbit/s | 260 MB/s, 2.0 Gbit/s |

The Linux guest reaches a sixth of the host's own rate on download and an
eighth on upload, against a tenth on macOS. How much of the rest the small
socket buffers cost is not known. That needs a second run with the limits
raised, on a host where changing them is nobody else's problem.

Over the internet, a 395 MB download in the guest ran at 70 MB/s against
92 MB/s for `curl` on the host over the same line. Small HTTPS requests take
the same time in the guest as on the host, about 0.1 s to a site 20 ms away.

That is one connection at a time, with no policy rules, no inspection and no
rate limit in the path. It answers whether the approach is viable. It does not
predict throughput with TLS inspection on.

Every figure above was measured with the stack inside the process that runs
the VM, which is how milestone 0 was built. D28 moved the stack into the
supervisor, so the two ends of the socket pair no longer share a process.

#### The two-process shim, measured again

On 1 December 2026 the same script ran against the two-process shim and,
on the same machines and the same day, against the last commit before the
split (`f07d8b0`), 1 GiB each way. The macOS machine is an Apple M1 Max, not
the M4 Max of the table above. The Linux machine is `enclo-dev`, a Debian 13
VM with 4 vCPUs on the same Xeon E3-1245 v5 under Proxmox, so its guest runs
under KVM inside KVM, and its socket buffer limit is the stock one.

| Path | macOS arm64, one process | macOS arm64, two processes | Linux x86-64 nested, one process | Linux x86-64 nested, two processes |
| --- | --- | --- | --- | --- |
| Host to host, no VM | 8.97 GB/s | 8.14 GB/s | 7.25 and 7.18 GB/s | 7.01, 6.95 and 6.52 GB/s |
| Guest download | 936 MB/s | 926 MB/s | 273 and 267 MB/s | 272, 273 and 279 MB/s |
| Guest upload | 933 MB/s | 939 MB/s | 200 and 83 MB/s | 94, 91 and 124 MB/s |

Moving the stack changed nothing that one run per side can show on macOS.
On the nested Linux host download is the same with either shim. Upload
varies from run to run by more than a factor of two with either shim, from
83 to 200 MB/s, so these runs cannot say whether the split costs anything
there. The bare-metal Linux figures above have not been measured again,
because that machine now runs other VMs.

What milestone 0 leaves out: ICMP echo gets no answer. UDP other than DNS to
the gateway goes nowhere. DNS over TCP is not served. There are no rule lists,
only the choice between `public` and `open`. Under `public`, a connection to a
private or link-local address, the metadata address included, is refused at
the SYN. There is no floor. Under `open` a guest reaches the host's own
addresses, which is how the benchmark above reached its server.

## Policy model

A policy is a named, ordered rule list with a default action. Policies belong
to a project or to the instance. A sandbox names one policy at creation and
cannot change it later.

```yaml
kind: NetworkPolicy
name: agent-default
default: deny
dns:
  upstream: [1.1.1.1, 9.9.9.9]
rules:
  - allow: { domains: ["github.com", "*.githubusercontent.com"], ports: [443] }
  - allow: { domains: ["registry.npmjs.org", "pypi.org", "files.pythonhosted.org"], ports: [443] }
  - allow: { domains: ["api.anthropic.com"], ports: [443], inspect: true }
  - allow: { cidrs: ["10.50.0.15/32"], ports: [5432] }
limits:
  max_connections: 256
  egress_mbit: 100
```

Rules match on destination domain, CIDR, port, and protocol. The first match
decides.

Rule lists arrive in milestone 4, CIDR rules included. Milestones 1 and 2 have
the three built-in policies below and the floor.

Three built-in policies cover most uses.

| Policy | Behavior |
| --- | --- |
| `none` | No network device at all |
| `public` | Any public address. Private, loopback, link-local, carrier-grade NAT, multicast, and cloud metadata ranges are denied. This is the default |
| `open` | Everything the floor allows, including private ranges. It has to be enabled before a sandbox can name it |

### Who can enable open

On a deployed host the operator enables `open`, and per project once projects
exist in milestone 3.

Under a per-user daemon there is no operator, and the config file takes that
part. `open` exists only when the config file enables it. Today that is
`network.open` in `~/.enclo/config.json`, set with
`enclo config set network.open true`, until the TOML file of these documents
exists. No API call enables it, and the MCP server never asks for a policy
other than `public` or `none`. The daemon refuses `open` with
`policy_denied` for a sandbox labelled `made-by: mcp` as well, so a copy of
an `open` sandbox made through the MCP server is refused too.
A policy the API client can widen is a policy a prompt-injected model can
widen.

That protects less than it sounds like. The MCP server's limit is a rule it
keeps for itself. A harness whose own shell tool is not sandboxed can run
`enclo` directly or edit the config file, and a per-user daemon does not stop
it.

The floor still applies under `open`. With the default floor, `open` reaches
private ranges that are routed somewhere else, such as a VPN. It does not
reach the host or the subnets the host is attached to. Reaching a machine on
the same network takes an edit to the floor as well.

On macOS a sandbox that is allowed a local address meets one more control.
The system asks the user before a process reaches the local network, and it
exempts command-line tools run from Terminal or over SSH, with the processes
they start. A daemon whose first client was a desktop harness has no such
ancestor, so its first local dial may raise that prompt or fail. Nobody has
tried it. Under `public` no local address is dialed and the question does not
come up.

### The floor

Above every policy sits a host-level floor from the daemon's config. It lists
ranges no sandbox may reach whatever its policy says. The default floor is the
`host` entry and the metadata range. A project policy can only narrow what the
floor allows. This is the setting an operator uses to say "nothing on this box
ever talks to my storage network".

`host` is not a list written down once. The supervisor computes it at each
dial from the interfaces the machine has at that moment. It covers every
address on those interfaces, widened to every subnet one of them is attached
to directly.

Two machines show why.

- **A laptop** changes networks under a running sandbox. A list made when the
  sandbox booted would describe a network the laptop has left.
- **A rented server** has a public address, so the private ranges `public`
  refuses do not include it. Without the `host` entry, a `public` sandbox
  could connect to the SSH port of the host it runs on. Milestone 2's exit
  test checks this. From a sandbox on the deployed host, a connection to that
  host's own public address is refused.

On a home network the entry adds little, because the addresses there are
private and `public` refuses them anyway. The same holds for a Tailscale
network, whose addresses come from the carrier-grade NAT range. The entry
earns its place where an attached subnet is public address space, which
covers the rented server and its neighbors on the same segment.

What it does not cover:

- Anything the machine reaches only through its default gateway. A company
  range in public address space that a VPN routes looks like the internet to
  the stack. Someone who knows about such a range adds it to the floor by
  hand.
- IPv6. The stack dials IPv4 only, so the entry is computed for IPv4 only.
- A supervisor that has been taken over. The floor is code in the supervisor
  and holds while that code does. [The host fence](#the-host-fence) is the
  control behind it, on the machines that can have one.

None of this exists in milestone 0. Its `public` mode refuses a fixed list of
ranges and computes nothing from the host. What reading the interface list on
every dial costs is not measured.

## DNS

The supervisor is the guest's resolver. Port 53 to anywhere else is denied, as
is DNS over TLS on 853.

Milestone 0 forwards each query as it is to the first configured upstream and
falls back to the next on a timeout or an error. It answers only queries sent
to its own address. The interface accepts packets for every address, so a
query aimed at any other resolver arrives too, and is dropped. None of the
four steps below exists yet, and neither does the fallback after them.

For each query the gateway:

1. Checks the name against the policy. A name no rule allows gets `NXDOMAIN`,
   and the denial is logged.
2. Resolves through the configured upstream servers and not through the
   host's own resolver, so sandboxes cannot see split-horizon internal names
   by accident. A per-user daemon has one exception, described
   [below](#when-the-upstreams-cannot-be-reached).
3. Drops answers that point into ranges the floor or the policy denies. This
   stops DNS rebinding, where a public name resolves to a private address.
4. Records the name, the addresses, and the time to live in a pin table.

Step 3 is milestone 1 work. Steps 1 and 4 come with domain rules in
milestone 4.

The flowchart draws the rule about port 53 and then the four steps in order.
The dotted path is the fallback that the next section describes.

```mermaid
flowchart TD
    guest(["Guest sends a DNS<br/>query on port 53"])
    upstream(["Configured upstream<br/>resolvers"])
    system(["System resolvers"])

    subgraph supervisor ["DNS gateway in the supervisor process"]
        addr{"Is it addressed<br/>to the gateway?"}
        name{"Does the policy<br/>allow the name?"}
        refused["Denied"]
        nx["Answer NXDOMAIN<br/>and log the denial"]
        ask["Forward the query"]
        range{"Does the answer point<br/>into a range the floor<br/>or the policy denies?"}
        drop["Drop the answer"]
        record["Record the name,<br/>the addresses and<br/>the time to live"]
        pins[("Pin table")]
        reply["Answer the guest"]
    end

    guest --> addr
    addr -- "no" --> refused
    addr -- "yes" --> name
    name -- "no" --> nx
    name -- "yes" --> ask
    ask -- "query" --> upstream
    ask -. "none answers,<br/>per-user daemon only" .-> system
    upstream -- "answer" --> range
    system -. "answer" .-> range
    range -- "yes" --> drop
    range -- "no" --> record
    record --> pins
    record --> reply
```

The flowchart leaves out DNS over TLS on port 853, which is denied. The pin
table it fills is the one that
[the checks on a connection](#the-checks-on-a-connection) read from.

### When the upstreams cannot be reached

The default upstreams are fixed public resolvers. A network that blocks DNS to
outside resolvers would leave every sandbox on it unable to resolve a name.
`enclo setup` would fail its own check there, with nothing the user could fix.

So a per-user daemon has a fallback. When none of the configured upstreams
answers, the gateway resolves through the system's resolvers. Step 3 still
applies to what they return. An answer that points into a range the floor or
the policy denies is dropped, whichever resolver gave it. `enclo doctor` says
which resolver is in use.

The fallback gives two things up. The local network's resolver sees the names
a sandbox asks for. And a split-horizon name that resolves to a public
address becomes visible to the sandbox. One that resolves to a private address
is still dropped.

A laptop changes networks, so the gateway cannot choose once at boot. How long
it stays on the fallback before it tries the configured upstreams again is not
decided.

A system daemon on a deployed host resolves only through the upstreams in its
config file, which its operator chose. Whether it should get the same fallback
is open.

One kind of network stays uncovered. Where traffic leaves only through a
proxy, a sandbox reaches nothing, because the stack does not use one.

## How a domain rule is enforced

A domain allow-list is only as strong as the binding between a name and a
connection. Enclo enforces it in up to three steps, and each step closes a
specific hole.

**Step one, address pinning.** A connection to an address is allowed under a
domain rule only if the gateway recently returned that address for an allowed
name. Connecting to a hard-coded IP fails. This stops code that skips DNS.

**Step two, SNI check.** For TLS on an allowed port, the shim reads the
ClientHello before it dials out. The server name must be an allowed domain, and
the destination address must be pinned to that same name. This stops a sandbox
from reaching `evil.example` because it happens to share an address with an
allowed name on a CDN.

**Step three, inspection.** With `inspect: true` on a rule, the shim terminates
TLS using a certificate from a per-sandbox CA, reads the HTTP request, and
requires the `Host` header or `:authority` to equal the server name. Then it
opens its own verified TLS connection upstream.

Step three exists because of domain fronting. A client can open TLS with an
allowed server name and then send an HTTP request naming a different host. Many
shared edges will route that request to the other host. Without inspection the
policy engine never sees the second name. If you allow one hostname on a large
CDN and do not inspect it, you have in practice allowed every tenant of that
CDN that accepts the mismatch.

So the rule for operators is short. Use plain domain rules for convenience and
low-stakes isolation. Turn on inspection for any rule where exfiltration to a
co-hosted site matters, and for every rule that carries a secret.

What inspection costs:

- The guest must trust the sandbox CA. The agent installs it into the system
  store. Software with pinned certificates or its own trust bundle will fail and
  needs the rule left uninspected.
- HTTP/2 and HTTP/1.1 are supported. Other protocols over TLS pass only on
  uninspected rules.
- Encrypted ClientHello hides the server name. Under a domain rule a connection
  with no readable server name is denied.

## Secrets

Agents print environment variables, write them to files, and send them to
whatever URL a prompt injection suggests. So the real value of a secret never
enters the guest.

A sandbox spec binds a secret to an environment variable and to a set of hosts.

```yaml
secrets:
  - name: anthropic-key
    env: ANTHROPIC_API_KEY
    hosts: ["api.anthropic.com"]
```

The guest sees a placeholder such as `enclo-secret-7f3a...`. The rule for each
bound host is inspected automatically. When the shim proxies a request to one
of those hosts, it replaces the placeholder with the real value in request
headers. A request to any other host carries the placeholder, which is useless.

The real value lives in the daemon's encrypted store and in the memory of the
supervisors that need it. It is never written to the sandbox directory, and
the VM process is never given it.

That last part protects the value on Linux, where Landlock and seccomp also
keep the VM process away from the files and the memory that hold it. On macOS
without a Seatbelt profile it protects nothing. A guest that escapes there
runs as the user and can read what the user can, the daemon's key file
included.

Brokering arrives in milestone 4, with inspection.

Limits, stated plainly:

- Substitution covers headers. A secret that must appear in a request body or a
  query string is not supported in version one.
- A compromised sandbox can still use the secret against its allowed host for
  as long as the sandbox lives. Brokering prevents theft of the value. It does
  not prevent misuse of the access.
- If the allowed host itself echoes credentials back, the guest can read them.

## Inbound

Nothing reaches a sandbox unless a port is published.

Publishing maps a guest TCP port to one of two things. The usual one is an HTTP
route on the daemon, `https://<port>-<sandbox-id>.<base-domain>`, which requires
the project token or a signed, expiring preview URL. The other is a raw TCP
port on the host from an operator-defined range, for protocols that are not
HTTP.

Publishing is off in the default project settings. A sandbox that can listen on
your LAN is a different risk from one that can only dial out.

Publishing arrives in milestone 4, after tokens. Both forms need the daemon to
listen on TCP. A per-user daemon opens no TCP port, and how publishing fits
one is not designed.

## Limits and accounting

Each sandbox has a cap on concurrent connections, a bandwidth limit, and
optionally a byte budget for its lifetime. The supervisor counts bytes per
destination and exports them. The budget exists because the cheapest way to
notice exfiltration is a sandbox that uploaded forty gigabytes.

These arrive in milestone 4. Until then a sandbox under `public` can send as
much as the line carries, and on a laptop that traffic comes from the user's
own address.

## The decision log

Every denied connection produces a record with the sandbox, destination, port,
server name if any, the rule or floor entry that denied it, and the reason.
Allowed connections are counted and optionally logged.

`enclo net log <sandbox>` tails it. When an agent reports that `pip install`
hangs, this is where the operator finds that `files.pythonhosted.org` was not
on the list. A policy system nobody can debug gets switched to `open`, so the
log is a security feature.

The log and the command arrive in milestone 4, with the rule lists.

## The host fence

The policy engine and the floor are code in the supervisor, and code has
bugs. The supervisor parses every frame the guest sends. A guest that takes
the supervisor over through that parser has whatever network access the
process has. So does a guest that escapes the VM, wherever the VM process can
open sockets of its own.

The fence is a second control in the host kernel that does not depend on Enclo
being correct. It exists on one kind of host.

| Where sandboxes run | Fence |
| --- | --- |
| A deployed Linux host, under the system daemon | Optional. Applied with root, once |
| Linux, under a per-user daemon | None. There is no cgroup to match |
| macOS | None. There are no cgroups and no nftables |

### On a deployed Linux host

Both processes of every sandbox run in a cgroup under one parent.
`enclo host fence` prints, and with root applies, an nftables rule set that
matches sockets from that cgroup and rejects connections to private ranges and
to the host's own addresses. It mirrors the floor. It lives in a table of its
own and changes no rule in any other table.

`enclo deploy --fence` applies it during a deploy, while root is in hand. A
deploy without that option leaves the host's firewall alone. The fence stays
optional because a default that edits firewall state beside Docker, ufw or a
provider's agent can break a host's networking.

Without the fence, a supervisor that has been taken over reaches whatever the
host can. `enclo doctor` reports its absence.

A rule set applied once can go stale in two ways. The floor's `host` entry
follows the interfaces, and a fixed rule set does not. And the rule may stop
matching when the service's cgroup is created again, which is not verified
either way. So doctor checks the fence with a live connection that must be
refused. A comparison of rule text would miss both. The rules also have to be
applied again when the service starts, and the daemon is not root, so what
applies them is not designed yet.

Not tested yet: that the cgroup match works on outgoing connections, and that
the table coexists with Docker's and ufw's rules. Both are milestone 2 work,
with the fence.

Sandboxes that legitimately need a private address, such as the Postgres
example above, need a matching exception in the fence. The command generates it
from the instance policies.

### Where there is no fence

A per-user daemon on Linux has no cgroup of its own to put sandboxes in, so
nothing identifies their sockets to a firewall. Seccomp there denies the VM
process IP sockets. A guest that escapes the VM then holds no socket, and the
supervisor's frame parser is the remaining way to a network. A supervisor
that is taken over reaches whatever the user can.

macOS has neither cgroups nor nftables, and Enclo applies no system call
filter there. If a Seatbelt profile ships for the VM process, that profile is
what keeps an escaped guest from opening sockets. Milestone 1 starts with a
spike that tries one. Its first run passed on one Mac, and the
[security document](07-security.md#the-first-run-of-the-seatbelt-spike) says
what that run shows. Until a profile ships, a guest that escapes on macOS has
the user's network access, private networks included.

`enclo doctor` states this as a fact about the platform. It is not a warning,
because the user can do nothing about it.
