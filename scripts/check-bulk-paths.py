#!/usr/bin/env python3
"""Exercise authenticated file routing between two multihomed Linux gateways."""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time


def run(*args, timeout=20):
    return subprocess.check_output(args, stderr=subprocess.PIPE, text=True, timeout=timeout)


def network(mode):
    run("mount", "--make-rprivate", "/")
    run("mount", "-t", "tmpfs", "tmpfs", "/run")
    for node in ("client", "host"):
        run("ip", "netns", "add", node)
        run("ip", "-n", node, "link", "set", "lo", "up")
    for i, (rate, delay) in enumerate(((20, 5), (8 if mode == "slower" else 150, 30))):
        dev = f"route{i}"
        run("ip", "link", "add", dev, "netns", "client", "type", "veth",
            "peer", "name", dev, "netns", "host")
        for host, node in enumerate(("client", "host"), 1):
            run("ip", "-n", node, "addr", "add", f"198.18.{i}.{host}/30", "dev", dev)
            run("ip", "-n", node, "link", "set", dev, "up")
            prefix = ("ip", "netns", "exec", node)
            run(*prefix, "ethtool", "-K", dev, "tso", "off", "gso", "off", "gro", "off",
                "tx-udp-segmentation", "off")
            egress = 8 if mode == "asymmetric" and i == 1 and node == "host" else rate
            run(*prefix, "tc", "qdisc", "add", "dev", dev, "root", "netem",
                "delay", f"{delay}ms", "rate", f"{egress}mbit", "limit", "500")


def check(mode, binaries, host_binaries, root, stack):
    network(mode)
    for key in ("XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
        folder = root / key
        folder.mkdir(mode=0o700)
        os.environ[key] = str(folder)
    os.environ["SHELL"] = "/bin/sh"

    def argv(node, program, *args):
        binary = (host_binaries if node == "host" else binaries) / program
        return ["ip", "netns", "exec", node, "unshare", "--user", "--map-user", "1000",
                "--map-group", "1000", "--", binary, "--ipc", root / f"{node}.sock", *args]

    def cli(node, *args):
        return run(*argv(node, "paxri", *args))

    def spawn(args, **kwargs):
        proc = subprocess.Popen(args, **kwargs)

        def stop():
            if proc.poll() is None:
                proc.kill()
            proc.wait()

        stack.callback(stop)
        return proc

    def gateway(node):
        log = stack.enter_context((root / f"{node}.log").open("w+"))
        proc = spawn(argv(node, "paxri-gateway", "--no-relay", "--config", root / f"{node}.toml",
                          "--key", root / f"{node}.key"), stderr=log)
        for _ in range(100):
            if proc.poll() is not None:
                log.seek(0)
                raise RuntimeError(log.read())
            try:
                return json.loads(cli(node, "status", "--json"))
            except subprocess.CalledProcessError:
                time.sleep(.1)
        raise TimeoutError(f"{node} gateway startup")

    names = ("client", "host")
    ids = {node: cli(node, "identity", root / f"{node}.key").strip() for node in names}
    (root / "host.toml").write_text(f'version=1\n[peers.client]\nendpoint_id="{ids["client"]}"\n')
    host = gateway("host")
    (root / "client.toml").write_text(
        f'version=1\n[peers.host]\nendpoint_id="{ids["host"]}"\nticket="{host["ticket"]}"\n')
    gateway("client")
    info = json.loads(cli("client", "status", "host", "--check", "--json"))
    assert info["connections"][0]["address"].startswith("198.18.0.")
    primary_id = info["connections"][0]["connection_id"]
    deadline = time.monotonic() + 3
    while not info.get("capabilities") and time.monotonic() < deadline:
        time.sleep(.05)
        info = json.loads(cli("client", "status", "host", "--json"))
    assert (info.get("capabilities") or {}).get("bulk_paths", False) == (mode != "legacy")

    def paths():
        return json.loads(cli("client", "status", "host", "--json"))["connections"]

    master, slave = os.openpty()
    stack.callback(os.close, master)
    stack.callback(os.close, slave)
    shell = spawn(argv("client", "paxri", "shell", "host"), stdin=slave, stdout=slave, stderr=slave)

    def shell_echo(number):
        # A literal echo of the input cannot contain this expanded result.
        marker = f"shell-{number * 11}!"
        os.write(master, f"printf 'shell-%s!\\n' $(({number} * 11))\n".encode())
        data = b""
        deadline = time.monotonic() + 10
        while marker.encode() not in data:
            assert shell.poll() is None and time.monotonic() < deadline, repr(data[-160:])
            if select.select([master], [], [], .3)[0]:
                data += os.read(master, 8192)

    shell_echo(7)
    source = root / "source.bin"
    with source.open("wb") as file:
        for _ in range(24):
            file.write(os.urandom(1024 * 1024))
    digest = hashlib.sha256(source.read_bytes()).digest()
    destination = root / "received.bin"
    download = mode == "download"
    operands = [f"host:{source}", destination] if download else [source, f"host:{destination}"]
    def interface_bytes(direction):
        return [
            json.loads(run("ip", "-n", "client", "-j", "-s", "link", "show", f"route{i}"))
            [0]["stats64"][direction]["bytes"] for i in range(2)
        ]

    counter = "rx" if download else "tx"
    before = interface_bytes(counter)
    start = time.monotonic()
    transfer = spawn(argv("client", "paxri", "cp", "-q", *operands), stderr=subprocess.PIPE)
    bulk_id = None
    saw_primary_file = False
    while transfer.poll() is None:
        assert time.monotonic() - start < 58, "file copy timed out"
        current = paths()
        assert current[0]["connection_id"] == primary_id
        assert len(current) in (1, 2)
        saw_primary_file |= bool(current[0].get("streams", {}).get("files"))
        if len(current) == 2 and current[1].get("streams", {}).get("files"):
            assert current[0].get("streams", {}).get("terminal")
            assert current[0]["address"].startswith("198.18.0.")
            assert current[1]["address"].startswith("198.18.1.")
            if bulk_id is None:
                bulk_id = current[1]["connection_id"]
                shell_echo(13)
                if mode == "revoke":
                    cli("client", "pair", "remove", "host")
                    assert transfer.wait(12) != 0
                    assert not destination.exists()
                    print("PASS revoke: removing the pairing interrupted an active auxiliary file")
                    return
            assert current[1]["connection_id"] == bulk_id
        time.sleep(.08)
    assert transfer.returncode == 0, transfer.stderr.read()
    assert hashlib.sha256(destination.read_bytes()).digest() == digest
    assert bool(bulk_id) == (mode in ("faster", "download", "asymmetric")), (mode, bulk_id, saw_primary_file)
    assert bulk_id or saw_primary_file
    if bulk_id:
        normal, alternate = [a - b for a, b in zip(interface_bytes(counter), before)]
        assert alternate >= source.stat().st_size and normal < source.stat().st_size / 2, (normal, alternate)
    shell_echo(17)
    print(f"PASS {mode}: 24 MiB in {time.monotonic()-start:.2f}s, SHA-256 matched, "
          f"{2 if bulk_id else 1} connection(s), original shell responsive", flush=True)
    if mode in ("faster", "asymmetric"):
        # The same pair of physical links can qualify for one or both directions.
        counter = "rx" if mode == "asymmetric" else "tx"
        before = interface_bytes(counter)
        returned = root / "second.bin"
        operands = [f"host:{destination}", returned] if mode == "asymmetric" else [source, f"host:{returned}"]
        cli("client", "cp", "-q", *operands)
        assert hashlib.sha256(returned.read_bytes()).digest() == digest
        assert paths()[1]["connection_id"] == bulk_id
        normal, alternate = [a - b for a, b in zip(interface_bytes(counter), before)]
        received = normal if mode == "asymmetric" else alternate
        assert received >= source.stat().st_size, (mode, normal, alternate)
        if mode == "asymmetric":
            print("PASS asymmetric: upload used the wide path and download used the primary")
            return
        deadline = time.monotonic() + 45
        while len(paths()) > 1 and time.monotonic() < deadline:
            time.sleep(.5)
        assert [p["connection_id"] for p in paths()] == [primary_id]
        shell_echo(19)
        print("PASS idle: auxiliary retired and original shell still responsive")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("faster", "download", "slower", "asymmetric", "revoke", "legacy"))
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--host-bin-dir", type=Path, help="use an older gateway for the legacy case")
    parser.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.mode == "legacy" and not args.host_bin_dir:
        parser.error("legacy requires --host-bin-dir")
    if not args.inside:
        subprocess.run(["unshare", "--user", "--map-root-user", "--mount", "--net", "--pid",
                        "--fork", "--mount-proc", sys.executable, __file__, "--inside",
                        *sys.argv[1:]], check=True)
        return
    with tempfile.TemporaryDirectory(prefix="paxri-paths-") as tmp, contextlib.ExitStack() as stack:
        check(args.mode, args.bin_dir.resolve(), (args.host_bin_dir or args.bin_dir).resolve(),
              Path(tmp), stack)


if __name__ == "__main__":
    main()
