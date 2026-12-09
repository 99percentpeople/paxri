#!/usr/bin/env python3
"""Check passive auxiliary admission with real traffic in isolated Linux namespaces."""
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


MODES = ("passive", "download", "slower", "asymmetric", "simultaneous",
         "revoke", "disabled", "shared")


def run(*args, timeout=20, **kwargs):
    return subprocess.check_output(args, stderr=subprocess.PIPE, text=True, timeout=timeout, **kwargs)


def network(mode):
    run("mount", "--make-rprivate", "/")
    run("mount", "-t", "tmpfs", "tmpfs", "/run")
    for node in ("client", "host"):
        run("ip", "netns", "add", node)
        run("ip", "-n", node, "link", "set", "lo", "up")
    primary_delay = 25 if mode == "simultaneous" else 5
    alt_rate = 8 if mode == "slower" else 150
    alt_delay = 40 if mode == "simultaneous" else 30
    links = [(0, 20, primary_delay)]
    if mode != "shared":
        links.append((1, alt_rate, alt_delay))
    for index, rate, delay in links:
        dev = f"route{index}"
        run("ip", "link", "add", dev, "netns", "client", "type", "veth",
            "peer", "name", dev, "netns", "host")
        for host, node in enumerate(("client", "host"), 1):
            # Shared mode deliberately puts both addresses on ONE physical interface.
            subnets = (0, 1) if mode == "shared" else (index,)
            for subnet in subnets:
                run("ip", "-n", node, "addr", "add", f"198.18.{subnet}.{host}/30", "dev", dev)
            run("ip", "-n", node, "link", "set", dev, "up")
            # Veth devices need explicit gateway metadata to model eligible Ethernet NICs.
            run("ip", "-n", node, "route", "add", "default",
                "via", f"198.18.{index}.{3 - host}", "dev", dev,
                "metric", str(100 + index * 100))
            prefix = ("ip", "netns", "exec", node)
            run(*prefix, "ethtool", "-K", dev, "tso", "off", "gso", "off", "gro", "off",
                "tx-udp-segmentation", "off")
            egress = 8 if mode == "asymmetric" and index == 1 and node == "host" else rate
            run(*prefix, "tc", "qdisc", "add", "dev", dev, "root", "netem",
                "delay", f"{delay}ms", "rate", f"{egress}mbit", "limit", "500")


def check(mode, binaries, root, stack, snapshots):
    network(mode)
    for key in ("XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
        folder = root / key
        folder.mkdir(mode=0o700)
        os.environ[key] = str(folder)
    os.environ["SHELL"] = "/bin/sh"
    os.environ.setdefault("RUST_LOG", "info,paxri_native::gateway::bulk=debug")

    def argv(node, program, *args):
        return ["ip", "netns", "exec", node, "unshare", "--user", "--map-user", "1000",
                "--map-group", "1000", "--", binaries / program, "--ipc", root / f"{node}.sock", *args]

    def cli(node, *args, timeout=20):
        return run(*argv(node, "paxri", *args), timeout=timeout)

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
    snapshots["client"] = info
    snapshots["host"] = json.loads(cli("host", "status", "client", "--json"))
    primary = info["connections"][0]
    assert primary["address"].startswith("198.18." if mode == "shared" else "198.18.0.")
    primary_id = primary["connection_id"]
    deadline = time.monotonic() + 3
    while not info.get("capabilities") and time.monotonic() < deadline:
        time.sleep(.05)
        info = json.loads(cli("client", "status", "host", "--json"))
    assert (info.get("capabilities") or {}).get("bulk_paths", False) == (mode != "disabled")

    def paths():
        snapshots["client"] = json.loads(cli("client", "status", "host", "--json", timeout=3))
        current = snapshots["client"]["connections"]
        assert current and current[0]["connection_id"] == primary_id, current
        assert len(current) <= 2, f"duplicate auxiliary connections: {current}"
        assert current[0]["address"].startswith(
            "198.18." if mode == "shared" else "198.18.0."
        ), current
        if len(current) == 2:
            assert current[1]["address"].startswith("198.18.1."), current
        return current

    def interface_bytes(direction):
        devs = ("route0",) if mode == "shared" else ("route0", "route1")
        return [
            json.loads(run("ip", "-n", "client", "-j", "-s", "link", "show", dev))
            [0]["stats64"][direction]["bytes"] for dev in devs
        ]

    def delta(direction, before):
        return [a - b for a, b in zip(interface_bytes(direction), before)]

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
    payload = os.urandom((64 if mode == "revoke" else 8) * 1024 * 1024)
    source = root / "source.bin"
    source.write_bytes(payload)
    digest = hashlib.sha256(payload).digest()
    destination = root / "received.bin"
    download = mode in ("download", "asymmetric")
    counter = "rx" if download else "tx"

    # A large real file keeps its original primary stream alive throughout offload checks.
    # It is sparse on disk, but paxri still transfers every byte; there is no test-probe API.
    load_source = root / "primary-load.bin"
    with load_source.open("wb") as file:
        file.truncate(256 * 1024 * 1024)
    loads = []

    def start_load(receive):
        dest = root / f"primary-load-{len(loads)}.bin"
        operands = [f"host:{load_source}", dest] if receive else [load_source, f"host:{dest}"]
        proc = spawn(argv("client", "paxri", "cp", "-q", *operands), stderr=subprocess.PIPE)
        loads.append(proc)

    def loads_running():
        for proc in loads:
            assert proc.poll() is None, ("primary workload ended prematurely", proc.stderr.read())

    def stop_loads():
        for proc in loads:
            if proc.poll() is None:
                proc.terminate()
        for proc in loads:
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        deadline = time.monotonic() + 12
        quiet_since = None
        while True:
            current = paths()
            pending = any(p.get("streams", {}).get("files") for p in current)
            pending |= any(sum(p.get("streams", {}).values()) for p in current[1:])
            now = time.monotonic()
            if pending:
                quiet_since = None
            elif quiet_since is None:
                quiet_since = now
            elif now - quiet_since >= 2.5:
                return
            assert now < deadline, "workload did not drain through multiple passive windows"
            time.sleep(.1)

    before_setup_tx = interface_bytes("tx")
    before_setup_rx = interface_bytes("rx")
    primary_before_load = paths()[0]["traffic"]
    start_load(download)
    if mode == "simultaneous":
        start_load(True)

    # Both initial streams must be on primary before any auxiliary payload assertions.
    deadline = time.monotonic() + 10
    while True:
        loads_running()
        current = paths()
        assert not any(p.get("streams", {}).get("files") for p in current[1:]), (
            "initial workload escaped primary; fixture is not testing passive offload", current
        )
        traffic = current[0]["traffic"]
        directions = ("sent_bytes", "received_bytes") if mode == "simultaneous" else (
            ("received_bytes",) if download else ("sent_bytes",)
        )
        moved = all(traffic[key] - primary_before_load[key] >= 64 * 1024 for key in directions)
        if current[0].get("streams", {}).get("files") == len(loads) and moved:
            break
        assert time.monotonic() < deadline, ("initial primary workload was not established", current)
        time.sleep(.1)

    if mode in ("disabled", "shared"):
        # Keep real load active long enough to cover multiple sustained-pressure windows.
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            loads_running()
            assert len(paths()) == 1, paths()
            time.sleep(.2)
        small = root / "small.bin"
        small.write_bytes(payload[:1024 * 1024])
        cli("client", "cp", "-q", small, f"host:{destination}")
        assert hashlib.sha256(destination.read_bytes()).digest() == hashlib.sha256(small.read_bytes()).digest()
        shell_echo(11)
        stop_loads()
        assert len(paths()) == 1
        print(f"PASS {mode}: sustained traffic kept one primary; file hash and terminal passed", flush=True)
        return

    aux_id = None
    deadline = time.monotonic() + (45 if mode == "simultaneous" else 30)
    while aux_id is None:
        loads_running()
        current = paths()
        assert time.monotonic() < deadline, f"no auxiliary under sustained load: {current}"
        if len(current) == 2:
            aux_id = current[1]["connection_id"]
            break
        time.sleep(.1)
    if mode == "simultaneous":
        # The responder installs after sending its commit acknowledgement;
        # the initiator installs after receiving it. A snapshot of the first
        # installed side need not mean the other side is already installed.
        commit_deadline = time.monotonic() + 3
        while True:
            loads_running()
            snapshots["host"] = json.loads(cli("host", "status", "client", "--json"))
            host_paths = snapshots["host"]["connections"]
            current = paths()
            assert len(current) == 2 and current[1]["connection_id"] == aux_id, current
            if len(host_paths) == 2:
                break
            assert len(host_paths) == 1 and time.monotonic() < commit_deadline, host_paths
            time.sleep(.05)
        assert host_paths[0].get("streams", {}).get("files") == 2, host_paths
        assert not host_paths[1].get("streams", {}).get("files"), host_paths

    # Setup must stay control-only. No application has used route1 yet.
    setup_bytes = delta("tx", before_setup_tx)[1] + delta("rx", before_setup_rx)[1]
    assert setup_bytes < 512 * 1024, f"auxiliary setup sent bulk payload: {setup_bytes} bytes"
    shell_echo(11)
    loads_running()

    before = interface_bytes(counter)
    operands = [f"host:{source}", destination] if download else [source, f"host:{destination}"]
    transfer = spawn(argv("client", "paxri", "cp", "-q", *operands), stderr=subprocess.PIPE)
    deadline = time.monotonic() + 60
    checked_shell = False
    while transfer.poll() is None:
        loads_running()
        assert time.monotonic() < deadline, "file copy timed out"
        current = paths()
        assert len(current) == 2 and current[1]["connection_id"] == aux_id, current
        if current[1].get("streams", {}).get("files") and not checked_shell:
            assert current[0].get("streams", {}).get("files"), current
            assert current[0].get("streams", {}).get("terminal"), current
            if mode == "revoke":
                # Revoke immediately once the auxiliary stream is visible. Waiting for a
                # shell round trip here could let the entire file finish first.
                cli("client", "pair", "remove", "host")
                assert transfer.wait(12) != 0
                assert not destination.exists()
                print("PASS revoke: pairing removal interrupted the active auxiliary file", flush=True)
                return
            shell_echo(13)
            checked_shell = True
        time.sleep(.08)
    assert mode != "revoke", "file finished before revocation could be exercised"
    assert transfer.returncode == 0, transfer.stderr.read()
    assert hashlib.sha256(destination.read_bytes()).digest() == digest
    normal, alternate = delta(counter, before)
    assert normal > 0 and alternate >= len(payload), (normal, alternate)
    shell_echo(17)
    print(f"PASS {mode}: real file used route1 while primary stayed busy; SHA-256 matched", flush=True)

    if mode == "passive":
        # Let auxiliary pressure release after the file finishes; primary load continues.
        time.sleep(2)
        loads_running()
        before = interface_bytes("rx")
        pipe_proc = subprocess.run(
            argv("client", "paxri", "exec", "--pipe", "host", "--",
                 "head", "-c", str(len(payload)), str(source)),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=20, check=True,
        )
        assert hashlib.sha256(pipe_proc.stdout).digest() == digest
        assert delta("rx", before)[1] >= len(payload)
        print("PASS pipe: real exec --pipe payload used the auxiliary under primary pressure", flush=True)

        time.sleep(2)
        loads_running()
        sink_ready = root / "sink.port"
        sink_script = (
            "import hashlib, socket; "
            "s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(1); "
            f"open({str(sink_ready)!r}, 'w').write(str(s.getsockname()[1])); "
            "c, _ = s.accept(); digest = hashlib.sha256()\n"
            "while True:\n"
            " data = c.recv(65536)\n"
            " if not data: break\n"
            " digest.update(data)\n"
            f"assert digest.hexdigest() == {digest.hex()!r}, digest.hexdigest()\n"
        )
        sink = spawn(["ip", "netns", "exec", "host", sys.executable, "-c", sink_script],
                     stderr=subprocess.PIPE)
        deadline = time.monotonic() + 5
        while True:
            assert sink.poll() is None, sink.stderr.read()
            port = sink_ready.read_text().strip() if sink_ready.exists() else ""
            if port.isdigit():
                break
            assert time.monotonic() < deadline, "TCP fixture did not become ready"
            time.sleep(.05)
        before = interface_bytes("tx")
        subprocess.run(
            argv("client", "paxri", "connect", "host", f"127.0.0.1:{port}"),
            input=payload, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=20, check=True,
        )
        assert sink.wait(5) == 0, sink.stderr.read()
        assert delta("tx", before)[1] >= len(payload)
        print("PASS connect: forwarded payload and hash passed on auxiliary route1", flush=True)

    # Ending primary demand must change admission, even while the auxiliary still exists.
    stop_loads()
    current = paths()
    assert len(current) == 2 and current[1]["connection_id"] == aux_id, current
    quiet_source = root / "quiet-source.bin"
    quiet_payload = payload[:512 * 1024]
    quiet_source.write_bytes(quiet_payload)
    quiet_destination = root / "quiet-received.bin"
    before = interface_bytes(counter)
    operands = [f"host:{quiet_source}", quiet_destination] if download else [
        quiet_source, f"host:{quiet_destination}"]
    cli("client", "cp", "-q", *operands)
    assert quiet_destination.read_bytes() == quiet_payload
    normal, alternate = delta(counter, before)
    assert normal >= len(quiet_payload) and alternate < len(quiet_payload) / 4, (normal, alternate)
    shell_echo(19)
    print("PASS recovery: after primary pressure released, a new file stayed on primary", flush=True)

    if mode == "passive":
        deadline = time.monotonic() + 45
        while len(paths()) > 1 and time.monotonic() < deadline:
            time.sleep(.5)
        assert [p["connection_id"] for p in paths()] == [primary_id]
        shell_echo(23)
        print("PASS idle: auxiliary retired; original primary and terminal survived", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=MODES)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not args.inside:
        subprocess.run(["unshare", "--user", "--map-root-user", "--mount", "--net", "--pid",
                        "--fork", "--mount-proc", sys.executable, __file__, "--inside",
                        *sys.argv[1:]], check=True)
        return
    with tempfile.TemporaryDirectory(prefix="paxri-paths-") as tmp, contextlib.ExitStack() as stack:
        root = Path(tmp)
        binaries = args.bin_dir.resolve()
        snapshots = {}
        try:
            check(args.mode, binaries, root, stack, snapshots)
        except Exception:
            # Only temporary fixture logs and peer status are printed; never config or keys.
            for node, peer in (("client", "host"), ("host", "client")):
                if (root / f"{node}.sock").exists():
                    try:
                        snapshots[node] = json.loads(run(
                            "ip", "netns", "exec", node, "unshare", "--user",
                            "--map-user", "1000", "--map-group", "1000", "--",
                            binaries / "paxri", "--ipc", root / f"{node}.sock",
                            "status", peer, "--json", timeout=3,
                        ))
                    except (subprocess.SubprocessError, ValueError):
                        pass
                print(f"FAIL {args.mode}: last {node} peer status", file=sys.stderr)
                print(json.dumps(snapshots.get(node), indent=2)[-16384:], file=sys.stderr)
                log = root / f"{node}.log"
                if log.exists():
                    with log.open("rb") as file:
                        file.seek(max(0, log.stat().st_size - 16384))
                        print(f"FAIL {args.mode}: {node} gateway log tail", file=sys.stderr)
                        print(file.read().decode(errors="replace"), file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
