# Storage

Enclo stores four kinds of thing on disk: image layers, root images, sandbox
disks, and volumes. This document says how each is built, shared, and deleted.

The diagram follows those files from a registry or the release to the block
devices a guest sees. Dashed arrows are snapshots and volumes, which arrive
later than the rest, in milestone 5.

```mermaid
flowchart TD
    registry["OCI registry<br/>manifest, config<br/>and layer blobs"]
    blobs["blobs/<br/>addressed by sha256"]
    images["images/<br/>one EROFS root image<br/>per manifest digest"]
    rel_wolfi["Release<br/>Wolfi root image, EROFS"]
    rel_system["Release<br/>system image, EROFS"]
    rel_template["Release<br/>disk template,<br/>compressed ext4"]
    templates["templates/<br/>pre-formatted<br/>empty ext4 disk"]
    upper["sandboxes/<br/>one writable upper.ext4<br/>per sandbox"]
    volumes["volumes/<br/>named ext4 disks"]
    snapshots["snapshots/<br/>frozen clones<br/>of a writable disk"]

    subgraph guest_devices ["Guest"]
        vda["vda, read-only<br/>system image, the agent<br/>runs from it as PID 1"]
        vdb["vdb, read-only<br/>root image"]
        vdc["vdc, read-write<br/>private to the sandbox"]
        workload_root["Workload root<br/>overlayfs"]
        extra["Further block devices<br/>mounted where<br/>the spec says"]
    end

    registry -->|"resolve the tag, pull,<br/>verify each digest"| blobs
    blobs -->|"flatten with mkfs.erofs,<br/>publish by rename"| images
    images -->|"shared by every sandbox<br/>of the image"| vdb
    rel_wolfi -->|"the default root image,<br/>and doctor's"| vdb
    rel_system -->|"pinned when the sandbox<br/>is created"| vda
    rel_template -->|"unpack on first need"| templates
    templates -->|"clone on create, no mkfs"| upper
    upper -->|"attached as"| vdc
    vda -->|"the agent chroots each<br/>command into it"| workload_root
    vdb -->|"lower layer"| workload_root
    vdc -->|"upper and work directories"| workload_root
    volumes -.->|"one writer at a time"| extra
    upper -..->|"freeze, clone, thaw"| snapshots
    snapshots -.->|"clone as the writable disk<br/>of a new sandbox"| upper
```

The boxes whose names end in a slash are directories from the
[layout](#layout) below. The diagram leaves out `state.db` and `tmp/`, the
directory where a pull or a build sits until it finishes. It also leaves out
the garbage collector and host mounts.

## Layout

Everything a daemon stores lives under one data directory. Which directory
depends on who runs the daemon.

| Daemon | Data directory |
| --- | --- |
| Per user, started on demand. This is the default | `~/.enclo/data` |
| System service on a deployed host | `/var/lib/enclo` |

The layout below it is the same in both.

```
<data directory>/
  state.db                     SQLite
  blobs/sha256/ab/abcd...      OCI layer and config blobs, content addressed
  images/sha256-<digest>.erofs one root image per image manifest
  images/sha256-<digest>.json  its references, config and blobs, as built
  refs/<arch>/<reference>      the digest a tag last resolved to
  templates/upper-<size>.ext4  the pre-formatted empty disk, from the release
  sandboxes/<id>/              one directory per sandbox
  volumes/<id>.ext4
  snapshots/<id>.ext4
  tmp/                         in-progress pulls and builds
```

Three files a sandbox depends on are not made in this tree. A release is
self-contained, by D29 in the [decision log](09-decisions.md), and it carries
them. A daemon reads them from the release it runs from.

- The system image that holds the agent. A sandbox pins the system image of
  the release it was created with, next to its shim.
- The [Wolfi root image](#the-bundled-wolfi-image) that a new sandbox boots
  unless it names another image, and that doctor boots.
- The disk template, which ships compressed. The daemon unpacks it into
  `templates/` the first time it needs it, so that a clone stays on the
  filesystem the sandbox directories are on.

Where the release sits depends on the install. On a deployed host it is the
versioned directory `enclo deploy` installed. The install script of milestone
2 unpacks the whole release to `~/.enclo/dist/<version>/`. On macOS the
release installs through Homebrew. There the daemon copies the files a
sandbox pins, which are the shim, both libraries and the system image, to
`~/.enclo/dist/<version>/` on first use, so a later `brew upgrade` cannot
remove a file that a running sandbox pinned. The disk template is read from
Homebrew's copy. The root image is not part of the release since D41: the
release pins it, and the daemon downloads it to `~/.enclo/data/rootfs/`,
named by its checksum, the first time a sandbox needs it, where every later
version that pins the same image finds it. A sandbox boots the root image
of the release that runs it, not of the one that made it, which is why
sandboxes made on the Alpine image stop working when the root image becomes
Wolfi (D40). The template is unpacked into the data directory, and doctor's test
sandbox ends with the check. [Operations](06-operations.md#install) has the
install paths.

On a deployed host the operator can put `blobs`, `images`, and `sandboxes` on
different filesystems through config. The only hard requirement is that each
path supports sparse files. Reflink support on XFS or Btrfs makes clones free
and is detected at start. APFS clones too, and it is where milestone 0
measured one.

### Sizes on a laptop

A system daemon takes its image store limit and its reserved free space from
the config file, and the defaults there are sized for a server. A per-user
daemon shares one disk with everything else its user owns, so it derives
smaller values of its own from that disk when it starts, and `enclo doctor`
prints the values in use. The shares are not chosen.

## From OCI image to root image

A sandbox boots from a single read-only EROFS file. The image manager builds it
once per image manifest digest.

1. **Resolve.** Turn `python:3.12` into a manifest digest for the guest's
   architecture. Tags resolve at create time unless the spec pins a digest.
2. **Pull.** Download the config and layer blobs into `blobs/`, verify each
   digest, and skip blobs already present.
3. **Flatten.** Apply the layers in order, honoring whiteouts, and write the
   result into one EROFS image with LZ4 compression.
4. **Publish.** Rename the finished file into `images/` and record it.

A guest has the architecture of its host. On an Apple Silicon Mac that is
arm64, and on the Linux hosts `enclo deploy` installs to it is x86-64. An
image with no manifest for that architecture fails at the resolve step. So one
tag can be two different root images in two contexts, and an image that runs
locally may not exist for a deployed host.

The flatten step is enclo's own, in front of `mkfs.erofs` in tar mode, by
D37 in the [decision log](09-decisions.md): one pass over the layers' headers
decides what is left at each path once whiteouts and opaque directories are
applied, and a second copies those members, record for record, into one tar
stream that `mkfs.erofs` reads from a pipe, with no root and no loop device.
POSIX ACLs are dropped on the way, and a hard link whose target a later
layer replaced becomes a copy. A file lock makes concurrent pulls of one
digest build it once. Until a release carries its own `mkfs.erofs`, a pull
uses the host's, from erofs-utils. Ownership, modes, and extended
attributes come from the tar headers. Every release carries a pinned
`mkfs.erofs`, so the result does not depend on what the host has installed. A
Rust writer can replace it later behind the same interface.

Milestone 0 builds its root image this way from the Alpine minirootfs tarball,
as an unprivileged user on macOS, with `erofs-utils` 1.9. That is one layer
with no whiteouts, so it shows the mode works and says nothing yet about layer
quirks.

### What tar mode has not been shown to handle

Whether tar mode is good enough for real layers, or a flattening step of our
own has to sit in front of it, is one of the
[open questions](08-roadmap.md#open-questions) in the roadmap. It is a risk on
the path of the second command a user types. `enclo setup` pulls and flattens
the default image, and if that build fails, an error is the first thing a new
user gets from Enclo.

So milestone 1 answers the question before the daemon work starts, against
the exact image that becomes the default. Which image that is has not been
chosen. The cases to cover:

- More than one layer, with whiteouts and opaque directories.
- Hard links, within a layer and across layers.
- Extended attributes and POSIX ACLs.
- Layers compressed with zstd. Milestone 0 read one gzip tarball.

The check covers the arm64 manifest, which a Mac boots, and the x86-64 one,
which milestone 2 boots. A Mac cannot boot an x86-64 guest, so the x86-64
result has to be confirmed in a guest before milestone 2 ships, because of
the ACL gap described [below](#what-the-guest-kernel-supports).

### The first pull

Pulls and builds for the same digest are deduplicated. Ten create calls for an
uncached image trigger one pull and wait on it.

A first pull can still take longer than a harness waits. Codex CLI ends a tool
call after 60 seconds by default. `enclo setup` therefore pulls and builds the
default image before any harness asks for it, and `enclo deploy` does the same
on the host it installs to.

### The bundled Wolfi image

Each release has one root image that is not an OCI pull, and it is the
default: a sandbox that names no image boots it. It is
[Wolfi](https://wolfi.dev), built with apko from the packages
`guest/wolfi.yaml` lists at the versions `guest/wolfi.lock` pins, with the
tools `guest/extras.lock` pins and enclo's own files from `guest/rootfs` on
top, then packed into EROFS with the settings below. With the languages,
Docker and coding agents it holds since D41 it is about 4 GB, so the
release pins it by SHA-256 instead of carrying it, and the daemon downloads
it, 2.8 GB compressed with zstd, the first time a sandbox or doctor needs
it. Until D40 this image was the Alpine minirootfs, 5.5 MB, and until D41
the Wolfi one was 57 MiB and part of the release.

`enclo doctor` boots it for its test sandbox, and so do the smoke tests at the
end of `enclo setup` and `enclo deploy`. The system image holds the agent and
nothing a command could run in, so without a root image those checks could
boot nothing until a registry pull had worked. With this image they need no
registry, only the one download of the image from where the release
published it, and they do not wait on the flattening question above.

Being the default also means a harness's first sandbox needs no registry
pull, and since `enclo setup` runs doctor's checks, which download the
image, the first tool call does not wait on it either. The pull that
[The first pull](#the-first-pull) plans for the default image is not
needed. Any other image still comes from an OCI pull.
[Building from source](../building.md#the-sandbox-image) says how to change
what it holds.

### Build settings

Two settings are fixed for every image we build.

- **Block size 4096.** `mkfs.erofs` defaults to the page size of the machine
  it runs on. On Apple Silicon that is 16 KiB. The guest kernel uses 4 KiB
  pages on both architectures and cannot mount a block larger than a page, so
  an image built with the default on a Mac fails at boot with
  `Invalid argument`. Pinning the block size also means an image built on one
  host boots on any other.
- **LZ4 or LZ4HC.** See the next section.

### What the guest kernel supports

The stock kernel in the guest kernel library, at 5.5.0 and 5.6.4, is Linux
6.12, and at 6.0.0, which enclo uses since D42, Linux 7.3.6, built from the
same configuration. Each has EROFS, overlayfs and ext4 built in, so Enclo
does not need its own kernel build. This was read from `/proc/filesystems` in running arm64
and x86-64 guests. Both also listed XFS, Btrfs and virtio-fs.

The two kernels are not the same build. The x86-64 one has no squashfs, and
its config leaves out `CONFIG_EXT4_FS_POSIX_ACL`. The writable layer is ext4,
so on x86-64 a workload cannot set a POSIX ACL, and overlayfs will refuse to
copy up a file from the image that carries one. Nothing in milestone 0 trips
on this, since Alpine ships no ACLs. The image builder has to either drop
ACLs when it flattens layers or say that they are unsupported. It arrives in
milestone 1, where every guest is arm64, and the choice has to be made before
x86-64 guests ship in milestone 2.

Its EROFS has compression support for LZ4 only. The config leaves out
DEFLATE, LZMA and Zstandard, so an image compressed with any of those will
build and then fail to read in the guest.

### Why a flat EROFS image

We considered three ways to give a guest its root filesystem.

| Option | For | Against |
| --- | --- | --- |
| virtio-fs over an unpacked directory | No build step. Host can read files directly | The VMM does not confine virtio-fs to the shared directory. Slow metadata. Unpacking needs root or user namespace mapping for file ownership |
| One qcow2 or ext4 disk per sandbox, copied from a base | Simple guest. Real block device | Copy cost without reflink. Nothing shared in the page cache |
| Read-only EROFS base plus a small writable disk, overlaid in the guest | Base shared by every sandbox, including page cache. Create cost independent of image size. No host filesystem requirement | Needs EROFS and overlayfs in the guest kernel |

The third wins. A 2 GB image costs 2 GB once, whether one sandbox uses it or
fifty. The dependency on guest kernel features is real, and
[milestone 0](08-roadmap.md) checked it. The stock guest kernel has what
this needs.

## Sandbox disks

Each sandbox gets `upper.ext4`, a sparse file with a fixed virtual size. The
daemon clones it from a pre-formatted template of that size, so no `mkfs` runs
on the create path. On a filesystem that can clone, the clone is a metadata
operation. Elsewhere it is a sparse copy, and the template's real size is
small. The one measured below occupies 17 MB.

The agent mounts it and uses two directories on it, one for the overlay upper
layer and one for overlay work files.

When a sandbox is removed, its directory is deleted. Nothing else references
it.

### One size for now

Milestones 1 and 2 have one writable-disk size, the size of the template in
the release. A create request that names another size is refused, and the
error says which size exists. Nothing is rounded or quietly replaced. The
size itself is not chosen. Milestone 0 built and measured a 1 GiB template.
The [interim command](08-roadmap.md#the-interim-command) uses a 64 GiB
sparse one with a 64 MiB journal, D34, and sandboxes made earlier keep the
8 GiB disk they have.

The reason is what a release contains. It ships one template and no `mke2fs`,
and a stock Mac has no `mke2fs` to fall back on. The system image has no
`resize2fs` either, so the agent cannot grow a disk after the clone. More
sizes would take a template per size in the release, a bundled `mke2fs`, or an
agent that grows the mounted filesystem through the kernel. Which of those,
and when, is not decided.

The file is sparse, so the size is a ceiling on what one sandbox can write and
costs nothing until it is used. Under a per-user daemon it is the only ceiling
on a sandbox's disk. No project quota sits on `~/.enclo/data`.

### What milestone 0 measured

In milestone 0 a 1 GiB template occupied 17 MB on disk after `mke2fs` with
lazy inode table and journal initialization, and cloning it on APFS took
2.7 ms. The template has to be made with `root_owner=0:0`. Otherwise the
root directory of the filesystem belongs to whoever ran `mke2fs`, and that
user ID means nothing in the guest. After a run that ends with the agent's
power-off handshake, `e2fsck` finds nothing to repair.

## Volumes

A volume is a named ext4 disk image that outlives sandboxes. It attaches as an
extra block device and mounts at the path the spec gives. Volumes arrive in
milestone 5, with snapshots and the garbage collector.

An x86-64 guest can take two of them. The VMM gives every virtio device its
own interrupt line, and on x86-64 it has eleven, where arm64 has 128. A
sandbox with a network already uses nine: the balloon, the random number
source, the console, the VMM's boot filesystem, three disks, vsock and the
network device. Going by the source of the VMM's 1.19.8 release, a twelfth
device fails the boot. We have not tried it. So volumes and host mounts
together are limited to two per sandbox on x86-64, or three without a
network, and admission has to count them and refuse the spec with a clear
error.

- One writer at a time. The daemon records the attachment and refuses a second
  read-write attach. Read-only attaches can share.
- A volume belongs to a project and counts against its disk quota.
- Resize grows the file and runs `resize2fs` in the guest on next attach. The
  system image does not carry `resize2fs` today.

Volumes are how a workspace survives a sandbox. A harness creates a volume per
task, attaches it to a fresh sandbox for each step, and keeps the files.

### Host mounts

Milestones 1 and 2 have no host mounts. D31 in the
[decision log](09-decisions.md) records that. Files go in and out of a sandbox
as tar through the files API, which works the same against a local daemon and
a deployed host.

Someone who runs sandboxes on their own machine will expect the project
directory to appear inside. It does not, for three reasons.

- A mount cannot follow a sandbox to a deployed host, so one harness would
  behave differently in two contexts.
- The VMM does not confine virtio-fs to the shared directory.
- On macOS nothing like Landlock stands behind it.

The design for later is an opt-in mount on a Linux host. An operator there
sometimes wants a host directory inside a sandbox, for example a read-only
package cache. It uses virtio-fs and is off by default. The host config lists
the paths that may be mounted and whether writes are allowed. No client can
mount anything outside that list. The [security document](07-security.md)
explains why this feature weakens the boundary and how Landlock on the process
that runs the VM contains the damage. The roadmap lists it for milestone 5,
with volumes.

## Snapshots

Version one has disk snapshots only.

A snapshot captures the writable disk of a sandbox. The daemon asks the agent
to freeze the filesystem, clones `upper.ext4` into `snapshots/`, and thaws. A
snapshot records the root image digest it sits on. Creating a sandbox from a
snapshot uses that root image and a clone of the snapshot as its writable disk.

This gives you "install dependencies once, start fifty sandboxes from the
result". It does not give you running processes. A sandbox started from a
snapshot boots fresh.

A template is a snapshot with a name and a default spec. It is the thing most
harnesses will create sandboxes from.

Memory snapshots and live fork need support that the VMM's 1.19 release
does not have. They are out of scope until upstream provides them.

## Garbage collection

Disk fills quietly, so the daemon collects on a schedule and reports what it
did.

The collector arrives in milestone 5. Until then time to live still removes
sandboxes, and nothing removes an image. Under a per-user daemon that means
`~/.enclo/data` grows with every image pulled, on the disk the user keeps
everything else on. Milestone 1 has `enclo image ls` and `enclo image rm` so
the user can see what is there and delete it by hand.

| Object | Kept while | Removed when |
| --- | --- | --- |
| Layer blob | Any image references it | Unreferenced for longer than the grace period |
| Root image | A sandbox, snapshot, or template uses it, or it was used recently | Unused past the image retention period, oldest first when the store exceeds its size limit |
| A release's shim, libraries and system image | A sandbox pins that version | No sandbox uses it and it is not the current version |
| Sandbox directory | The row is not `removed` | Removal. Orphan directories with no row are removed on reconcile |
| Stopped sandbox | Retention period after stop | Expiry, unless marked persistent |
| Snapshot, volume | Until deleted | Explicit delete, or project deletion |
| `tmp/` | A pull or build is in flight | Daemon start, and when the task ends |

The collector takes a database lock per object and re-checks references inside
the transaction before deleting. An image that becomes referenced between scan
and delete survives.

`enclo storage df` prints usage by kind and by project. The same numbers are
exported as metrics.

## Failure cases

- **Disk full during a pull.** The partial blob stays in `tmp/` and is deleted.
  The create call fails with `insufficient_storage`.
- **The registry refuses the pull.** Docker Hub allows an unauthenticated
  client 100 pulls per six hours per IPv4 address, and an office or a VPN
  is one address for everyone behind it. The create call fails with the
  registry's answer. Doctor's own sandbox still boots, because it uses the
  bundled image.
- **Disk full while a sandbox runs.** The guest sees write errors on its own
  disk. Other sandboxes are affected only if the host filesystem itself is
  full. A reserved-space setting makes the daemon refuse new sandboxes before
  that point. It does not stop a running sandbox from writing up to its disk
  size. Under a per-user daemon the host filesystem is the user's own disk,
  so the reserve is what keeps sandboxes from filling the machine.
- **A guest that floods its console.** The console log is the other file a
  guest can grow. The supervisor process of the shim drains the console
  through a pipe and caps what it keeps, on both platforms, so the log
  cannot fill the disk.
- **Crash during build.** The image appears in `images/` only after a rename,
  so a half-built file is never used.
- **Corrupt blob.** Digests are verified on pull. `enclo storage verify`
  re-hashes on demand.
