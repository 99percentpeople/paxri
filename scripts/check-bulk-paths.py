#!/usr/bin/env python3
"""Exercise passive load-driven auxiliary routing between two multihomed Linux gateways."""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time


def run(*args, timeout=20, **kwargs):
    return subprocess.check_output(args, stderr=subprocess.PIPE, text=True, timeout=timeout, **kwargs)


def network(mode):
    run("mount", "--make-rprivate", "/")
    run("mount", "-t", "tmpfs", "tmpfs", "/run")
    for node in ("client", "host"):
        run("ip", "netns", "add", node)
        run("ip", "-n", node, "link", "set", "lo", "up")
    if mode == "shared":
        # Two distinct IP subnets sharing a single 20 mbit physical link (e.g. IPv4+IPv6 on one cable).
        dev = "route0"
        run("ip", "link", "add", dev, "netns", "client", "type", "veth",
            "peer", "name", dev, "netns", "host")
        for host, node in enumerate(("client", "host"), 1):
            run("ip", "-n", node, "addr", "add", f"198.18.0.{host}/30", "dev", dev)
            run("ip", "-n", node, "addr", "add", f"198.18.1.{host}/30", "dev", dev)
            run("ip", "-n", node, "link", "set", dev, "up")
            prefix = ("ip", "netns", "exec", node)
            run(*prefix, "ethtool", "-K", dev, "tso", "off", "gso", "off", "gro", "off",
                "tx-udp-segmentation", "off")
            run(*prefix, "tc", "qdisc", "add", "dev", dev, "root", "netem",
                "delay", "5ms", "rate", "20mbit", "limit", "500")
        return
    alt_rate = 8 if mode == "slower" else (16 if mode == "overflow" else 150)
    alt_delay = 20 if mode == "overflow" else 30
    for i, (rate, delay) in enumerate(((20, 5), (alt_rate, alt_delay))):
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


def check(mode, binaries, root, stack):
    network(mode)
    for key in ("XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
        folder = root / key
        folder.mkdir(mode=0o700)
        os.environ[key] = str(folder)
    os.environ["SHELL"] = "/bin/sh"

    def argv(node, program, *args):
        return ["ip", "netns", "exec", node, "unshare", "--user", "--map-user", "1000",
                "--map-group", "1000", "--", binaries / program, "--ipc", root / f"{node}.sock", *args]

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
    multi_cfg = "" if mode == "disabled" else "[network]\nallow_multi_interface=true\n"
    (root / "host.toml").write_text(
        f'version=1\n{multi_cfg}[peers.client]\nendpoint_id="{ids["client"]}"\n'
    )
    host = gateway("host")
    (root / "client.toml").write_text(
        f'version=1\n{multi_cfg}[peers.host]\nendpoint_id="{ids["host"]}"\nticket="{host["ticket"]}"\n'
    )
    gateway("client")
    info = json.loads(cli("client", "status", "host", "--check", "--json"))
    if mode == "shared":
        assert info["connections"][0]["address"].startswith("198.18.")
    else:
        assert info["connections"][0]["address"].startswith("198.18.0.")
    primary_id = info["connections"][0]["connection_id"]
    deadline = time.monotonic() + 3
    while not info.get("capabilities") and time.monotonic() < deadline:
        time.sleep(.05)
        info = json.loads(cli("client", "status", "host", "--json"))
    assert (info.get("capabilities") or {}).get("bulk_paths", False) == (mode != "disabled")

    def paths():
        return json.loads(cli("client", "status", "host", "--json"))["connections"]

    def interface_bytes(direction):
        devs = ("route0",) if mode == "shared" else ("route0", "route1")
        return [
            json.loads(run("ip", "-n", "client", "-j", "-s", "link", "show", dev))
            [0]["stats64"][direction]["bytes"] for dev in devs
        ]

    master, slave = os.openpty()
    stack.callback(os.close, master)
    stack.callback(os.close, slave)
    shell = spawn(argv("client", "paxri", "shell", "host"), stdin=slave, stdout=slave, stderr=slave)

    def shell_echo(number):
        marker = f"shell-{number * 11}!"
        os.write(master, f"printf 'shell-%s!\\n' $(({number} * 11))\n".encode())
        data = b""
        deadline = time.monotonic() + 10
        while marker.encode() not in data:
            assert shell.poll() is None and time.monotonic() < deadline, repr(data[-160:])
            if select.select([master], [], [], .3)[0]:
                data += os.read(master, 8192)

    shell_echo(7)

    # Phase 1: sustained load (~14 MiB over 20 mbit primary => ~5.6s) triggers the passive monitor
    # while keeping primary actively saturated across the candidate sample window.
    warmup = root / "warmup.bin"
    with warmup.open("wb") as file:
        for _ in range(14):
            file.write(os.urandom(1024 * 1024))
    warmup_dest = root / "warmup-received.bin"
    download = mode == "download"
    warmup_ops = [f"host:{warmup}", warmup_dest] if download else [warmup, f"host:{warmup_dest}"]
    warmup_proc = spawn(argv("client", "paxri", "cp", "-q", *warmup_ops), stderr=subprocess.PIPE)
    aux_id = None
    deadline = time.monotonic() + 30
    while warmup_proc.poll() is None:
        assert time.monotonic() < deadline, "warmup transfer timed out"
        current = paths()
        assert current[0]["connection_id"] == primary_id
        if len(current) == 2 and current[1]["address"].startswith("198.18.1."):
            aux_id = current[1]["connection_id"]
        time.sleep(.1)
    assert warmup_proc.returncode == 0, warmup_proc.stderr.read()
    # Give background preparation a brief moment to finish if it started late during warmup.
    settle = time.monotonic() + 4
    while aux_id is None and time.monotonic() < settle:
        current = paths()
        if len(current) == 2 and current[1]["address"].startswith("198.18.1."):
            aux_id = current[1]["connection_id"]
            break
        time.sleep(.1)

    expect_aux = mode in ("faster", "download", "asymmetric", "revoke", "overflow")
    assert bool(aux_id) == expect_aux, (mode, aux_id, paths())
    shell_echo(11)
    if mode in ("disabled", "shared"):
        assert len(paths()) == 1, paths()
        print(f"PASS {mode}: stayed on single primary connection", flush=True)
        return

    source = root / "source.bin"
    with source.open("wb") as file:
        for _ in range(20):
            file.write(os.urandom(1024 * 1024))
    digest = hashlib.sha256(source.read_bytes()).digest()
    destination = root / "received.bin"

    if mode == "overflow":
        # With primary idle, a solo upload must stay on the faster 20 mbit primary path.
        time.sleep(1.5)
        before = interface_bytes("tx")
        cli("client", "cp", "-q", source, f"host:{destination}")
        assert hashlib.sha256(destination.read_bytes()).digest() == digest
        normal, alternate = [a - b for a, b in zip(interface_bytes("tx"), before)]
        assert normal >= source.stat().st_size and alternate < source.stat().st_size / 4, (normal, alternate)

        # While primary is saturated by one transfer, a concurrent second transfer spills onto
        # the 16 mbit overflow path to aggregate bandwidth.
        first = spawn(argv("client", "paxri", "cp", "-q", source, f"host:{root / 'ov1.bin'}"),
                      stderr=subprocess.PIPE)
        time.sleep(1.8)
        before = interface_bytes("tx")
        second_dest = root / "ov2.bin"
        second = spawn(argv("client", "paxri", "cp", "-q", source, f"host:{second_dest}"),
                       stderr=subprocess.PIPE)
        assert first.wait(40) == 0, first.stderr.read()
        assert second.wait(40) == 0, second.stderr.read()
        assert hashlib.sha256(second_dest.read_bytes()).digest() == digest
        normal, alternate = [a - b for a, b in zip(interface_bytes("tx"), before)]
        assert alternate >= source.stat().st_size * 0.8, (normal, alternate)
        shell_echo(19)
        print("PASS overflow: solo stayed on primary, concurrent spilled onto overflow path", flush=True)
        return

    operands = [f"host:{source}", destination] if download else [source, f"host:{destination}"]
    counter = "rx" if download else "tx"
    before = interface_bytes(counter)
    start = time.monotonic()
    transfer = spawn(argv("client", "paxri", "cp", "-q", *operands), stderr=subprocess.PIPE)
    saw_aux_file = False
    while transfer.poll() is None:
        assert time.monotonic() - start < 58, "file copy timed out"
        current = paths()
        assert current[0]["connection_id"] == primary_id
        if len(current) == 2 and current[1].get("streams", {}).get("files"):
            saw_aux_file = True
            assert current[0].get("streams", {}).get("terminal")
            assert current[0]["address"].startswith("198.18.0.")
            assert current[1]["address"].startswith("198.18.1.")
            assert current[1]["connection_id"] == aux_id
            shell_echo(13)
            if mode == "revoke":
                cli("client", "pair", "remove", "host")
                assert transfer.wait(12) != 0
                assert not destination.exists()
                print("PASS revoke: removing the pairing interrupted an active auxiliary stream")
                return
        time.sleep(.08)
    assert transfer.returncode == 0, transfer.stderr.read()
    assert hashlib.sha256(destination.read_bytes()).digest() == digest
    normal, alternate = [a - b for a, b in zip(interface_bytes(counter), before)]
    if mode == "slower":
        assert not saw_aux_file and len(paths()) == 1
        assert normal >= source.stat().st_size and alternate < source.stat().st_size / 2, (normal, alternate)
        shell_echo(17)
        print(f"PASS slower: rejected 8 mbit alternate, stayed on primary ({normal} B)", flush=True)
        return

    assert alternate >= source.stat().st_size and normal < source.stat().st_size / 2, (normal, alternate)
    shell_echo(17)
    print(f"PASS {mode}: 20 MiB in {time.monotonic()-start:.2f}s, SHA-256 matched, "
          f"aux_id={aux_id}, original shell responsive", flush=True)

    if mode == "asymmetric":
        # Download must stay on primary (20 mbit) instead of the 8 mbit reverse alternate path.
        before = interface_bytes("rx")
        returned = root / "second.bin"
        cli("client", "cp", "-q", f"host:{destination}", returned)
        assert hashlib.sha256(returned.read_bytes()).digest() == digest
        normal, alternate = [a - b for a, b in zip(interface_bytes("rx"), before)]
        assert normal >= source.stat().st_size and alternate < source.stat().st_size / 2, (normal, alternate)
        print("PASS asymmetric: upload used wide path and download stayed on primary", flush=True)
        return

    if mode == "faster":
        # Verify exec --pipe and TCP connect transparently use the auxiliary connection too.
        pipe_bytes = 8 * 1024 * 1024
        before = interface_bytes("rx")
        pipe_proc = subprocess.run(
            argv("client", "paxri", "exec", "--pipe", "host", "--",
                 "head", "-c", str(pipe_bytes), str(destination)),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=20, check=True,
        )
        assert len(pipe_proc.stdout) == pipe_bytes
        normal, alternate = [a - b for a, b in zip(interface_bytes("rx"), before)]
        assert alternate >= pipe_bytes and normal < pipe_bytes / 2, (normal, alternate)
        print("PASS pipe: exec --pipe transparently used the auxiliary path", flush=True)

        # Start a TCP sink in the host netns and push 8 MiB via paxri connect (Services stream).
        sink_ready = root / "sink.port"
        sink_script = (
            "import socket, sys; "
            "s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(1); "
            f"open({str(sink_ready)!r}, 'w').write(str(s.getsockname()[1])); "
            "c, _ = s.accept(); n = 0\n"
            "while True:\n"
            " d = c.recv(65536)\n"
            " if not d: break\n"
            " n += len(d)\n"
            f"assert n == {pipe_bytes}, n\n"
        )
        sink = spawn(["ip", "netns", "exec", "host", sys.executable, "-c", sink_script])
        deadline = time.monotonic() + 5
        while not sink_ready.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        port = sink_ready.read_text().strip()
        before = interface_bytes("tx")
        conn_proc = subprocess.run(
            argv("client", "paxri", "connect", "host", f"127.0.0.1:{port}"),
            input=source.read_bytes()[:pipe_bytes],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=20, check=True,
        )
        assert sink.wait(5) == 0
        normal, alternate = [a - b for a, b in zip(interface_bytes("tx"), before)]
        assert alternate >= pipe_bytes and normal < pipe_bytes / 2, (normal, alternate)
        print("PASS connect: forwarded TCP stream transparently used the auxiliary path", flush=True)

        # Idle retirement: auxiliary connection closes after IDLE (~30s) while shell survives.
        deadline = time.monotonic() + 45
        while len(paths()) > 1 and time.monotonic() < deadline:
            time.sleep(.5)
        assert [p["connection_id"] for p in paths()] == [primary_id]
        shell_echo(19)
        print("PASS idle: auxiliary retired and original shell still responsive", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "mode",
        choices=("faster", "download", "slower", "asymmetric", "overflow", "revoke", "disabled", "shared"),
    )
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not args.inside:
        subprocess.run(["unshare", "--user", "--map-root-user", "--mount", "--net", "--pid",
                        "--fork", "--mount-proc", sys.executable, __file__, "--inside",
                        *sys.argv[1:]], check=True)
        return
    with tempfile.TemporaryDirectory(prefix="paxri-paths-") as tmp, contextlib.ExitStack() as stack:
        check(args.mode, args.bin_dir.resolve(), Path(tmp), stack)


if __name__ == "__main__":
    main()
