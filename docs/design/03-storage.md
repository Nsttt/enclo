# Storage

Enclo stores four kinds of thing on disk: image layers, root images, sandbox
disks, and volumes. This document says how each is built, shared, and deleted.

Diagram: [image and storage pipeline](README.md#diagrams).

## Layout

Everything lives under one data directory, `/var/lib/enclo` by default.

```
/var/lib/enclo/
  state.db                     SQLite
  blobs/sha256/ab/abcd...      OCI layer and config blobs, content addressed
  images/sha256-<digest>.erofs one root image per image manifest
  system/<version>.erofs       the agent's system image, one per release
  templates/upper-<size>.ext4  pre-formatted empty disks
  sandboxes/<id>/              one directory per sandbox
  volumes/<id>.ext4
  snapshots/<id>.ext4
  tmp/                         in-progress pulls and builds
```

The operator can put `blobs`, `images`, and `sandboxes` on different
filesystems through config. The only hard requirement is that each path
supports sparse files. Reflink support on XFS or Btrfs makes clones free and is
detected at start.

## From OCI image to root image

A sandbox boots from a single read-only EROFS file. The image manager builds it
once per image manifest digest.

1. **Resolve.** Turn `python:3.12` into a manifest digest for the host
   architecture. Tags resolve at create time unless the spec pins a digest.
2. **Pull.** Download the config and layer blobs into `blobs/`, verify each
   digest, and skip blobs already present.
3. **Flatten.** Apply the layers in order, honoring whiteouts, and write the
   result into one EROFS image with LZ4 compression.
4. **Publish.** Rename the finished file into `images/` and record it.

The flatten step runs `mkfs.erofs` in tar mode, which reads layer tarballs
directly and needs no root and no loop device. Ownership, modes, and extended
attributes come from the tar headers. We bundle a pinned `erofs-utils` so the
result does not depend on the host distribution. A Rust writer can replace it
later behind the same interface.

Milestone 0 builds its root image this way from the Alpine minirootfs tarball,
as an unprivileged user on macOS, with `erofs-utils` 1.9. That is one layer
with no whiteouts, so it shows the mode works and says nothing yet about layer
quirks.

Two settings are fixed for every image we build.

- **Block size 4096.** `mkfs.erofs` defaults to the page size of the machine
  it runs on. On Apple Silicon that is 16 KiB. The guest kernel uses 4 KiB
  pages on both architectures and cannot mount a block larger than a page, so
  an image built with the default on a Mac fails at boot with
  `Invalid argument`. Pinning the block size also means an image built on one
  host boots on any other.
- **LZ4 or LZ4HC.** See the next section.

### What the guest kernel supports

The stock kernel in libkrunfw 5.5.0 is Linux 6.12 and has EROFS, overlayfs and
ext4 built in, so Enclo does not need its own kernel build. This was read from
`/proc/filesystems` in a running arm64 guest, which also listed XFS, Btrfs,
squashfs and virtio-fs. The x86-64 kernel config of the same release enables
the same options, and has not been booted by us yet.

Its EROFS has compression support for LZ4 only. The config leaves out
DEFLATE, LZMA and Zstandard, so an image compressed with any of those will
build and then fail to read in the guest.

Pulls and builds for the same digest are deduplicated. Ten create calls for an
uncached image trigger one pull and wait on it.

### Why a flat EROFS image

We considered three ways to give a guest its root filesystem.

| Option | For | Against |
| --- | --- | --- |
| virtio-fs over an unpacked directory | No build step. Host can read files directly | libkrun does not confine virtio-fs to the shared directory. Slow metadata. Unpacking needs root or user namespace mapping for file ownership |
| One qcow2 or ext4 disk per sandbox, copied from a base | Simple guest. Real block device | Copy cost without reflink. Nothing shared in the page cache |
| Read-only EROFS base plus a small writable disk, overlaid in the guest | Base shared by every sandbox, including page cache. Create cost independent of image size. No host filesystem requirement | Needs EROFS and overlayfs in the guest kernel |

The third wins. A 2 GB image costs 2 GB once, whether one sandbox uses it or
fifty. The dependency on guest kernel features is real, and
[milestone 0](08-roadmap.md) checked it. The stock libkrunfw kernel has what
this needs.

## Sandbox disks

Each sandbox gets `upper.ext4`, a sparse file with the virtual size from the
spec. The daemon clones it from a pre-formatted template of the same size, so
no `mkfs` runs on the create path. On a reflink filesystem the clone is a
metadata operation. Elsewhere it is a sparse copy of a file whose real size is
a few hundred kilobytes.

The agent mounts it and uses two directories on it, one for the overlay upper
layer and one for overlay work files.

In milestone 0 a 1 GiB template occupied 17 MB on disk after `mke2fs` with
lazy inode table and journal initialization, and cloning it on APFS took
2.7 ms. The template has to be made with `root_owner=0:0`.
Otherwise the root directory of the filesystem belongs to whoever ran
`mke2fs`, and that user ID means nothing in the guest. After a run that ends
with the agent's power-off handshake, `e2fsck` finds nothing to repair.

When a sandbox is removed, its directory is deleted. Nothing else references
it.

## Volumes

A volume is a named ext4 disk image that outlives sandboxes. It attaches as an
extra block device and mounts at the path the spec gives.

- One writer at a time. The daemon records the attachment and refuses a second
  read-write attach. Read-only attaches can share.
- A volume belongs to a project and counts against its disk quota.
- Resize grows the file and runs `resize2fs` in the guest on next attach.

Volumes are how a workspace survives a sandbox. A harness creates a volume per
task, attaches it to a fresh sandbox for each step, and keeps the files.

### Host mounts

Sometimes an operator wants a host directory inside a sandbox, for example a
read-only package cache. This uses virtio-fs and is off by default. The host
config lists the paths that may be mounted and whether writes are allowed. A
project token cannot mount anything outside that list. The
[security document](07-security.md) explains why this feature weakens the
boundary and how the shim's Landlock rules contain the damage.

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

Memory snapshots and live fork need VMM support that libkrun's 1.19 release
does not have. They are out of scope until upstream provides them.

## Garbage collection

Disk fills quietly, so the daemon collects on a schedule and reports what it
did.

| Object | Kept while | Removed when |
| --- | --- | --- |
| Layer blob | Any image references it | Unreferenced for longer than the grace period |
| Root image | A sandbox, snapshot, or template uses it, or it was used recently | Unused past the image retention period, oldest first when the store exceeds its size limit |
| System image | A sandbox pins that version | No sandbox uses it and it is not the current version |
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
- **Disk full while a sandbox runs.** The guest sees write errors on its own
  disk. Other sandboxes are affected only if the host filesystem itself is
  full. A reserved-space setting makes the daemon refuse new sandboxes before
  that point.
- **Crash during build.** The image appears in `images/` only after a rename,
  so a half-built file is never used.
- **Corrupt blob.** Digests are verified on pull. `enclo storage verify`
  re-hashes on demand.
