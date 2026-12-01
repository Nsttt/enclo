#!/usr/bin/env python3
"""Measurements for milestone 0. Standard library only.

  m0-bench.py boot [--runs N] [--vcpus N] [--memory MIB]
      Boots the guest N times and prints how long each stage took.

  m0-bench.py net [--mib N] [--address IP]
      Moves N MiB each way between the guest and a server on this host, and
      prints the rate. The server is reached through the host's own address,
      so the path is guest, virtio-net, shim, loopback. The server listens on
      that address while the benchmark runs. By default it is the one this
      host uses for outbound traffic. On a machine where that is a public
      address, name a private one with --address.

  m0-bench.py syscalls
      Linux only. Runs one boot under strace and prints the system calls the
      VM process made, split at the point where a seccomp filter could go on
      and again at the point where the guest is up. This is the input for
      that filter.

  m0-bench.py mem [--memory MIB] [--seconds N]
      Linux only. Boots a guest that does nothing and prints how much host
      memory the VM process holds, split into the guest's own memory and the
      rest, with the largest parts of the rest named.

Run `make guest shim` first.
"""

import argparse
import json
import os
import platform
import re
import shutil
import socket
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
OUT = REPO / "guest" / "out"
SHIM = REPO / "target" / "release" / "enclo-shim"
BENCH = OUT / "bench"
CHUNK = bytes(1024 * 1024)


def die(message):
    sys.exit(f"m0-bench: {message}")


def check_built():
    if not SHIM.exists():
        die(f"{SHIM} is missing, run: make shim")
    for image in ("system.erofs", "rootfs.erofs", "upper-template.ext4"):
        if not (OUT / image).exists():
            die(f"{OUT / image} is missing, run: make guest")


def clone_upper():
    """Clones the writable disk template. Returns the seconds it took."""
    target = BENCH / "upper.ext4"
    target.unlink(missing_ok=True)
    template = str(OUT / "upper-template.ext4")
    if platform.system() == "Darwin":
        command = ["cp", "-c", template, str(target)]
    else:
        command = ["cp", "--reflink=auto", "--sparse=always", template, str(target)]
    started = time.perf_counter()
    subprocess.run(command, check=True)
    return time.perf_counter() - started


def write_spec(execs, vcpus=2, memory_mib=1024, policy="public", floor=None):
    spec = {
        "vcpus": vcpus,
        "memory_mib": memory_mib,
        "system_image": str(OUT / "system.erofs"),
        "root_image": str(OUT / "rootfs.erofs"),
        "writable_disk": str(BENCH / "upper.ext4"),
        "run_dir": str(BENCH / "run"),
        "network": {
            "address": "10.60.0.2",
            "prefix_len": 24,
            "gateway": "10.60.0.1",
            "dns_upstream": ["1.1.1.1", "9.9.9.9"],
            "policy": policy,
        },
        "exec": execs,
    }
    if floor is not None:
        spec["network"]["floor"] = floor
    path = BENCH / "spec.json"
    path.write_text(json.dumps(spec, indent=2))
    return path


def run_shim(spec, quiet=True):
    """Runs one sandbox to completion. Returns (report, wall seconds)."""
    started = time.perf_counter()
    result = subprocess.run(
        [str(SHIM), "run", str(spec)],
        stdout=subprocess.PIPE if quiet else None,
        stderr=subprocess.PIPE if quiet else None,
    )
    wall = time.perf_counter() - started
    if result.returncode != 0:
        if quiet:
            sys.stderr.write(result.stderr.decode(errors="replace"))
        die(f"enclo-shim exited with status {result.returncode}")
    report = json.loads((BENCH / "run" / "report.json").read_text())
    return report, wall


def percentile(values, fraction):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, round(fraction * (len(ordered) - 1)))]


def boot(args):
    spec = write_spec([{"argv": ["true"]}], vcpus=args.vcpus, memory_mib=args.memory)
    samples = {}

    def record(name, value):
        samples.setdefault(name, []).append(value)

    for _ in range(args.runs):
        record("clone the writable disk", clone_upper() * 1000)
        report, wall = run_shim(spec)
        boot_ms = report["boot_ms"]
        record("VM process start to libkrun entered", boot_ms["shim_start_to_vm_enter"])
        record("VM process start to agent hello", boot_ms["shim_start_to_hello"])
        record("VM process start to agent ready", boot_ms["shim_start_to_ready"])
        record("  guest: kernel start to agent main", boot_ms["guest_kernel_to_agent_main"])
        record("  guest: mount the overlay root", boot_ms["guest_mount_root"])
        record("  guest: configure the network", boot_ms["guest_network"])
        record("whole run, start to exit", wall * 1000)

    kernel = report["guest"]["kernel_release"]
    print(f"{args.runs} boots, {args.vcpus} vCPU, {args.memory} MiB, guest kernel {kernel}")
    print(f"host: {platform.system()} {platform.machine()}")
    print()
    print(f"{'milliseconds':<38}{'min':>8}{'median':>8}{'p90':>8}{'max':>8}")
    for name, values in samples.items():
        print(
            f"{name:<38}{min(values):>8.1f}{statistics.median(values):>8.1f}"
            f"{percentile(values, 0.9):>8.1f}{max(values):>8.1f}"
        )


def host_address():
    """The address this host uses for outbound traffic. Sends nothing."""
    probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        probe.connect(("192.0.2.1", 9))
        return probe.getsockname()[0]
    except OSError:
        die("this host has no route to bench against")
    finally:
        probe.close()


def serve_download(listener):
    """Answers `GET /<mib>` with that many MiB of zeros."""
    while True:
        conn, _ = listener.accept()
        with conn:
            request = b""
            while b"\r\n\r\n" not in request:
                data = conn.recv(4096)
                if not data:
                    break
                request += data
            try:
                mib = int(request.split()[1].lstrip(b"/"))
            except (IndexError, ValueError):
                continue
            header = f"HTTP/1.0 200 OK\r\nContent-Length: {mib * len(CHUNK)}\r\n\r\n"
            try:
                conn.sendall(header.encode())
                for _ in range(mib):
                    conn.sendall(CHUNK)
            except OSError:
                pass


def serve_upload(listener, results):
    """Swallows whatever a client sends and records how much and how fast."""
    while True:
        conn, _ = listener.accept()
        with conn:
            total, first, last = 0, None, None
            while True:
                data = conn.recv(1024 * 1024)
                if not data:
                    break
                last = time.perf_counter()
                first = first or last
                total += len(data)
        results.append((total, (last - first) if total else 0.0))


def listen(address):
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.bind((address, 0))
    listener.listen(8)
    return listener, listener.getsockname()[1]


def rate(byte_count, seconds):
    megabytes = byte_count / 1e6
    return f"{megabytes / seconds:8.0f} MB/s  {megabytes * 8 / seconds / 1000:6.2f} Gbit/s"


def net(args):
    address = args.address or host_address()
    down_listener, down_port = listen(address)
    up_listener, up_port = listen(address)
    uploads = []
    threading.Thread(target=serve_download, args=(down_listener,), daemon=True).start()
    threading.Thread(target=serve_upload, args=(up_listener, uploads), daemon=True).start()

    # The same download without a VM in the way, for comparison.
    started = time.perf_counter()
    with socket.create_connection((address, down_port)) as direct:
        direct.sendall(f"GET /{args.mib} HTTP/1.0\r\n\r\n".encode())
        direct_bytes = 0
        while data := direct.recv(1024 * 1024):
            direct_bytes += len(data)
    direct_seconds = time.perf_counter() - started

    clone_upper()
    # The guest reaches the host through one of its own addresses. The floor
    # refuses those under every policy, so this run empties the floor and
    # uses the open policy, which a sandbox of the `enclo` command never has.
    spec = write_spec(
        [
            {"argv": ["wget", "-q", "-O", "/dev/null", f"http://{address}:{down_port}/{args.mib}"]},
            {
                "argv": [
                    "sh",
                    "-c",
                    f"dd if=/dev/zero bs=1M count={args.mib} 2>/dev/null | nc {address} {up_port}",
                ]
            },
        ],
        policy="open",
        floor=[],
    )
    report, _ = run_shim(spec)

    size = args.mib * len(CHUNK)
    download_seconds = report["exec"][0]["host_ms"] / 1000
    if not uploads or uploads[0][0] != size:
        die(f"upload was cut short: {uploads}")
    upload_seconds = uploads[0][1]
    stats = report["net"]

    print(f"{args.mib} MiB each way, host: {platform.system()} {platform.machine()}")
    print()
    print(f"host to host, no VM       {rate(direct_bytes, direct_seconds)}")
    print(f"guest download            {rate(size, download_seconds)}")
    print(f"guest upload              {rate(size, upload_seconds)}")
    print()
    print(
        f"frames: {stats['frames_to_guest']} to the guest, "
        f"{stats['frames_from_guest']} from the guest"
    )


# The start of a traced call: a process ID, the call's name, an opening
# bracket. A call that another thread interrupted is printed a second time
# when it finishes, as `<... name resumed>`, which this does not match, so
# each call counts once.
SYSCALL_ENTRY = re.compile(r"^\d+\s+(\w+)\(")

# The trace is cut in three at two calls the VM process makes exactly once.
#
# It opens /dev/kvm itself just before it hands the process to libkrun. That
# is the last moment a filter can be installed, so everything earlier is
# start-up that no filter has to allow. libkrun connects to the agent socket
# when the guest's agent dials out, which is when the guest has booted, so
# everything later is a running sandbox, and what lies between is VM setup.
PHASES = ("start-up", "VM setup", "running")
PHASE_MARKS = (
    re.compile(r'^\d+\s+openat\([^,]+, "/dev/kvm"'),
    re.compile(r'^\d+\s+connect\(\d+, \{sa_family=AF_UNIX, sun_path="agent\.sock"'),
)


def syscalls(_args):
    if platform.system() != "Linux":
        die("strace is Linux only, run this on the KVM host")
    if not shutil.which("strace"):
        die("strace not found")
    clone_upper()
    spec = write_spec(
        [
            {"argv": ["uname", "-a"]},
            {"argv": ["wget", "-q", "-O", "/dev/null", "https://example.org/"]},
        ]
    )
    trace = BENCH / "strace.txt"
    summary = BENCH / "strace-summary.txt"
    # `vm` is the process that becomes the VMM, and the one a filter is for.
    # `run` is its supervisor, which holds the session and the network stack,
    # so only the VM process is traced: the supervisor puts strace in front
    # of its command line.
    #
    # This reads the full trace, not the table `strace -c` prints. That table
    # counts a call when it returns, and the calls a filter most needs to
    # know about never do: `exit_group`, which is how libkrun ends the
    # process, and whatever each thread was blocked in at that moment.
    result = subprocess.run(
        [str(SHIM), "run", str(spec)],
        env={**os.environ, "ENCLO_SHIM_VM_PREFIX": f"strace -f -qq -s 64 -o {trace}"},
        check=False,
    )
    report = BENCH / "run" / "report.json"
    if result.returncode != 0 or not report.exists():
        die(f"the traced run failed with status {result.returncode}, see {trace}")
    if json.loads(report.read_text())["result"] != "ok":
        die("a command failed in the traced run, so the list would be incomplete")

    counts = [{} for _ in PHASES]
    phase = 0
    with trace.open(errors="replace") as lines:
        for line in lines:
            if phase < len(PHASE_MARKS) and PHASE_MARKS[phase].match(line):
                phase += 1
            entry = SYSCALL_ENTRY.match(line)
            if entry:
                counts[phase][entry.group(1)] = counts[phase].get(entry.group(1), 0) + 1
    if phase != len(PHASE_MARKS):
        die(f"the trace has only {phase} of its {len(PHASE_MARKS)} phase marks, see {trace}")

    names = sorted(set().union(*counts))
    width = max(len(name) for name in names)
    table = [f"{'':<{width}}" + "".join(f"{title:>10}" for title in PHASES)]
    for name in names:
        table.append(f"{name:<{width}}" + "".join(f"{c.get(name, 0):>10}" for c in counts))
    summary.write_text("\n".join(table) + "\n")

    filtered = set(counts[1]) | set(counts[2])
    print(f"host: {platform.system()} {platform.machine()}")
    print(f"counts per phase in {summary}, trace in {trace}")
    print()
    print(f"{len(names)} distinct system calls in the whole run")
    print(f"{len(filtered)} from the moment a filter could be installed:")
    print("  " + " ".join(sorted(filtered)))
    print(f"{len(counts[2])} of those once the guest is running:")
    print("  " + " ".join(sorted(counts[2])))
    print(f"{len(set(counts[1]) - set(counts[2]))} needed for VM setup only:")
    print("  " + " ".join(sorted(set(counts[1]) - set(counts[2]))))
    print(f"{len(set(counts[0]) - filtered)} needed before that only:")
    print("  " + " ".join(sorted(set(counts[0]) - filtered)))


def mem(args):
    if platform.system() != "Linux":
        die("this reads /proc/<pid>/smaps, run it on the KVM host")
    clone_upper()
    # The guest sleeps past the sample, so the sample sees it idle.
    spec = write_spec([{"argv": ["sleep", str(args.seconds + 3)]}], memory_mib=args.memory)
    # The supervisor starts the VM process as its child, and that child is
    # the one whose memory is the guest's.
    run = subprocess.Popen(
        [str(SHIM), "run", str(spec)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )
    try:
        time.sleep(args.seconds)
        if run.poll() is not None:
            die(f"the supervisor ended early with status {run.returncode}")
        children = subprocess.run(
            ["pgrep", "-P", str(run.pid)], stdout=subprocess.PIPE, text=True, check=False
        ).stdout.split()
        if len(children) != 1:
            die(f"expected one VM process under the supervisor, found {len(children)}")
        vm_pid = int(children[0])
        mappings = []
        for line in Path(f"/proc/{vm_pid}/smaps").read_text().splitlines():
            header = re.match(r"^([0-9a-f]+)-([0-9a-f]+) \S+ \S+ \S+ \S+\s*(.*)$", line)
            if header:
                size = int(header.group(2), 16) - int(header.group(1), 16)
                mappings.append({"size": size, "name": header.group(3), "rss": 0})
            elif line.startswith("Rss:"):
                mappings[-1]["rss"] = int(line.split()[1]) * 1024
        threads = len(list(Path(f"/proc/{vm_pid}/task").iterdir()))
    finally:
        run.wait()

    # The guest's memory is anonymous and far larger than anything else the
    # process maps without a name: libkrun reserves the guest's size plus a
    # fixed window, in one piece or in two around the device addresses. The
    # rest is the guest kernel image inside libkrunfw, the VMM and the shim.
    # On x86-64 it can also hold a 16 MiB anonymous mapping that looks like
    # the guest's first 16 MiB, which this does not try to tell apart.
    guest = [m for m in mappings if not m["name"] and m["size"] >= 256 * 1024 * 1024]
    if not guest:
        die("found no mapping that could be guest memory")
    guest_rss = sum(m["rss"] for m in guest)
    total = sum(m["rss"] for m in mappings)
    rest = sorted((m for m in mappings if m not in guest), key=lambda m: -m["rss"])

    def mib(value):
        return f"{value / 1024 / 1024:8.1f} MiB"

    print(f"idle guest, {args.memory} MiB configured, sampled after {args.seconds} s")
    print(f"host: {platform.system()} {platform.machine()}, {threads} threads")
    print()
    print(f"resident, whole process   {mib(total)}")
    print(f"  large guest mappings    {mib(guest_rss)}")
    print(f"  everything else         {mib(total - guest_rss)}")
    for mapping in rest[:4]:
        name = Path(mapping["name"]).name if mapping["name"] else "anonymous"
        print(f"    {name:<22}{mib(mapping['rss'])}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    boot_parser = commands.add_parser("boot")
    boot_parser.add_argument("--runs", type=int, default=30)
    boot_parser.add_argument("--vcpus", type=int, default=2)
    boot_parser.add_argument("--memory", type=int, default=1024)
    boot_parser.set_defaults(run=boot)
    net_parser = commands.add_parser("net")
    net_parser.add_argument("--mib", type=int, default=1024)
    net_parser.add_argument("--address", help="a local address to serve on")
    net_parser.set_defaults(run=net)
    commands.add_parser("syscalls").set_defaults(run=syscalls)
    mem_parser = commands.add_parser("mem")
    mem_parser.add_argument("--memory", type=int, default=1024)
    mem_parser.add_argument("--seconds", type=int, default=5)
    mem_parser.set_defaults(run=mem)
    args = parser.parse_args()

    check_built()
    BENCH.mkdir(parents=True, exist_ok=True)
    os.chdir(REPO)
    args.run(args)


if __name__ == "__main__":
    main()
