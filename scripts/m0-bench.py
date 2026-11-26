#!/usr/bin/env python3
"""Measurements for milestone 0. Standard library only.

  m0-bench.py boot [--runs N] [--vcpus N] [--memory MIB]
      Boots the guest N times and prints how long each stage took.

  m0-bench.py net [--mib N]
      Moves N MiB each way between the guest and a server on this host, and
      prints the rate. The server is reached through the host's own address,
      so the path is guest, virtio-net, shim, loopback.

  m0-bench.py syscalls
      Linux only. Runs one boot under strace and prints the system calls the
      VM process made. This is the input for the shim's seccomp filter.

Run `make guest shim` first.
"""

import argparse
import json
import os
import platform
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


def write_spec(execs, vcpus=2, memory_mib=1024, egress="public"):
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
            "egress": egress,
        },
        "exec": execs,
    }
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
    address = host_address()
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
    # The guest reaches the host through its real address, which is private,
    # so this run needs the open egress mode.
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
        egress="open",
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
    summary = BENCH / "strace-summary.txt"
    # `vm` is the process that becomes the VMM. `run` is only its supervisor.
    subprocess.run(
        ["strace", "-f", "-c", "-S", "name", "-o", str(summary), str(SHIM), "vm", str(spec)],
        check=False,
    )
    names = []
    for line in summary.read_text().splitlines():
        fields = line.split()
        if len(fields) >= 4 and fields[0].replace(".", "").isdigit() and fields[-1] != "total":
            names.append(fields[-1])
    print(f"{len(names)} distinct system calls, full counts in {summary}")
    print(" ".join(sorted(names)))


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
    net_parser.set_defaults(run=net)
    commands.add_parser("syscalls").set_defaults(run=syscalls)
    args = parser.parse_args()

    check_built()
    BENCH.mkdir(parents=True, exist_ok=True)
    os.chdir(REPO)
    args.run(args)


if __name__ == "__main__":
    main()
