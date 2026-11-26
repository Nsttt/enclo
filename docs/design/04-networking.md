# Networking

A sandbox runs code nobody has read. What that code can reach is the most
important thing Enclo decides. This document describes the network path, the
policy model, and the limits of each control.

Diagram: [egress decision path](README.md#diagrams).

## Path of a packet

The guest has one virtio-net interface. libkrun connects it to a socket pair
whose other end the shim holds. The shim runs a userspace TCP/IP stack built on
smoltcp and acts as the guest's gateway, DNS server, and only neighbor.

No guest packet reaches a host network interface. When the guest opens a TCP
connection, the policy engine first looks at the destination address. If no
rule could ever allow it, the stack answers the SYN with a reset and the guest
sees a refused connection. Otherwise the stack completes the handshake itself,
gives the engine whatever else it needs for a verdict, such as the TLS server
name, and only then opens a real socket from the shim process to the
destination. Bytes are copied between the two.

Answering the handshake before dialing has one visible effect. When the real
destination refuses or times out, the guest sees a connection that opened and
was then reset, not a refused one. smoltcp 0.14 can hold back its SYN-ACK,
which would let the shim dial first for rules that need nothing but the
address. That is an option for milestone 1, not something built.

Consequences:

- No tap device, no bridge, no iptables rules, and no root.
- The policy engine sees every connection before any byte leaves the host.
- All sandbox traffic leaves the host from shim processes. The operator can
  match those processes in a host firewall, which gives a second, independent
  layer. See [the host fence](#the-host-fence).
- ICMP is limited to echo, which the shim answers or relays as an unprivileged
  ping socket. Raw sockets in the guest reach nothing.

The guest gets an IPv4 address from a private range that exists only inside the
shim. IPv6 inside the guest is out of scope for version one. The shim can still
dial IPv6 destinations on the guest's behalf when a name resolves to them.
Because that range exists only inside the shim, the stack never dials an
address in it, under any policy. The same numbers on the host's side would be
some unrelated machine.

### How the link works

libkrun's socket-backed virtio-net speaks the framing passt uses. On a Unix
stream socket, each Ethernet frame is preceded by its length as a big-endian
32-bit number. The shim creates a socket pair, hands one end to libkrun, and
reads frames from the other.

The device is added with no offload features, so the guest computes and checks
its own checksums and never sends a frame over 1514 bytes. The smoltcp
interface runs in any-IP mode. It accepts packets for every destination and
answers ARP for every address, which is how one interface stands in for the
whole internet. smoltcp only accepts a connection on a socket that is already
listening on that address and port, so the shim reads each incoming frame for a
TCP SYN and creates the socket just before the stack sees the packet.

Unix socket buffers default to 8 KiB on macOS. Left alone, every frame is a
context switch. The shim raises them to 4 MiB on both ends before it gives one
to libkrun. libkrun then asks for 16 MiB, which macOS refuses, and carries on
with what the shim set.

### Measured

Milestone 0, macOS arm64 on an Apple M4 Max, from `scripts/m0-bench.py net`.
The server runs on the host and is reached through the host's own address, so
the path is guest, virtio-net, socket pair, smoltcp, shim, loopback.

| Path | Rate |
| --- | --- |
| Host to host, no VM | 13.4 GB/s |
| Guest download, 2 GiB | 1.4 GB/s, 11 Gbit/s |
| Guest upload, 2 GiB | 1.4 GB/s, 11 Gbit/s |

Over the internet, a 395 MB download in the guest ran at 70 MB/s against
92 MB/s for `curl` on the host over the same line. Small HTTPS requests take
the same time in the guest as on the host, about 0.1 s to a site 20 ms away.

That is one connection at a time, with no policy rules, no inspection and no
rate limit in the path. It answers whether the approach is viable. It does not
predict throughput with TLS inspection on.

What milestone 0 leaves out: ICMP echo gets no answer. UDP other than DNS to
the gateway goes nowhere. DNS over TCP is not served. There are no rule lists,
only the choice between `public` and `open`. Under `public`, a connection to a
private or link-local address, the metadata address included, is refused at
the SYN.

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

Three built-in policies cover most uses.

| Policy | Behavior |
| --- | --- |
| `none` | No network device at all |
| `public` | Any public address. Private, loopback, link-local, carrier-grade NAT, multicast, and cloud metadata ranges are denied. This is the default |
| `open` | Everything, including private ranges. The operator must enable it per project |

### The floor

Above every policy sits a host-level floor from `enclod`'s config. It lists
ranges no sandbox may reach whatever its policy says. The default floor is the
host's own addresses and the metadata range. A project policy can only narrow
what the floor allows. This is the setting an operator uses to say "nothing on
this box ever talks to my storage network".

## DNS

The shim is the guest's resolver. Port 53 to anywhere else is denied, as is
DNS over TLS on 853.

Milestone 0 forwards each query as it is to the first configured upstream and
falls back to the next on a timeout or an error. It answers only queries sent
to its own address. The interface accepts packets for every address, so a
query aimed at any other resolver arrives too, and is dropped. None of the
four steps below exists yet.

For each query the gateway:

1. Checks the name against the policy. A name no rule allows gets `NXDOMAIN`,
   and the denial is logged.
2. Resolves through the configured upstream servers, never through the host's
   own resolver, so sandboxes cannot see split-horizon internal names by
   accident.
3. Drops answers that point into ranges the floor or the policy denies. This
   stops DNS rebinding, where a public name resolves to a private address.
4. Records the name, the addresses, and the time to live in a pin table.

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
shims that need it. It is never written to the sandbox directory.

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

## Limits and accounting

Each sandbox has a cap on concurrent connections, a bandwidth limit, and
optionally a byte budget for its lifetime. The shim counts bytes per
destination and exports them. The budget exists because the cheapest way to
notice exfiltration is a sandbox that uploaded forty gigabytes.

## The decision log

Every denied connection produces a record with the sandbox, destination, port,
server name if any, the rule or floor entry that denied it, and the reason.
Allowed connections are counted and optionally logged.

`enclo net log <sandbox>` tails it. When an agent reports that `pip install`
hangs, this is where the operator finds that `files.pythonhosted.org` was not
on the list. A policy system nobody can debug gets switched to `open`, so the
log is a security feature.

## The host fence

The policy engine is code in the shim, and code has bugs. A VMM escape would
also land the attacker in the shim process with whatever network access that
process has.

Every shim runs in a cgroup under one parent. `enclo host fence` prints, and
with root applies, an nftables rule set that matches sockets from that cgroup
and rejects connections to private ranges. It mirrors the floor. This runs in
the host kernel and does not depend on Enclo being correct.

The fence is optional because it needs root once. `enclo doctor` warns when it
is absent.

Sandboxes that legitimately need a private address, such as the Postgres
example above, need a matching exception in the fence. The command generates it
from the instance policies.
