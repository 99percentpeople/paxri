#!/usr/bin/env python3
"""Exercise the installed CLI and two real gateways without any public infrastructure."""
import argparse
import asyncio
import contextlib
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import socketserver
import struct
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time


def file_snapshot(path):
    return path.read_bytes(), path.stat().st_mtime_ns


@contextlib.contextmanager
def state_database(root):
    with contextlib.closing(sqlite3.connect(root / "state.db")) as db, db:
        yield db


def state_value(root, query, parameters):
    with state_database(root) as db:
        row = db.execute(query, parameters).fetchone()
        return row[0] if row else None


class Target(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.sendall(b"ready\n")
        with self.request.makefile("rb") as source:
            data = source.read()
        self.request.sendall(data[::-1])


class TargetServer(socketserver.ThreadingTCPServer):
    daemon_threads = True


class StreamingEcho(socketserver.BaseRequestHandler):
    def handle(self):
        while block := self.request.recv(8192):
            self.request.sendall(block)


class FinishFirst(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.sendall(b"greeting")
        self.request.shutdown(socket.SHUT_WR)
        with self.request.makefile("rb") as reader:
            if reader.read() == b"after EOF":
                self.server.received.set()


async def check_remote_eof(command):
    process = await asyncio.create_subprocess_exec(
        *command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert await asyncio.wait_for(process.stdout.read(), 10) == b"greeting"
        process.stdin.write(b"after EOF")
        await process.stdin.drain()
        process.stdin.close()
        assert await asyncio.wait_for(process.wait(), 10) == 0, await process.stderr.read()
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()


async def check_foreground_probe(cli):
    with tempfile.TemporaryDirectory(prefix="paxri probe ") as directory:
        root = Path(directory)
        keys = {name: root / (name + ".key") for name in ("listener", "sender")}
        ids = {name: subprocess.check_output([cli, "identity", key], text=True).strip()
               for name, key in keys.items()}

        def args(name, peer):
            config = root / (name + ".toml")
            config.write_text(f'version=1\n[peers.other]\nendpoint_id="{ids[peer]}"\n')
            return ["--key", keys[name], "--config", config, "--peer", "other", "--no-relay"]

        server = await asyncio.create_subprocess_exec(
            cli, "probe", "listen", *args("listener", "sender"), stdout=asyncio.subprocess.PIPE)
        try:
            line = await asyncio.wait_for(server.stdout.readline(), 30)
            assert line.startswith(b"ticket="), line
            ticket = line.decode().strip().removeprefix("ticket=")
            client = await asyncio.create_subprocess_exec(
                cli, "--ipc", str(root / "unused.sock"), "probe", "connect", *args("sender", "listener"),
                "--ticket", ticket, "--count", "2", stdout=asyncio.subprocess.PIPE)
            try:
                out, _ = await asyncio.wait_for(client.communicate(), 45)
                samples = [line.split()[0] for line in out.splitlines()]
                assert client.returncode == 0 and samples == [b"seq=1", b"seq=2"], out
            finally:
                if client.returncode is None:
                    client.kill()
                    await client.wait()
            server.send_signal(signal.SIGINT)
            assert await asyncio.wait_for(server.wait(), 15) == 0
        finally:
            if server.returncode is None:
                server.kill()
                await server.wait()
        print("PASS: standalone direct probe returned two echoes and stopped on Ctrl-C")


def check_native_terminal(root, keys, call, start, cli, ipc, wait):
    import errno
    import fcntl
    import re
    import select
    import signal
    import termios

    # The client knows the host address, but the host has not approved the client yet.
    (root / "host.toml").write_text('version=1\ndevice_name="host"\n')
    host_process, host = start("host")
    (root / "client.toml").write_text(
        f'version=1\ndevice_name="client"\n[peers.host]\nendpoint_id="{keys["host"]}"\n'
        f'ticket="{host["ticket"]}"\n')
    client_process, _ = start("client")

    @contextlib.contextmanager
    def session(*command):
        master, slave = os.openpty()
        mode = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 31, 89, 0, 0))
        child = subprocess.Popen([cli, "--ipc", ipc("client"), *(command or ("shell", "host"))],
                                 stdin=slave, stdout=slave, stderr=slave)
        try:
            yield child, master, slave
            if child.poll() is not None:
                assert termios.tcgetattr(slave) == mode, "CLI did not restore the terminal"
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            os.close(master)
            os.close(slave)

    def read_until(fd, pattern):
        data = bytearray()
        end = time.monotonic() + 15
        while time.monotonic() < end:
            if not select.select([fd], [], [], max(0, end - time.monotonic()))[0]:
                break
            try:
                block = os.read(fd, 32768)
            except OSError as e:
                if e.errno == errno.EIO:
                    break
                raise
            if not block:
                break
            data.extend(block)
            if match := re.search(pattern, data, re.DOTALL):
                return match
        raise AssertionError(f"missing {pattern!r} in {data[-600:]!r}")

    def ready(slave):
        end = time.monotonic() + 12
        while termios.tcgetattr(slave)[3] & termios.ICANON:
            assert time.monotonic() < end, "CLI never entered raw mode"
            time.sleep(.02)

    # Local shells need no approved pairing or network connection.
    assert not host["peers"] and host["local_shell"]
    assert call("host", "shell", "--list") == "No sessions on this computer"
    assert "default" in call("client", "shell", "--list-shells")
    with session("shell", "--shell", "/bin/sh") as (child, fd, slave):
        ready(slave)
        os.write(fd, b"""v=kept; printf 'LOCAL[%s]\\n' "$(stty size)"\r""")
        read_until(fd, rb"LOCAL\[31 89\]")
        os.write(fd, b"~.")
        assert child.wait(10) == 0
    local_key, = local_request(root, "client", "local_terminal", action="List")
    assert local_key["number"] == 1

    call("client", "pair", "join", call("host", "pair", "code"))
    pending = wait("host", lambda s: s["pairing"]["incoming"])
    assert not pending["peers"] and pending["pairing"]["incoming"][0]["device_id"] == keys["client"]
    with session() as (child, _, _):
        assert child.wait(14) != 0
    marker = root / "exec-ran"
    with session("exec", keys["host"][:8], "--", "touch", str(marker)) as (child, _, _):
        assert child.wait(14) != 0
        assert not marker.exists()
    with session("exec", "--pipe", "host", "--", "touch", str(marker)) as (child, _, _):
        assert child.wait(14) != 0 and not marker.exists()
    call("host", "pair", "accept", keys["client"])
    wait("client", lambda s: s["pairing"]["message"] == "Paired with host.")
    wait("host", lambda s: s["peer_connections"].get("client"))
    assert call("host", "exec", keys["client"][:8].upper(), "--", "printf", "paired") == "paired"
    # The paired host cannot see or end the client's own shell, even with the exact key.
    assert local_request(root, "host", "managed_terminal", peer="client", action="List") == []
    with local_stream(root, "host", "managed_terminal", peer="client", action={"End": local_key}) as result:
        assert "Session has ended" in result["Err"], result
    with session("shell", "--attach", "1") as (child, fd, slave):
        ready(slave)
        os.write(fd, b"""printf 'RESTORED[%s]\\n' "$v"; exit 19\r""")
        read_until(fd, rb"RESTORED\[kept\]")
        assert child.wait(10) == 19
    assert local_request(root, "client", "local_terminal", action="List") == []
    # Launch the foreground program directly, including an empty argument and a literal shell metacharacter.
    screen = r"""
import os, sys, time, tty
assert all(os.isatty(n) for n in (0, 1, 2)) and os.environ['TERM'] == 'xterm-256color'
assert os.environ['COLORTERM'] == 'truecolor' and 'NO_COLOR' not in os.environ
assert sys.argv[1:] == ['two words', '', '-x', '$HOME']
assert os.get_terminal_size() == (89, 31)
tty.setraw(0)
os.write(1, b'\x1b[?1049h\x1b[6n')
assert sys.stdin.buffer.read(9) == b'\x1b[5;7R\x1b[A'
end = time.monotonic() + 8
while os.get_terminal_size() != (121, 42):
    assert time.monotonic() < end
    time.sleep(.02)
os.write(2, b'resized\x1b[?1049l')
sys.exit(37)
"""
    with session("exec", "host", "--", sys.executable, "-c", screen, "two words", "", "-x", "$HOME") as (child, fd, slave):
        ready(slave)
        read_until(fd, re.escape(b"\x1b[?1049h\x1b[6n"))
        os.write(fd, b"\x1b[5;7R\x1b[A")
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 42, 121, 0, 0))
        child.send_signal(signal.SIGWINCH)
        read_until(fd, re.escape(b"resized\x1b[?1049l"))
        assert child.wait(12) == 37
    captured = subprocess.run([cli, "--ipc", ipc("client"), "exec", "host", "-c",
                               "test -t 0 && test -t 1 && test -t 2 || exit 2; stty -echo -icanon min 1; "
                               "printf '\\033[6n'; reply=$(dd bs=1 count=6 2>/dev/null); "
                               "test \"$reply\" = \"$(printf '\\033[1;1R')\" || exit 3; "
                               "printf output; printf error >&2; exit 17"],
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=12)
    assert (captured.returncode, captured.stdout, captured.stderr) == (17, b"\x1b[6noutputerror", b""), captured
    with session() as (child, fd, slave):
        ready(slave)
        os.write(fd, b"""paxri status >/dev/null && printf 'TOOLS[%s]\\n' "$PAXRI_CALLER_ID"\r""")
        read_until(fd, re.escape(f"TOOLS[{keys['client']}]".encode()))
        with session("shell", keys["host"][:8]) as (second, second_fd, second_slave):
            ready(second_slave)
            assert call("host", "exec", "client", "--", "printf", "reverse") == "reverse"
            for node, peer in (("client", "host"), ("host", "client")):
                links = json.loads(call(node, "status", peer, "--check", "--json"))["connections"]
                assert len(links) == 1 and links[0]["streams"]["terminal"] == 2, links
            os.write(second_fd, b"exit 13\r")
            assert second.wait(10) == 13
        query = b"""test -t 0 && printf 'PTY[%s]\\n' "$(stty size)"\r"""
        os.write(fd, query)
        read_until(fd, rb"PTY\[31 89\]")
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 42, 121, 0, 0))
        child.send_signal(signal.SIGWINCH)
        os.write(fd, b"""while [ "$(stty size)" != "42 121" ]; do sleep .05; done; printf 'SIZE=%s\\n' "$(stty size)"\r""")
        read_until(fd, b"SIZE=42 121")
        os.write(fd, b"sh -c 'echo starting-$$; exec sleep 60'\r")
        read_until(fd, rb"starting-\d+")
        os.write(fd, b"\x03")
        os.write(fd, b"printf 'signal-%s\\n' returned\r")
        read_until(fd, b"signal-returned")
        os.write(fd, b"printf 'last-%s\\n' output; exit 23\r")
        read_until(fd, b"last-output")
        assert child.wait(12) == 23

    @contextlib.contextmanager
    def managed(action):
        with socket.socket(socket.AF_UNIX) as stream:
            stream.settimeout(6)
            stream.connect(ipc("client"))
            request = json.dumps(dict(version=1, command="managed_terminal", peer="host", action=action)).encode()
            stream.sendall(struct.pack(">I", len(request)) + request)
            with stream.makefile("rb") as reader:
                length, = struct.unpack(">I", reader.read(4))
                result = json.loads(reader.read(length))["result"]
                assert "Ok" in result, result
                yield stream, reader, result["Ok"]

    def directory():
        with managed("List") as (_, _, entries):
            return entries

    # The host selects new shells. Scripts keep the gateway's normal shell.
    if os.access("/bin/bash", os.X_OK):
        changed = local_request(root, "host", "set_gateway", change={"shell": "bash"})
        assert changed["default_shell"] == "bash"
        assert call("client", "exec", "--pipe", "host", "-c", 'printf %s "$SHELL"') == "/bin/sh"
        with session() as (child, fd, slave):
            ready(slave)
            os.write(fd, b"""printf 'HOST[%s,%s]\\n' "$SHELL" "$BASH_VERSION"\r""")
            read_until(fd, rb"HOST\[/bin/bash,\d+\.")
            custom = root / "my $shell"
            custom.symlink_to("/bin/sh")
            updated = local_request(root, "host", "set_gateway", change={"shell": str(custom)})
            assert updated["default_shell"] == str(custom)
            os.write(fd, b"""printf 'STILL[%s]\\n' "$BASH_VERSION"; exit\r""")
            read_until(fd, rb"STILL\[\d+\.")
            assert child.wait(10) == 0
        with session() as (child, fd, slave):
            ready(slave)
            os.write(fd, b"""printf 'CUSTOM[%s]\\n' "$SHELL"; exit\r""")
            read_until(fd, re.escape(f"CUSTOM[{custom}]".encode()))
            assert child.wait(10) == 0
        def save_profile(previous=None, profile=None, select=False):
            change = dict(previous=previous, profile=profile, select=select)
            return local_request(root, "host", "set_gateway", change={"shell_profile": change})

        work = dict(name="Work", path=str(custom))
        assert save_profile(profile=work)["shell_profiles"] == {"Work": str(custom)}
        # Only the host knows this profile. Deleting it cannot change an existing process.
        inventory = call("client", "shell", "host", "--list-shells")
        assert "Work" in inventory and str(custom) in inventory and "bash" in inventory, inventory
        assert "Work" not in call("client", "shell", "--list-shells")
        with session("shell", "host", "--shell", "not-a-shell") as (child, fd, _):
            assert child.wait(12) != 0
            read_until(fd, b"Unknown shell")
        assert directory() == []
        with session("shell", "host", "--shell", "bash") as (child, fd, slave):
            ready(slave)
            os.write(fd, b"""printf 'ONCE[%s]\\n' "$BASH_VERSION"; exit\r""")
            read_until(fd, rb"ONCE\[\d+\.")
            assert child.wait(10) == 0
        assert json.loads(call("host", "status", "--json"))["default_shell"] == str(custom)
        with session("shell", "host", "--shell", "Work") as (child, fd, slave):
            ready(slave)
            os.write(fd, b"""v=selected; printf 'WORK[%s]\\n' "$SHELL"\r""")
            read_until(fd, re.escape(f"WORK[{custom}]".encode()))
            os.write(fd, b"~.")
            assert child.wait(10) == 0
        selected, = directory()
        renamed = dict(name="New name", path="/bin/bash")
        updated = save_profile(work, renamed)
        assert updated["shell_profiles"] == {"New name": "/bin/bash"}
        assert updated["default_shell"] == "/bin/bash"
        with session("shell", "host", "--attach", str(selected["number"])) as (child, fd, slave):
            ready(slave)
            os.write(fd, b"""printf 'RESUME[%s,%s]\\n' "$v" "$SHELL"; exit\r""")
            read_until(fd, re.escape(f"RESUME[selected,{custom}]".encode()))
            assert child.wait(10) == 0
        with session() as (child, fd, slave):
            ready(slave)
            os.write(fd, b"""printf 'PROFILE[%s]\\n' "$BASH_VERSION"\r""")
            read_until(fd, rb"PROFILE\[\d+\.")
            updated = save_profile(renamed)
            assert updated["shell_profiles"] == {} and updated["default_shell"] == "default"
            os.write(fd, b"""printf 'KEPT[%s]\\n' "$BASH_VERSION"; exit\r""")
            read_until(fd, rb"KEPT\[\d+\.")
            assert child.wait(10) == 0
        custom.unlink()

    size = dict(rows=31, cols=89)
    with session() as (child, fd, slave):
        ready(slave)
        os.write(fd, b"""v=kept; printf 'shell-pid=%s\\n' "$$"\r""")
        pid = int(read_until(fd, rb"shell-pid=(\d+)").group(1))
        key, = directory()
        with managed({"Forwarding": key}) as (_, _, features):
            assert features == {"agent": False, "x11": False}
        child.terminate()
        child.wait(10)
    assert Path(f"/proc/{pid}").exists()
    assert directory() == [key]
    with managed({"Attach": [key, size]}) as (stream, reader, _):
        length, = struct.unpack(">I", reader.read(4))
        assert f"shell-pid={pid}".encode() in reader.read(length)
        command = b"""printf 'resumed=%s,%s\\n' "$$" "$v"; sh -c 'echo job-pid=$$; exec sleep 600'\r"""
        stream.sendall(struct.pack(">BH", 1, len(command)) + command)
        output = bytearray()
        while b"job-pid=" not in output or not re.search(rb"job-pid=(\d+)\r?\n", output):
            assert reader.read(1) == b"\x01"
            length, = struct.unpack(">H", reader.read(2))
            output.extend(reader.read(length))
        assert f"resumed={pid},kept".encode() in output
        job = int(re.search(rb"job-pid=(\d+)\r?\n", output).group(1))

    with session("exec", "host", "-c", 'printf "exec-pid=%s\\n" "$$"; exec sleep 60') as (cmd, cmd_fd, _):
        command_pid = int(read_until(cmd_fd, rb"exec-pid=(\d+)").group(1))
        client_process.terminate()
        client_process.wait(10)
        assert cmd.wait(10) != 0

    def wait_gone(pids):
        end = time.monotonic() + 8
        while any(Path(f"/proc/{p}").exists() for p in pids):
            assert time.monotonic() < end, f"process still running: {pids}"
            time.sleep(.05)

    wait_gone([command_pid])
    assert all(Path(f"/proc/{p}").exists() for p in (pid, job))
    start("client")
    call("client", "status", "host", "--check")
    assert directory() == [key]
    with managed({"End": key}):
        pass
    assert directory() == []
    wait_gone([pid, job])
    # Closing the drawing surface and requesting End are different on the wire.
    with managed({"Create": [key, size]}) as (stream, reader, _):
        assert reader.read(4) == bytes(4)
        stream.sendall(struct.pack(">BI", 3, 0))
        while (kind := reader.read(1)) == b"\x01":
            length, = struct.unpack(">H", reader.read(2))
            reader.read(length)
        assert kind == b"\x03" and reader.read(4) == bytes(4)
    assert not directory()
    with managed({"Create": [key, size]}) as (stream, reader, _):
        assert reader.read(4) == bytes(4)
        command = b"sleep 0.3; sleep 5 & exit 17\r"
        stream.sendall(struct.pack(">BH", 1, len(command)) + command)
        # Ensure the host received the command before detaching the socket.
        assert reader.read(1) == b"\x01"
        length, = struct.unpack(">H", reader.read(2))
        pending = reader.read(length)
        while command.rstrip() not in pending:
            assert reader.read(1) == b"\x01"
            length, = struct.unpack(">H", reader.read(2))
            pending += reader.read(length)
    deadline = time.monotonic() + 3
    while directory():
        assert time.monotonic() < deadline, "background job held an exited shell open"
        time.sleep(.05)
    assert host_process.poll() is None
    print("Native PTYs passed detach, replay, shell state, peer reconnect, explicit end and process cleanup checks.")


async def check_pair_listener(root, cli):
    # Separate directories give each temporary device its own stable key and SQLite state.
    def device(name):
        directory = root / name
        directory.mkdir(mode=0o700)
        profile = directory / "config.toml"
        profile.write_text(f'version=1\ndevice_name="{name}"\n[network]\nrelay_urls=[]\ndirectory_urls=[]\n')
        return [cli, "--oneshot", "--profile", str(profile), "pair"]

    issuer, alice, bob = [device(name) for name in ("Issuer", "Alice", "Bob")]
    children = []
    async def start(*args):
        proc = await asyncio.create_subprocess_exec(*args, stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        children.append(proc)
        return proc

    async def finish(proc, success=True):
        out, err = await asyncio.wait_for(proc.communicate(), 40)
        assert (proc.returncode == 0) == success, err
        return out.strip(), err

    async def read_code(proc):
        line = await asyncio.wait_for(proc.stdout.readline(), 35)
        assert line.startswith(b"paxri1."), "listener exited before printing an invitation"
        return line.strip()

    async def prompt(proc):
        await asyncio.wait_for(proc.stderr.readuntil(b"[y/N] "), 22)

    try:
        code, _ = await finish(await start(*issuer, "code"))
        sql = "SELECT expires_at_ms FROM pairing_invitations WHERE profile=?"
        deadline = state_value(root / "Issuer", sql, (b"config.toml",))
        listener = await start(*issuer, "listen")
        assert await read_code(listener) == code
        assert state_value(root / "Issuer", sql, (b"config.toml",)) == deadline
        # A rejected request does not use the default one-device allowance.
        join = await start(*alice, "join", code.decode())
        await prompt(listener)
        listener.stdin.write(b"n\n")
        _, err = await finish(join, False)
        assert b"declined" in err and listener.returncode is None
        join = await start(*alice, "join", code.decode())
        await prompt(listener)
        assert join.returncode is None
        listener.stdin.write(b"yes\n")
        assert (await finish(join))[0] == b"Paired with Issuer."
        await finish(listener)
        assert "[peers.Alice]" in (root / "Issuer/config.toml").read_text()

        fresh, _ = await finish(await start(*issuer, "refresh"))
        assert fresh != code
        listener = await start(*issuer, "listen", "--auto-accept", "--max-devices", "2", "--timeout", "45")
        assert await read_code(listener) == fresh
        _, err = await finish(await start(*bob, "join", code.decode()), False)
        assert b"expired" in err
        for device_args in (alice, alice, bob):
            assert (await finish(await start(*device_args, "join", fresh.decode())))[0] == b"Paired with Issuer."
        await finish(listener)
        assert "[peers.Bob]" in (root / "Issuer/config.toml").read_text()

        listener = await start(*issuer, "listen", "--timeout", "2")
        assert await read_code(listener) == fresh
        _, err = await finish(listener, False)
        assert b"timed out" in err
        assert (await finish(await start(*issuer, "code")))[0] == fresh

        # Keep stdin open at a manual prompt: the time limit also covers operator input.
        listener = await start(*issuer, "listen", "--timeout", "4")
        code_for_wait = await read_code(listener)
        waiting = await start(*device("Waiting"), "join", code_for_wait.decode())
        await prompt(listener)
        await asyncio.wait_for(listener.wait(), 12)
        _, err = await finish(listener, False)
        assert b"timed out" in err and "[peers.Waiting]" not in (root / "Issuer/config.toml").read_text()
        if waiting.returncode is None:
            waiting.kill()
        await waiting.communicate()

        # A resident listener can take over the exact invitation from a terminated one-shot.
        directory = root / "Issuer"
        ipc = str(directory / "ipc") if os.name != "nt" else f"listen-{root.name}"
        gateway = Path(cli).with_name("paxri-gateway" + (".exe" if os.name == "nt" else ""))
        daemon = await start(str(gateway), "--no-relay", "--config", str(directory / "config.toml"),
                             "--key", str(directory / "device.key"), "--ipc", ipc)
        for _ in range(100):
            status = await start(cli, "--ipc", ipc, "status", "--json")
            out, _ = await status.communicate()
            if daemon.returncode is not None:
                raise AssertionError((await daemon.stderr.read()).decode())
            if status.returncode == 0:
                break
            await asyncio.sleep(.1)
        else:
            raise AssertionError("Resident issuer did not start")
        assert json.loads(out)["pairing"]["code"].encode() == fresh
        listener = await start(cli, "--ipc", ipc, "pair", "listen", "--auto-accept", "--timeout", "15")
        assert await read_code(listener) == fresh
        assert (await finish(await start(*bob, "join", fresh.decode())))[0] == b"Paired with Issuer."
        await finish(listener)
        daemon.terminate()
        await asyncio.wait_for(daemon.wait(), 15)

        # Simulate a restart after expiry without stretching the suite by another minute.
        with state_database(directory) as db:
            db.execute("UPDATE pairing_invitations SET expires_at_ms=0 WHERE profile=?", (b"config.toml",))
        replaced, _ = await finish(await start(*issuer, "code"))
        assert replaced != fresh
        # A different device key cannot restore this device's invitation.
        (directory / "device.key").rename(directory / "original.key")
        assert (await finish(await start(*issuer, "code")))[0] != replaced
    finally:
        for proc in children:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()
    print("PASS: restored invitation dials the restarted issuer, manual approval, refresh, unique-device limit and timeout")


def check_oneshot_pairing(root, cli, call, wait, host_id):
    profile = root / "fresh" / "config.toml"
    temporary = [cli, "--oneshot", "--profile", str(profile)]
    rejected = subprocess.run([*temporary, "pair", "join", "invalid"], capture_output=True, timeout=10)
    assert rejected.returncode and b"Invalid pairing code" in rejected.stderr and not profile.parent.exists()

    actions = ["decline"]
    # On Windows paxri-gui delegates to a console CLI in a separate process.
    if os.name != "nt" or Path(cli).stem == "paxri":
        actions.append("disconnect")
    if os.name == "posix":
        actions.append("interrupt")
    actions.extend(["save-conflict", "accept"])
    for action in actions:
        code = call("host", "pair", "code")
        with subprocess.Popen([*temporary, "pair", "join", code], stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=os.name == "posix") as join:
            try:
                state = wait("host", lambda s: s["pairing"]["incoming"])
                peer = state["pairing"]["incoming"][0]["device_id"]
                assert join.poll() is None and peer not in state["peers"].values()
                assert host_id not in profile.read_text()
                if action == "disconnect":
                    join.kill()
                elif action == "interrupt":
                    os.killpg(join.pid, signal.SIGINT)
                elif action == "save-conflict":
                    with profile.open("a") as edit:
                        edit.write("# edited while waiting for approval\n")
                    call("host", "pair", "accept", peer[:8])
                else:
                    call("host", "pair", action, peer[:8])
                out, err = join.communicate(timeout=20)
            finally:
                if join.poll() is None:
                    join.kill()
        state = wait("host", lambda s: not s["pairing"]["incoming"])
        if action == "accept":
            assert join.returncode == 0 and out.strip() == b"Paired with host.", err
            assert host_id in profile.read_text() and peer in state["peers"].values()
        else:
            assert join.returncode and not out and host_id not in profile.read_text(), err
            assert peer not in state["peers"].values()
            if action == "decline":
                assert b"declined" in err, err
            if action == "save-conflict":
                assert b"Configuration changed on disk" in err, err
                assert "# edited while waiting" in profile.read_text()
    result = subprocess.run([*temporary, "exec", "--pipe", "host", "--", sys.executable, "-c", "print(42)"],
                            capture_output=True, timeout=30)
    assert result.returncode == 0 and result.stdout.strip() == b"42", result.stderr
    print("PASS: fresh one-shot pairing, rejection, withdrawal, approval and saved peer reuse")


def check_pipe(client):
    cmd = [*client, "exec", "--pipe", "host"]
    payload = b"\x89PNG\r\n\x1a\n" + bytes(range(256)) * 4097
    errors = bytes(reversed(range(256))) * 351
    program = """
import os, sys
assert sys.argv[1:] == ['two words', '', '--pipe', '$HOME']
assert not any(os.isatty(fd) for fd in range(3))
sys.stderr.buffer.write(bytes(reversed(range(256))) * 351)
sys.stderr.buffer.flush()
sys.stdout.buffer.write(sys.stdin.buffer.read())
sys.exit(37)
"""
    run = subprocess.run([*cmd, "--", sys.executable, "-c", program, "two words", "", "--pipe", "$HOME"],
                         input=payload, capture_output=True, timeout=30)
    assert (run.returncode, run.stdout == payload, run.stderr == errors) == (37, True, True), (
        run.returncode, len(run.stdout), len(run.stderr), run.stderr[:160])
    if os.name == "nt":
        text = "中文测试，繁體"
        script = """using namespace System.Text
param($prefix='ok')
$line = @($input) -join '|'
if ($OutputEncoding.CodePage -ne 65001 -or $OutputEncoding.GetPreamble().Length) { exit 24 }
[Console]::Out.Write($prefix + $line)
[Console]::Error.Write('中文')
exit 23"""
        result = subprocess.run([*cmd, "-c", script], input=text.encode() + b"\r\n",
                                capture_output=True, timeout=20)
        assert (result.returncode, result.stdout, result.stderr) == (
            23, ("ok" + text).encode(), "中文".encode()), result
    script = ("[Console]::Out.Write('out'); [Console]::Error.Write('err'); exit 7"
              if os.name == "nt" else "printf out; printf err >&2; exit 7")
    # A host can finish or reject the command while stdin is still in flight.
    result = subprocess.run([*cmd, "-c", script], input=payload, capture_output=True, timeout=20)
    assert (result.returncode, result.stdout, result.stderr) == (7, b"out", b"err"), result
    result = subprocess.run([*cmd, "--", "paxri-test-absent-program"], input=payload,
                            capture_output=True, timeout=20)
    assert result.returncode and b"could not start" in result.stderr, result
    # A program which ignores stdin must finish even while the calling pipe is open.
    with subprocess.Popen([*cmd, "-c", script], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as child:
        assert child.wait(timeout=20) == 7
        assert (child.stdout.read(), child.stderr.read()) == (b"out", b"err")
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(15)
        port = listener.getsockname()[1]
        # Close a client with stdin still open. Cleanup can emit more than a pipe buffer.
        cleanup = f"""
import os, signal, socket, sys
signal.signal(signal.SIGTERM, lambda *_: None)
with socket.create_connection(('127.0.0.1', {port})) as sock:
    sock.sendall(str(os.getpid()).encode() + b'\\n')
    assert sys.stdin.buffer.read() == b''
    for output in (sys.stdout.buffer, sys.stderr.buffer):
        output.write(b'x' * 262144)
        output.flush()
    sock.sendall(b'done')
"""
        with subprocess.Popen([*cmd, "--", sys.executable, "-c", cleanup],
                              stdin=subprocess.PIPE, stdout=subprocess.DEVNULL) as caller:
            try:
                conn, _ = listener.accept()
                with conn, conn.makefile("rb") as reply:
                    conn.settimeout(5)
                    pid = int(reply.readline())
                    interrupted = time.monotonic()
                    caller.kill()
                    caller.wait(10)
                    assert reply.read() == b"done", "command could not finish cleanup"
                    if sys.platform.startswith("linux"):
                        # The process remains in procfs until the gateway releases its PID.
                        while Path(f"/proc/{pid}").exists():
                            assert time.monotonic() - interrupted < 1.5, "exited command still held"
                            time.sleep(.01)
                        print(f"PASS: command reaped {time.monotonic() - interrupted:.3f}s after disconnect")
            finally:
                if caller.poll() is None:
                    caller.kill()
        # Let a descendant outlive its launcher with all three pipes closed.
        launcher = "import subprocess,sys; subprocess.Popen([sys.executable,'-c',sys.argv[1]]); sys.stdin.buffer.read()"
        for delay, expected in ((3, b"saved"), (30, b"")):
            job = f"""
import os, signal, socket, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with socket.create_connection(('127.0.0.1', {port})) as sock:
    sys.stdin.buffer.read()
    for fd in (0, 1, 2):
        os.close(fd)
    time.sleep({delay})
    sock.sendall(b'saved')
"""
            with subprocess.Popen([*cmd, "--", sys.executable, "-c", launcher, job],
                                  stdin=subprocess.PIPE, stdout=subprocess.DEVNULL) as caller:
                try:
                    conn, _ = listener.accept()
                    with conn, conn.makefile("rb") as reply:
                        conn.settimeout(15)
                        interrupted = time.monotonic()
                        caller.kill()
                        caller.wait(10)
                        try:
                            result = reply.read()
                        except ConnectionResetError:
                            result = b""
                        assert result == expected, (delay, result)
                        print(f"PASS: {delay}s descendant cleanup ended after {time.monotonic() - interrupted:.2f}s")
                finally:
                    if caller.poll() is None:
                        caller.kill()
    print("PASS: piped binary I/O, argv, stdin EOF, exit status, early exit and disconnect")


def check_rsync_resume(client, root):
    # The send and receive gateways share this temporary filesystem. Only rsync
    # transfers the payload between the distinct source and destination paths.
    source = root / "source file.bin"
    source.write_bytes(os.urandom(4 * 1024 * 1024))
    size = source.stat().st_size
    transport = shlex.join([*client, "exec", "--pipe"])
    env = {**os.environ, "LC_ALL": "C"}
    for direction in ("upload", "download"):
        dest = root / f"{direction} file.bin"
        paths = ([str(source), f"host:{dest}"] if direction == "upload"
                 else [f"host:{source}", str(dest)])
        args = ["rsync", "-s", "--partial-dir=.rsync-partial", "-e", transport]
        with subprocess.Popen([*args, "--bwlimit=640", *paths], start_new_session=True,
                              stderr=subprocess.PIPE, env=env) as first:
            try:
                deadline = time.monotonic() + 15
                while not any(f.stat().st_size >= size // 8 for f in root.glob(f".{dest.name}.*")):
                    assert first.poll() is None and time.monotonic() < deadline, f"{direction} didn't start"
                    time.sleep(.05)
                os.killpg(first.pid, signal.SIGINT)  # Ctrl+C in the local foreground group
                _, err = first.communicate(timeout=10)
                assert first.returncode != 0, err
            finally:
                if first.poll() is None:
                    os.killpg(first.pid, signal.SIGKILL)

        partial = root / ".rsync-partial" / dest.name
        deadline = time.monotonic() + 5
        while not partial.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        assert partial.exists(), f"{direction} didn't save its partial file: {err!r}"
        assert 0 < partial.stat().st_size < size
        retry = subprocess.run([*args, "--stats", *paths], env=env, capture_output=True,
                               text=True, timeout=30, check=True)
        match = re.search(r"^Matched data: ([0-9,]+) bytes$", retry.stdout, re.MULTILINE)
        assert match, retry.stdout
        reused = int(match[1].replace(",", ""))
        assert 0 < reused < size and dest.read_bytes() == source.read_bytes(), retry.stdout
        print(f"PASS: rsync {direction} reused {reused:,} of {size:,} bytes after Ctrl+C, file verified")


def check_session_tools(root, keys, call, cli):
    host_code = call("host", "pair", "code")[:56]
    assert host_code != call("client", "pair", "code")[:56]

    def remote(*args):
        return call("client", "exec", "host", *args)

    assert host_code in remote("--", "paxri", "pair", "code")
    # Install a standalone executable after startup, outside the system PATH.
    directory = root / "tools" / "bin"
    directory.mkdir(parents=True)
    suffix = ".exe" if os.name == "nt" else ""
    shutil.copy2(Path(cli).with_name("paxri" + suffix), directory / ("paxri-test" + suffix))
    assert host_code in remote("--", "paxri-test", "pair", "code")
    assert host_code in call("client", "exec", "--pipe", "host", "--", "paxri-test", "pair", "code")
    caller = "$env:PAXRI_CALLER_ID" if os.name == "nt" else '"$PAXRI_CALLER_ID"'
    output = remote("-c", f"echo {caller}; paxri-test pair code")
    assert keys["client"] in output and host_code in output, output
    print("PASS: bundled CLI, profile extension, host IPC and authenticated caller in remote exec")


def check_pairing(root, keys, call, start, target_port, wait):
    platform = {"darwin": "macos", "win32": "windows", "linux": "linux"}.get(sys.platform, "unknown")
    def status(node):
        return json.loads(call(node, "status", "--json"))

    def rejected(node, *args):
        try:
            call(node, *args)
        except subprocess.CalledProcessError:
            return
        raise AssertionError(f"Expected {args[:2]} to fail")

    def join_and_wait(code):
        call("client", "pair", "join", code)
        pending = wait("host", lambda s: s["pairing"]["incoming"])["pairing"]["incoming"][0]
        assert pending["name"] == "Laptop" and pending["device_id"] == keys["client"]
        assert pending["platform"] == platform

    # The client already knows a different device named Studio.
    spare = call("spare", "identity", str(root / "spare.key"))
    configs = {
        "host": 'version=1\ndevice_name="Studio"\npeers={}\n',
        "client": f'version=1\ndevice_name="Laptop"\n[peers.Studio]\nendpoint_id="{spare}"\n',
        "spare": 'version=1\ndevice_name="Spare"\n',
    }
    for node, text in configs.items():
        (root / (node + ".toml")).write_text(text)
    processes = {node: start(node)[0] for node in configs}
    state_path = root / "state.db"
    idle_state = file_snapshot(state_path)
    code = call("host", "pair", "refresh")
    assert file_snapshot(state_path) != idle_state
    after_refresh = file_snapshot(state_path)
    assert call("host", "pair", "code") == code and file_snapshot(state_path) == after_refresh
    assert all((root / (node + ".toml")).read_text() == text for node, text in configs.items())
    originals = {node: (root / (node + ".toml")).read_bytes() for node in configs}
    assert code and status("host")["pairing"]["code"] == code
    rejected("host", "pair", "join", code)
    rejected("client", "pair", "join", "incomplete")
    wrong_code = code[:-1] + ("f" if code[-1] != "f" else "0")
    call("client", "pair", "join", wrong_code)
    wait("client", lambda s: not s["pairing"]["outgoing"] and "invalid" in (s["pairing"]["message"] or "").lower())
    join_and_wait(code)
    rejected("host", "pair", "accept", spare)
    rejected("host", "pair", "accept", keys["client"][:3])
    assert keys["client"][:8] in call("host", "pair", "status")
    assert not status("host")["peers"] and status("client")["peers"] == {"Studio": spare}
    call("host", "pair", "decline", keys["client"][:8].upper())
    wait("client", lambda s: not s["pairing"]["outgoing"] and "declined" in s["pairing"]["message"])
    assert all((root / (node + ".toml")).read_bytes() == text for node, text in originals.items())

    assert call("host", "pair", "code") == code
    join_and_wait(code)
    call("spare", "pair", "join", code)
    wait("host", lambda s: len(s["pairing"]["incoming"]) == 2)
    old_code = code
    config_path = root / "host.toml"
    # Editing settings independently cannot prevent an invitation refresh or lose the edit.
    edited = originals["host"] + b"# external edit\n"
    config_path.write_bytes(edited)
    before_refresh = file_snapshot(config_path)
    code = call("host", "pair", "refresh")
    assert file_snapshot(config_path) == before_refresh
    config_path.write_bytes(originals["host"])
    assert old_code != code and not status("host")["pairing"]["incoming"]
    for node in ["client", "spare"]:
        wait(node, lambda s: not s["pairing"]["outgoing"] and "refreshed" in s["pairing"]["message"])
    rejected("host", "pair", "accept", keys["client"])
    join_and_wait(code)
    call("host", "pair", "accept", keys["client"][:8])
    wait("client", lambda s: s["peers"].get("Studio-2") == keys["host"])
    assert status("host")["peers"] == {"Laptop": keys["client"]}
    assert status("host")["peer_platforms"] == {"Laptop": platform}
    # Both gateways learn about the shared session before any explicit check.
    directions = [("client", "Studio-2"), ("host", "Laptop")]
    for node, peer in directions:
        wait(node, lambda s: len(s["peer_connections"].get(peer, [])) == 1)
    announced_at = {node: status(node)["peer_last_status_change_ms"][peer] for node, peer in directions}
    assert "Studio" not in status("client")["peer_last_status_change_ms"]  # An existing idle device has no history.
    barrier = threading.Barrier(2)

    def check_from(direction):
        node, peer = direction
        barrier.wait(timeout=5)
        return json.loads(call(node, "status", peer, "--check", "--json"))

    with ThreadPoolExecutor(2) as workers:
        checked = list(workers.map(check_from, directions))
    assert [r["device_id"] for r in checked] == [keys["host"], keys["client"]]
    connected_at = {node: status(node)["peer_last_status_change_ms"][peer] for node, peer in directions}
    assert connected_at == announced_at
    listing = call("client", "status")
    devices = listing.split("Paired devices (2)\n", 1)[1].split("\nConnections (", 1)[0]
    assert [name for name in devices.split() if name in {"Studio-2", "Studio"}] == ["Studio-2", "Studio"], devices
    host_short = next(word for word in devices.split() if len(word) >= 8 and keys["host"].startswith(word))
    selected = json.loads(call("client", "status", host_short, "--check", "--json"))
    assert (selected["peer"], selected["device_id"]) == ("Studio-2", keys["host"])
    idle = json.loads(call("client", "status", "Studio", "--json"))
    assert idle["state"] == "Offline" and idle["connections"] == [], idle
    for node, peer in directions:
        # QUIC can finish the application exchange before publishing its selected path.
        deadline = time.monotonic() + 5
        while True:
            links = json.loads(call(node, "status", peer, "--json"))["connections"]
            assert len(links) == 1 and links[0]["protocol"] == "Shared connection", links
            if links[0]["path"] != "selecting" or time.monotonic() >= deadline:
                break
            time.sleep(.05)
        assert links[0]["path"] == "direct" and links[0]["address"] and links[0]["rtt_ms"] is not None, links
        traffic = links[0]["traffic"]
        assert all(type(traffic[k]) is int and traffic[k] >= 0
                   for k in ("sent_bytes", "received_bytes", "connected_at_ms")), traffic
        assert "rates" not in links[0], links
        report = call(node, "status", peer)
        assert all(label in report for label in ("SENT (B)", "RECEIVED (B)", "RTT (ms)")), report
    rejected("host", "status", "missing", "--json")
    assert status("client")["peer_platforms"] == {"Studio-2": platform}
    call("spare", "pair", "join", old_code)
    wait("spare", lambda s: not s["pairing"]["outgoing"] and "invalid" in (s["pairing"]["message"] or "").lower())
    assert not status("spare")["peers"]

    call("client", "forward", "add", "echo", "--peer", host_short, "--listen", "0", "--target", str(target_port))
    assert status("client")["forwards"]["echo"]["peer"] == "Studio-2"
    port = int(status("client")["forwards"]["echo"]["bound"].rsplit(":", 1)[1])
    with socket.create_connection(("127.0.0.1", port), timeout=8) as conn, conn.makefile("rb") as received:
        assert received.readline() == b"ready\n"
        conn.sendall(b"paired")
        conn.shutdown(socket.SHUT_WR)
        assert received.read() == b"deriap"

    # Re-pairing the same identities preserves local aliases and rules.
    join_and_wait(call("host", "pair", "code"))
    call("host", "pair", "accept", keys["client"])
    wait("client", lambda s: not s["pairing"]["outgoing"])
    for node, peer in directions:
        assert status(node)["peer_last_status_change_ms"][peer] == connected_at[node]
    code = call("host", "pair", "refresh")
    stable = file_snapshot(config_path)
    for node in ["client", "host"]:
        processes[node].terminate()
        processes[node].wait(timeout=12)
        if node == "client":
            if os.name != "nt":  # SIGTERM allows the client gateway to close QUIC before exiting.
                wait("host", lambda s: not s["peer_connections"]["Laptop"]
                     and s["peer_last_status_change_ms"]["Laptop"] > connected_at["host"])
                assert file_snapshot(config_path) == stable
            # Simulate missing observed platform information in a paired profile.
            peer_key = (b"client.toml", "Studio-2")
            platform_query = "SELECT platform FROM peer_state WHERE profile=? AND alias=?"
            assert state_value(root, platform_query, peer_key) == platform
            with state_database(root) as db:
                db.execute("UPDATE peer_state SET platform=NULL WHERE profile=? AND alias=?", peer_key)
        processes[node] = start(node)[0]
        if node == "client":
            wait(node, lambda s: s["peer_platforms"].get("Studio-2") == platform
                 and state_value(root, platform_query, peer_key) == platform)
            assert "platform" not in (root / "client.toml").read_text()
    assert status("client")["peers"] == {"Studio": spare, "Studio-2": keys["host"]}
    assert status("client")["forwards"]["echo"]["peer"] == "Studio-2"
    assert call("host", "pair", "code") == code
    # Reuse the original direct-only invitation across an actual gateway restart.
    call("spare", "pair", "join", code)
    wait("host", lambda s: any(p["device_id"] == spare for p in s["pairing"]["incoming"]))
    call("spare", "pair", "cancel")
    wait("host", lambda s: not s["pairing"]["incoming"])
    assert status("host")["peers"] == {"Laptop": keys["client"]}
    if sys.platform == "linux":
        import fcntl

        # Stop the issuer inside its approval write, after it has checked this request.
        # The initiator can now cancel before the issuer can return Accepted.
        wait("spare", lambda s: not s["pairing"].get("pending_unpairs"), timeout=35)
        call("spare", "pair", "join", code)
        wait("host", lambda s: any(p["device_id"] == spare for p in s["pairing"]["incoming"]))
        with ThreadPoolExecutor(1) as pool:
            with (root / "host.toml.lock").open("rb") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                approval = pool.submit(call, "host", "pair", "accept", spare)
                inode = os.fstat(lock.fileno()).st_ino
                deadline = time.monotonic() + 8
                while not any(" -> " in line and f":{inode} " in line
                              for line in Path("/proc/locks").read_text().splitlines()):
                    if time.monotonic() >= deadline:
                        raise AssertionError("Issuer did not reach the approval write")
                    time.sleep(.02)
                call("spare", "pair", "cancel")
                canceled = status("spare")
                assert not canceled["peers"] and canceled["pairing"]["pending_unpairs"]
            approval.result(timeout=8)
        confirmed = wait("spare", lambda s: not s["pairing"].get("pending_unpairs"), timeout=35)
        assert confirmed["pairing"]["message"] == "Pairing request canceled."
        assert status("host")["peers"] == {"Laptop": keys["client"]}
        assert not status("spare")["peers"]
        print("PASS: cancellation during the issuer's approval write removes only that pairing")
    # The same external edit blocks both the local grant and a queued withdrawal.
    # The live issuer should still receive a direct withdrawal for this request.
    wait("spare", lambda s: not s["pairing"].get("pending_unpairs"), timeout=35)
    path = root / "spare.toml"
    original = path.read_bytes()
    path.write_bytes(original + b"# external edit\n")
    try:
        if sys.platform == "linux":
            call("spare", "pair", "join", code)
            wait("host", lambda s: any(p["device_id"] == spare for p in s["pairing"]["incoming"]))
            processes["host"].send_signal(signal.SIGSTOP)
            try:
                call("spare", "pair", "cancel")
            except subprocess.CalledProcessError as error:
                assert "Peer unpair confirmation timed out" in error.stderr, error.stderr
            else:
                raise AssertionError("The silent issuer unexpectedly confirmed the withdrawal")
            finally:
                processes["host"].send_signal(signal.SIGCONT)
            assert not status("spare")["pairing"]["outgoing"]
            wait("host", lambda s: not s["pairing"]["incoming"])
            print("PASS: cancel reports the gateway's withdrawal timeout when the issuer is silent")
        call("spare", "pair", "join", code)
        wait("host", lambda s: any(p["device_id"] == spare for p in s["pairing"]["incoming"]))
        call("host", "pair", "accept", spare)
        failed = wait("spare", lambda s: "Configuration changed on disk" in (s["pairing"]["message"] or ""))
        assert not failed["peers"]
        assert status("host")["peers"] == {"Laptop": keys["client"]}
    finally:
        path.write_bytes(original)
    print("PASS: failure to save an approved pairing withdraws the remote grant")

    started_ms = time.time_ns() // 1_000_000
    old = call("host", "pair", "refresh")
    old_qr = call("host", "pair", "qr", "--svg")
    expires_ms = status("host")["pairing"]["code_expires_at_ms"]
    assert started_ms + 60_000 <= expires_ms <= time.time_ns() // 1_000_000 + 60_000
    assert "pairing_code" not in config_path.read_text()
    assert old.rsplit(".", 1)[-1].encode() not in state_path.read_bytes()
    original = file_snapshot(config_path)
    call("spare", "pair", "join", old)
    wait("host", lambda s: any(p["device_id"] == spare for p in s["pairing"]["incoming"]))
    # No host status reader is needed to invalidate a captured invitation.
    time.sleep(max(0, (expires_ms - time.time_ns() // 1_000_000) / 1000 + .05))
    call("client", "pair", "join", old)
    wait("client", lambda s: "expired" in (s["pairing"]["message"] or "").lower())
    # The very first reader after expiry gets the new invitation and its matching deadline.
    renewed_status = status("host")["pairing"]
    assert renewed_status["code"] != old and renewed_status["code_expires_at_ms"] > expires_ms
    assert any(p["device_id"] == spare for p in renewed_status["incoming"])
    assert file_snapshot(config_path) == original
    with ThreadPoolExecutor(4) as pool:
        renewed = list(pool.map(lambda _: call("host", "pair", "code"), range(4)))
    fresh = renewed[0]
    assert set(renewed) == {renewed_status["code"]} and fresh != old
    assert status("host")["pairing"]["code_expires_at_ms"] > expires_ms
    assert call("host", "pair", "qr", "--svg") != old_qr
    call("host", "pair", "accept", spare)
    wait("spare", lambda s: keys["host"] in s["peers"].values())
    join_and_wait(fresh)
    call("host", "pair", "decline", keys["client"])
    wait("client", lambda s: not s["pairing"]["outgoing"])
    print("PASS: after 60s a captured QR is rejected, a fresh QR works and an admitted request can finish")

    print("Pairing, peer platform exchange and backfill, live forwarding and shared settings passed.")


def check_file_copy(root, cli, ipc, host_short):
    src = root / "source tree"
    (src / "empty").mkdir(parents=True)
    (src / "nested").mkdir()
    data = bytes(range(256)) * 4097
    item = src / "nested" / "你好.bin"
    item.write_bytes(data)
    (src / ".hidden").write_bytes(b"")
    stamp = 1_650_000_123
    os.utime(item, (stamp, stamp))
    if os.name != "nt":
        item.chmod(0o751)
    remote = root / "remote"
    remote.mkdir()
    local = root / "downloads"
    local.mkdir()

    def cp(*args, ok=True):
        result = subprocess.run([cli, "--ipc", ipc("client"), "cp", *map(str, args)],
                                capture_output=True, timeout=30)
        assert (result.returncode == 0) == ok and not result.stdout, (args, result.stderr)
        return result.stderr

    peer = lambda p: f"host:{p}"
    cp(src, peer(remote), ok=False)
    assert not (remote / src.name).exists()
    assert cp("-rqp", src, f"{host_short}:{remote}") == b""
    tree = remote / src.name
    assert (tree / "nested" / item.name).read_bytes() == data
    assert (tree / ".hidden").is_file() and (tree / "empty").is_dir()
    cp("-rp", f"{host_short}:{tree}", local)
    copied = local / src.name / "nested" / item.name
    assert int(copied.stat().st_mtime) == stamp
    if os.name != "nt":
        assert copied.stat().st_mode & 0o777 == 0o751
    assert copied.read_bytes() == data

    copied.write_bytes(b"keep me")
    assert b"Skipped" in cp("-rnv", peer(tree), local)
    assert copied.read_bytes() == b"keep me"
    cp(peer(tree / ".hidden"), peer(tree / "nested" / item.name), local)
    assert (local / item.name).read_bytes() == data
    cp("--", src / ".hidden", item, peer(remote))
    assert (remote / item.name).read_bytes() == data
    missing = remote / "missing"
    for separator in (("/", "\\") if os.name == "nt" else ("/",)):
        err = cp(item, peer(missing) + separator, ok=False)
        assert b"Destination directory does not exist" in err and b"missing" in err, err
    err = cp(item, src / ".hidden", peer(missing), ok=False)
    assert b"Destination directory does not exist" in err, err
    err = cp(peer(tree / "nested" / item.name), str(local / "missing") + "/", ok=False)
    assert b"Destination directory does not exist" in err and b"missing" in err, err
    assert not missing.exists()
    assert cp("-q", peer(missing), copied, ok=False) and copied.read_bytes() == b"keep me"
    print("File copy passed: binary upload/download, recursive trees, metadata, no-clobber and multiple sources.")


def check_lifecycle(client):
    with tempfile.TemporaryDirectory(prefix="p2p-lifecycle-") as tmp:
        root = Path(tmp)
        ipc = root.name if os.name == "nt" else str(root / "run" / "gateway.sock")
        config = str(root / "node profile" / "config.toml")

        env = dict(os.environ)
        if sys.platform.startswith("linux"):
            # An unrelated default journal conflict must not block an explicitly selected profile.
            env["XDG_CONFIG_HOME"] = str(root)
            default = root / "paxri"
            default.mkdir(mode=0o700)
            (default / "node.toml").write_text("version=1\n")
            for journal in ("node.jsonl", "log.jsonl"):
                (default / journal).write_text('{"kind":"fixture"}\n')

        def call(*args):
            return subprocess.check_output([client, "--ipc", ipc, *args], stdin=subprocess.DEVNULL,
                                           stderr=subprocess.PIPE, env=env, timeout=45, encoding="utf-8")

        def manage(*args):
            return call("gateway", *args, "--config", config)

        try:
            # Captured pipes must reach EOF even while the background child is still running.
            with ThreadPoolExecutor(2) as pool:
                starts = [pool.submit(manage, "start") for _ in range(2)]
                assert all("Gateway running" in start.result() for start in starts)
            initial = json.loads(call("status", "--json"))
            assert initial["user_managed"] and initial["startup"] == "gui"
            assert initial["ipc_path"] == ipc
            assert Path(initial["executable"]).resolve().parent == Path(client).resolve().parent
            # A second installation can recover this address by the profile alone.
            env.pop("PAXRI_IPC", None)
            reused = subprocess.check_output([client, "gateway", "start", "--config", config],
                                             env=env, stderr=subprocess.PIPE, timeout=45, encoding="utf-8")
            assert ipc in reused and "Running executable" in reused
            manage("startup", "manual")
            settings = file_snapshot(Path(config))
            manage("restart")
            again = json.loads(call("status", "--json"))
            assert again["startup"] == "manual" and again["device_id"] == initial["device_id"]
            assert initial["pairing"]["code"] and again["pairing"]["code"]
            assert again["pairing"]["code"] == initial["pairing"]["code"]
            assert again["pairing"]["code_expires_at_ms"] == initial["pairing"]["code_expires_at_ms"]
            assert file_snapshot(Path(config)) == settings
            if os.name == "posix":
                manage("ipc-transport", "fifo")
                before = json.loads(call("status", "--json"))
                assert before["ipc_transport"] == "socket" and before["configured_ipc_transport"] == "fifo"
                manage("restart")
                assert (Path(ipc) / "paxri-connect-v1").is_fifo()
                with ThreadPoolExecutor(6) as pool:
                    snapshots = list(pool.map(lambda _: json.loads(call("status", "--json")), range(12)))
                assert all(s["ipc_transport"] == "fifo" and s["device_id"] == initial["device_id"] for s in snapshots)
                assert manage("ipc-transport").strip().endswith("fifo")
                manage("ipc-transport", "socket")
                manage("restart")
                assert Path(ipc).is_socket() and json.loads(call("status", "--json"))["ipc_transport"] == "socket"
            assert "Gateway stopped" in manage("stop")
            assert "Gateway stopped" in manage("status")
            if sys.platform.startswith("linux") and os.getuid() != 0:
                # Exercise both authorization outcomes without changing the user's login manager.
                control = root / "loginctl"
                control.write_text("""#!/bin/sh
echo "$@" >> "$XDG_CONFIG_HOME/requests"
case "$1" in
    show-user) echo no ;;
    enable-linger) test -f "$XDG_CONFIG_HOME/approve" || { echo 'authorization canceled' >&2; exit 1; } ;;
    *) exit 2 ;;
esac
""")
                control.chmod(0o700)
                env["PATH"] = str(root) + os.pathsep + env["PATH"]
                manage("startup", "login")
                desktop, = (root / "autostart").glob("*.desktop")
                try:
                    manage("startup", "system")
                    raise AssertionError("Expected the authorization request to fail")
                except subprocess.CalledProcessError as error:
                    assert "authorization canceled" in error.stderr, error.stderr
                assert desktop.exists() and manage("startup").strip().endswith("login")
                assert not list((root / "systemd").rglob("*.service"))
                (root / "approve").touch()
                manage("startup", "system")
                unit, = (root / "systemd/user").glob("*.service")
                link = unit.parent / "default.target.wants" / unit.name
                assert link.resolve() == unit and "--user-managed" in unit.read_text()
                assert not desktop.exists() and manage("startup").strip().endswith("system")
                assert "--no-ask-password" not in (root / "requests").read_text()
                manage("startup", "manual")
                assert not unit.exists() and not link.is_symlink()
            if os.name == "nt":
                try:
                    manage("startup", "login")
                    offline = manage("status")
                    assert "Gateway stopped" in offline and "Windows task [login, enabled]" in offline, offline
                finally:
                    manage("startup", "manual")
        finally:
            manage("stop")
    print("Background gateway lifecycle passed.")


def check_peer_queries(root, call, host):
    def send_terminal_query(sock):
        # Use the same length-prefixed local management request as the desktop Sessions page.
        frame = json.dumps({"version": 1, "command": "managed_terminal", "peer": "host", "action": "List"}).encode()
        sock.settimeout(12)
        sock.connect(str(root / "first.sock"))
        sock.sendall(len(frame).to_bytes(4, "big") + frame)

    def terminals():
        with socket.socket(socket.AF_UNIX) as sock:
            send_terminal_query(sock)
            with sock.makefile("rb") as reply:
                size = int.from_bytes(reply.read(4), "big")
                return json.loads(reply.read(size))["result"]

    def forwards():
        return json.loads(call("first", "forward", "list", "--json"))["peers"]

    def wait_activity(matches):
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            state = json.loads(call("first", "status", "--json"))
            if any(matches(c["streams"]) for c in state["peer_connections"].get("host", [])):
                return
            time.sleep(.05)
        raise AssertionError("Peer streams did not reach the expected state")

    assert terminals() == {"Ok": []}
    host.send_signal(signal.SIGSTOP)
    try:
        with socket.socket(socket.AF_UNIX) as sock:
            send_terminal_query(sock)
            wait_activity(lambda streams: streams.get("terminal"))
        wait_activity(lambda streams: not streams.get("terminal"))
    finally:
        host.send_signal(signal.SIGCONT)

    with ThreadPoolExecutor(max_workers=2) as pool:
        for resume in [False, True]:
            assert terminals() == {"Ok": []} and "host" in forwards()["rules"]
            host.send_signal(signal.SIGSTOP)
            started = time.monotonic()
            try:
                sessions = pool.submit(terminals)
                rules = pool.submit(forwards)
                if resume:
                    # Both first attempts must reach the silent connection before timing out.
                    wait_activity(lambda streams: streams.get("terminal") and streams.get("forward_rules"))
                    time.sleep(3.5)
                    host.send_signal(signal.SIGCONT)
                terminal_result = sessions.result(timeout=10)
                forward_result = rules.result(timeout=10)
            finally:
                host.send_signal(signal.SIGCONT)
            elapsed = time.monotonic() - started
            if resume:
                assert terminal_result == {"Ok": []} and "host" in forward_result["rules"], (terminal_result, forward_result)
                print(f"PASS: both directories recovered after a silent first attempt in {elapsed:.2f}s")
            else:
                assert "timed out" in terminal_result["Err"] and "timed out" in forward_result["errors"]["host"]
                assert 6 <= elapsed < 9, elapsed
                print(f"PASS: both directories returned bounded errors for a silent peer in {elapsed:.2f}s")


def check_udp_forwards(root, call, rule_state, tcp_listeners, tcp_reverse):
    def endpoint(bound):
        host, port = bound.rsplit(":", 1)
        return host.strip("[]"), int(port)

    with contextlib.ExitStack() as stack:
        def udp_socket(family=socket.AF_INET):
            sock = stack.enter_context(socket.socket(family, socket.SOCK_DGRAM))
            sock.bind(("127.0.0.1" if family == socket.AF_INET else "::1", 0))
            sock.settimeout(6)
            return sock

        target, first, second = udp_socket(), udp_socket(), udp_socket()
        replacement = udp_socket()
        replacement.settimeout(.25)
        target_port = str(target.getsockname()[1])

        def exchange(bound):
            dest = endpoint(bound)
            large = os.urandom(60000)
            first.sendto(b"", dest)
            second.sendto(large, dest)
            sources = dict(target.recvfrom(65535) for _ in range(2))
            assert sources.keys() == {b"", large}
            assert sources[b""] != sources[large]
            # Reply out of order and send two replies to the first client.
            target.sendto(large, sources[large])
            target.sendto(b"", sources[b""])
            target.sendto(b"second reply", sources[b""])
            assert second.recvfrom(65535) == (large, dest)
            assert first.recvfrom(65535) == (b"", dest)
            assert first.recvfrom(65535) == (b"second reply", dest)

        for rule_id, bound, flags in [
            ("udp-local", tcp_listeners["first"], []),
            ("udp-reverse", tcp_reverse["first"], ["--remote"]),
        ]:
            # Bind UDP on a port where the corresponding TCP listener is already active.
            args = [*flags, "--peer", "host", "--listen", bound, "--target", target_port]
            call("first", "forward", "add", rule_id, "--protocol", "udp", *args)
            state = rule_state("first", rule_id, lambda r: r["bound"] == bound)
            assert state["protocol"] == "udp"
            exchange(bound)
            call("first", "forward", "edit", rule_id, "--name", "renamed", *args)
            assert rule_state("first", rule_id, lambda r: r["name"] == "renamed")["protocol"] == "udp"
            # An edit from the other owner that omits protocol must preserve UDP too.
            other_direction = [] if flags else ["--remote"]
            call("host", "forward", "edit", rule_id, "--owner", "first", *other_direction,
                 "--listen", bound, "--target", target_port)
            shared = json.loads(call("host", "forward", "list", "--json"))["peers"]["rules"]["first"]
            assert shared[rule_id]["protocol"] == "udp"
            # Existing UDP clients retain their listen address when the target changes.
            new_port = str(replacement.getsockname()[1])
            call("first", "forward", "edit", rule_id, *flags, "--peer", "host",
                 "--listen", bound, "--target", new_port)
            dest = endpoint(bound)
            deadline = time.monotonic() + 6
            while True:
                first.sendto(b"new target", dest)
                try:
                    data, source = replacement.recvfrom(64)
                    break
                except socket.timeout:
                    if time.monotonic() > deadline:
                        raise
            assert data == b"new target"
            replacement.sendto(b"new reply", source)
            assert first.recvfrom(64) == (b"new reply", dest)
            call("first", "forward", "edit", rule_id, *args)
            call("first", "forward", "pause", rule_id)
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
                probe.bind(endpoint(bound))
            call("first", "forward", "resume", rule_id)
            rule_state("first", rule_id, lambda r: r["bound"] == bound)
            exchange(bound)
            call("first", "forward", "remove", rule_id)

        call("first", "forward", "add", "switch", "--peer", "host", "--listen", "0", "--target", target_port)
        bound = rule_state("first", "switch", lambda r: r["bound"])["bound"]
        args = ["--peer", "host", "--listen", bound, "--target", target_port]
        call("first", "forward", "edit", "switch", "--protocol", "udp", *args)
        exchange(bound)
        assert 'protocol = "udp"' in (root / "first.toml").read_text()
        # A protocol change must keep the existing rule if the new port cannot be reserved.
        with socket.socket() as occupied:
            occupied.bind(endpoint(bound))
            occupied.listen()
            try:
                call("first", "forward", "edit", "switch", "--protocol", "tcp", *args)
                raise AssertionError("Replaced a working UDP rule with an occupied TCP port")
            except subprocess.CalledProcessError:
                pass
            exchange(bound)
        call("first", "forward", "edit", "switch", "--protocol", "tcp", *args)
        assert rule_state("first", "switch", lambda r: r["protocol"] == "tcp")["bound"] == bound
        call("first", "forward", "remove", "switch")

        if socket.has_ipv6:
            try:
                ipv6_target = udp_socket(socket.AF_INET6)
            except OSError:
                ipv6_target = None
            if ipv6_target is not None:
                ipv6_client = udp_socket(socket.AF_INET6)
                call("first", "forward", "add", "ipv6", "--protocol", "udp", "--peer", "host",
                     "--listen", "[::1]:0", "--target", f"[::1]:{ipv6_target.getsockname()[1]}")
                dest = endpoint(rule_state("first", "ipv6", lambda r: r["bound"])["bound"])
                ipv6_client.sendto(b"ipv6", dest)
                data, source = ipv6_target.recvfrom(64)
                assert data == b"ipv6"
                ipv6_target.sendto(b"reply", source)
                reply, sender = ipv6_client.recvfrom(64)
                assert reply == b"reply" and sender[:2] == dest
                call("first", "forward", "remove", "ipv6")
                print("PASS: IPv6 UDP listener and target")

                # The two test gateways share a machine. Use different loopback addresses
                # to exercise a real same-port mapping without connecting back to itself.
                for option, flags, client, service in [
                    ("--listen", [], ipv6_client, target),
                    ("--target", ["--remote"], first, ipv6_target),
                ]:
                    port = service.getsockname()[1]
                    call("first", "forward", "add", "same-port", "--peer", "host", "--protocol", "udp",
                         *flags, option, f"[::1]:{port}")
                    rule = rule_state("first", "same-port", lambda r: r["bound"])
                    assert endpoint(rule["target"]) == service.getsockname()[:2]
                    dest = endpoint(rule["bound"])
                    assert dest == (client.getsockname()[0], port)
                    client.sendto(b"ping", dest)
                    data, sender = service.recvfrom(64)
                    assert data == b"ping"
                    service.sendto(b"reply", sender)
                    data, sender = client.recvfrom(64)
                    assert data == b"reply" and sender[:2] == dest
                    call("first", "forward", "remove", "same-port")
                print("PASS: listen-only forward and target-only reverse with matching ports on loopback")

        args = ["--protocol", "udp", "--peer", "host", "--listen", "0", "--target", target_port]
        call("unpaired", "forward", "add", "udp-denied", *args)
        denied = rule_state("unpaired", "udp-denied", lambda r: r["bound"])["bound"]
        first.sendto(b"unpaired", endpoint(denied))
        call("unpaired", "forward", "add", "reverse-denied", "--remote", *args)
        rule_state("unpaired", "reverse-denied", lambda r: not r["bound"] and r["error"])
        target.settimeout(.5)
        try:
            target.recvfrom(64)
            raise AssertionError("An unpaired identity reached the UDP target")
        except socket.timeout:
            pass
        for rule_id in ("udp-denied", "reverse-denied"):
            call("unpaired", "forward", "remove", rule_id)
    print("PASS: UDP forward/reverse, independent senders, empty and large datagrams, TCP/UDP coexistence, bilateral edits, retargeting, pause/resume, protocol changes and unpaired isolation")


@contextlib.contextmanager
def local_stream(root, node, command, **fields):
    payload = json.dumps(dict(version=1, command=command, **fields)).encode()
    with socket.socket(socket.AF_UNIX) as control:
        control.settimeout(10)
        control.connect(str(root / f"{node}.sock"))
        control.sendall(struct.pack(">I", len(payload)) + payload)
        with control.makefile("rb") as reader:
            length, = struct.unpack(">I", reader.read(4))
            result = json.loads(reader.read(length))["result"]
            yield result


def local_request(root, node, command, **fields):
    with local_stream(root, node, command, **fields) as result:
        assert "Ok" in result, (command, result)
        return result["Ok"]


def check_permissions(root, call, cli, ipc, wait, rule_state, target_port):
    client = [cli, "--ipc", ipc("client")]
    def deny(*args):
        result = subprocess.run([*client, *args], input=b"", capture_output=True, timeout=18)
        assert result.returncode and b"denied" in result.stderr.lower(), (args, result)
    def permissions(*args):
        return call("host", "permissions", *args)
    def execute():
        assert call("client", "exec", "--pipe", "host", "--", sys.executable, "-c", "print(123)") == "123"

    wait("client", lambda s: s["peer_connections"].get("host"))
    assert "Inherited" in permissions("--peer", "client")
    execute()
    socket_ipc = os.name != "nt" and (root / "client.sock").is_socket()
    if socket_ipc:
        key = dict(number=1, nonce=123)
        local_request(root, "client", "managed_terminal", peer="host",
                      action={"Create": [key, dict(rows=24, cols=80)]})
        assert local_request(root, "client", "managed_terminal", peer="host", action="List") == [key]
    with subprocess.Popen([*client, "exec", "--pipe", "host", "--", sys.executable, "-c",
                           "import time; print('started', flush=True); time.sleep(25)"],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as command:
        assert command.stdout.readline().strip() == b"started"
        permissions("--commands", "deny")
        command.wait(8)
    deny("exec", "--pipe", "host", "--", sys.executable, "-c", "print(1)")
    deny("exec", "host", "--", sys.executable, "-c", "print(1)")
    if socket_ipc:
        with local_stream(root, "client", "managed_terminal", peer="host", action="List") as result:
            assert "denied" in result["Err"].lower(), result
    source = root / "test.txt"
    source.write_text("permissions")
    destination = root / "copy.txt"
    deny("cp", str(source), f"host:{destination}")
    assert not destination.exists()
    assert "Custom" in permissions("--peer", "client", "--commands", "allow")
    assert "[peers.client.permissions]" in (root / "host.toml").read_text()
    execute()
    if socket_ipc:
        assert not local_request(root, "client", "managed_terminal", peer="host", action="List")
    address = f"127.0.0.1:{target_port}"
    call("host", "forward", "add", "live", "--peer", "client", "--listen", "0", "--target", address)
    call("host", "forward", "add", "paused", "--peer", "client", "--listen", "0", "--target", address)
    call("host", "forward", "pause", "paused")
    call("client", "forward", "add", "reverse", "--remote", "--peer", "host", "--listen", "0", "--target", address)
    rule_state("client", "reverse", lambda r: r["bound"])
    permissions("--port-forwarding", "deny")
    assert "Port forwarding: allow" in permissions("--peer", "client")
    with subprocess.Popen([*client, "connect", "host", str(target_port)], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as flow:
        assert flow.stdout.readline() == b"ready\n"
        permissions("--peer", "client", "--inherit")
        with ThreadPoolExecutor(1) as pool:
            try:
                assert pool.submit(flow.stdout.read, 1).result(timeout=8) == b""
            finally:
                flow.stdin.close()
        flow.wait(8)
    assert ".permissions]" not in (root / "host.toml").read_text()
    deny("connect", "host", str(target_port))
    deny("forward", "remove", "live", "--owner", "host")
    rule_state("client", "reverse", lambda r: not r["bound"] and "DENIED" in (r["error"] or ""))
    rule_state("host", "live", lambda r: not r["bound"] and "denied" in (r["error"] or ""))
    permissions("--port-forwarding", "allow")
    rule_state("host", "live", lambda r: r["bound"])
    rule_state("host", "paused", lambda r: not r["bound"] and not r["enabled"])
    rule_state("client", "reverse", lambda r: r["bound"])
    permissions("--commands", "allow")
    permissions("--peer", "client", "--commands", "deny")
    deny("exec", "--pipe", "host", "--", sys.executable, "-c", "print(1)")
    permissions("--peer", "client", "--inherit")
    execute()
    print("PASS: global permissions, device allow/deny, inheritance, command/file denial, live revocation and listener recovery")


def check_update(root, call, client, start, wait, echo_port):
    with contextlib.ExitStack() as monitors:
        # Keep the real GUI subscriptions open throughout the update.
        for watch in ("watch_peer_connections", "watch_network_log"):
            reply = monitors.enter_context(local_stream(root, "client", watch))
            assert "Ok" in reply, reply
        for download in (True, False):
            with local_stream(root, "client", "open_files", peer="host", download=download) as opening:
                assert "Ok" in opening, opening
                with local_stream(root, "client", "shutdown_for_update") as reply:
                    assert "Finish active sessions" in reply.get("Err", ""), reply
                assert json.loads(call("client", "status", "--json"))["updates"]["auto_check"]
        deadline = time.monotonic() + 8
        while True:
            with local_stream(root, "client", "shutdown_for_update") as reply:
                if "Ok" in reply:
                    break
                assert "Finish active sessions" in reply.get("Err", "") and time.monotonic() < deadline, reply
            time.sleep(.1)
        assert client.wait(10) == 0
    print("PASS: update waits for uploads and downloads but permits desktop monitors")

    client, _ = start("client")
    wait("client", lambda s: s["peer_connections"].get("host"))
    call("client", "forward", "add", "echo", "--peer", "host", "--listen", "0", "--target", str(echo_port))
    bound = json.loads(call("client", "status", "--json"))["forwards"]["echo"]["bound"]
    # A detached local shell alone must block an unconfirmed update.
    key = dict(number=1, nonce=345)
    local_request(root, "client", "local_terminal", action={"Create": [key, dict(cols=80, rows=24)]})
    with local_stream(root, "client", "shutdown_for_update") as reply:
        assert "Finish active sessions" in reply.get("Err", ""), reply
    assert local_request(root, "client", "local_terminal", action="List") == [key]
    with socket.create_connection(("127.0.0.1", int(bound.rsplit(":", 1)[1])), timeout=8) as tcp:
        tcp.sendall(b"x")
        assert tcp.recv(1) == b"x"
        local_request(root, "client", "shutdown")
        assert client.wait(10) == 0
        assert tcp.recv(1) == b""
    assert json.loads(call("host", "status", "--json"))["device_id"]
    print("PASS: confirmed shutdown stops a busy gateway with a detached shell and a live TCP forward")


def check_dual_forwards(root, call, rule_state, tcp_target):
    # The target and the listener must each use the same numeric port for both transports.
    with socket.socket(type=socket.SOCK_DGRAM) as target, socket.socket(type=socket.SOCK_DGRAM) as client:
        target.bind(("127.0.0.1", tcp_target))
        target.settimeout(6)
        client.settimeout(6)
        args = ["--peer", "host", "--target", str(tcp_target)]

        def udp_round_trip(endpoint):
            client.sendto(b"datagram", endpoint)
            data, sender = target.recvfrom(64)
            assert data == b"datagram"
            target.sendto(b"reply", sender)
            assert client.recvfrom(64) == (b"reply", endpoint)
            return sender

        def listening(rule):
            state = rule_state("first", rule, lambda r: r["protocol"] == "both" and r["bound"] and not r["error"])
            ip, port = state["bound"].rsplit(":", 1)
            return (ip, int(port))

        def exchange(endpoint):
            with socket.create_connection(endpoint, timeout=6) as tcp, tcp.makefile("rb") as reply:
                assert reply.readline() == b"ready\n"
                tcp.sendall(b"stream")
                udp_round_trip(endpoint)
                tcp.shutdown(socket.SHUT_WR)
                assert reply.read() == b"maerts"

        with socket.socket(type=socket.SOCK_DGRAM) as occupied:
            occupied.bind(("127.0.0.1", 0))
            endpoint = occupied.getsockname()
            partial = [*args, "--protocol", "both", "--listen", str(endpoint[1])]
            try:
                call("first", "forward", "add", "blocked-local", *partial)
            except subprocess.CalledProcessError as error:
                assert "bind forward" in error.stderr, error.stderr
            else:
                raise AssertionError("Created a combined rule with UDP already bound")
            assert "blocked-local" not in json.loads(call("first", "status", "--json"))["forwards"]
            call("first", "forward", "add", "retry-reverse", "--remote", *partial)
            rule_state("first", "retry-reverse", lambda r: r["error"] and not r["bound"])
            with socket.socket() as released:
                released.bind(endpoint)
        assert listening("retry-reverse") == endpoint
        exchange(endpoint)
        call("first", "forward", "remove", "retry-reverse")

        for rule, flags in [("dual-local", []), ("dual-reverse", ["--remote"])]:
            call("first", "forward", "add", rule, *args, *flags, "--listen", "0", "--protocol", "both")
            endpoint = listening(rule)
            exchange(endpoint)
            listed = json.loads(call("host", "forward", "list", "--json"))["peers"]["rules"]["first"]
            assert listed[rule]["protocol"] == "both" and listed[rule]["bound"].endswith(f":{endpoint[1]}")
            if os.name != "nt":
                visible = local_request(root, "first", "status")["forwards"]
                assert rule not in visible and "pull" in visible and "push" in visible
            call("host", "forward", "pause", rule, "--owner", "first")
            assert not rule_state("first", rule, lambda r: not r["enabled"])["bound"]
            with socket.socket() as tcp, socket.socket(type=socket.SOCK_DGRAM) as udp:
                assert tcp.connect_ex(endpoint) != 0
                udp.bind(endpoint)
            call("host", "forward", "resume", rule, "--owner", "first")
            exchange(listening(rule))
            call("first", "forward", "remove", rule)

        if os.name != "nt":
            # Android also creates the rule on its paired gateway through this peer operation.
            local_request(root, "host", "manage_peer_forward", dual_forwarding=True, owner="first", action={
                "op": "create", "name": "managed dual", "protocol": "both", "direction": "remote",
                "listen": "127.0.0.1:0", "target": f"127.0.0.1:{tcp_target}",
            })
            rules = json.loads(call("host", "forward", "list", "--json"))["peers"]["rules"]["first"]
            rule, = [key for key, value in rules.items() if value.get("name") == "managed dual"]
            assert rules[rule]["protocol"] == "both"
            exchange(listening(rule))
            call("host", "forward", "remove", rule, "--owner", "first")

        call("first", "forward", "add", "expand", *args, "--listen", "0")
        bound = rule_state("first", "expand", lambda r: r["bound"])["bound"]
        ip, port = bound.rsplit(":", 1)
        endpoint = (ip, int(port))
        edit = ["forward", "edit", "expand", *args, "--listen", bound]
        with socket.socket(type=socket.SOCK_DGRAM) as occupied:
            occupied.bind(endpoint)
            try:
                call("first", *edit, "--protocol", "both")
            except subprocess.CalledProcessError as error:
                assert "bind forward" in error.stderr, error.stderr
            else:
                raise AssertionError("A half-bound dual rule replaced the working TCP rule")
            assert rule_state("first", "expand", lambda r: r["protocol"] == "tcp")["bound"] == bound
            with socket.create_connection(endpoint, timeout=6) as tcp, tcp.makefile("rb") as reply:
                assert reply.readline() == b"ready\n"
        call("first", *edit, "--protocol", "both")
        assert listening("expand") == endpoint
        original_udp = udp_round_trip(endpoint)
        call("first", *edit, "--protocol", "udp")
        assert udp_round_trip(endpoint) == original_udp
        call("first", *edit, "--protocol", "both")
        assert udp_round_trip(endpoint) == original_udp
        call("host", "forward", "edit", "expand", "--owner", "first", "--remote",
             "--listen", bound, "--target", str(tcp_target), "--name", "both sockets")
        assert listening("expand") == endpoint
        assert 'protocol = "both"' in (root / "first.toml").read_text()
        exchange(endpoint)
        call("first", *edit, "--protocol", "tcp")
        with socket.socket(type=socket.SOCK_DGRAM) as released:
            released.bind(endpoint)
        call("first", "forward", "remove", "expand")
    print("PASS: one dual rule for simultaneous TCP and UDP, ephemeral port, both directions, peer management, rollback and live protocol edits")


def check_port_groups(root, call, rule_state):
    ip = "127.0.0.1"

    def reserve(count):
        # Find consecutive ports free on both transports without assuming a fixed test range.
        for _ in range(40):
            with contextlib.ExitStack() as pool:
                try:
                    pairs = []
                    for i in range(count):
                        tcp = pool.enter_context(socket.socket())
                        tcp.bind((ip, base + i if i else 0))
                        if not i:
                            base = tcp.getsockname()[1]
                            if base + count > 65536:
                                break
                        udp = pool.enter_context(socket.socket(type=socket.SOCK_DGRAM))
                        udp.bind((ip, base + i))
                        pairs.append((tcp, udp))
                    else:
                        return base, pairs, pool.pop_all()
                except OSError:
                    continue
        raise AssertionError("No consecutive TCP/UDP test ports available")

    for option, flags in [("--listen", []), ("--target", ["--remote"])]:
        base, _, listeners = reserve(3)
        listeners.close()
        ports = f"{base + 2},{base}-{base + 1}"
        args = ["same-ports", "--peer", "host", *flags, option, ports]
        call("first", "forward", "add", *args)
        state = rule_state("first", "same-ports", lambda r: r["bound"])
        assert state["bound"] == state["listen"] == state["target"] == f"{ip}:{ports}"
        try:
            call("first", "forward", "edit", *args)
            raise AssertionError("An edit silently filled a missing endpoint")
        except subprocess.CalledProcessError as e:
            assert e.returncode == 2 and ("--target" if option == "--listen" else "--listen") in e.stderr
        call("first", "forward", "remove", "same-ports")
    print("PASS: either endpoint can supply a range and list on creation, but not on edit")

    target, pairs, servers = reserve(3)
    with servers:
        for tcp, udp in pairs:
            tcp.listen()
            tcp.settimeout(6)
            udp.settimeout(6)

        def exchange(ports, order):
            assert len(ports) == len(order)
            for port, index in zip(ports, order):
                endpoint = (ip, port)
                tcp, udp = pairs[index]
                with socket.create_connection(endpoint, timeout=6) as client, tcp.accept()[0] as service:
                    client.sendall(b"test")
                    client.shutdown(socket.SHUT_WR)
                    with service.makefile("rb") as reader:
                        assert reader.read() == b"test"
                    service.sendall(b"ok")
                    with client.makefile("rb") as reader:
                        assert reader.read(2) == b"ok"
                with socket.socket(type=socket.SOCK_DGRAM) as client:
                    client.settimeout(6)
                    client.sendto(b"ping", endpoint)
                    packet, source = udp.recvfrom(32)
                    assert packet == b"ping"
                    udp.sendto(b"video", source)
                    assert client.recvfrom(32) == (b"video", endpoint)

        for reverse in (False, True):
            base, _, listeners = reserve(4)
            listeners.close()
            ports = [base + 2, base, base + 1]
            listen = f"{ports[0]},{base}-{base + 1}"
            dest = f"{target}-{target + 2}"
            rule = "group-reverse" if reverse else "group-local"
            flags = ["--remote"] if reverse else []
            args = ["--peer", "host", *flags, "--protocol", "both", "--listen", listen, "--target", dest]
            with socket.socket(type=socket.SOCK_DGRAM) as occupied:
                occupied.bind((ip, ports[-1]))
                if reverse:
                    call("first", "forward", "add", rule, *args)
                    rule_state("first", rule, lambda r: r["error"] and not r["bound"])
                else:
                    try:
                        call("first", "forward", "add", rule, *args)
                        raise AssertionError("Saved a partially bound port group")
                    except subprocess.CalledProcessError as e:
                        assert str(ports[-1]) in e.stderr, e.stderr
                    assert rule not in json.loads(call("first", "status", "--json"))["forwards"]
                with socket.socket(type=socket.SOCK_DGRAM) as released:
                    released.bind((ip, ports[0]))
            if not reverse:
                call("first", "forward", "add", rule, *args)
            rule_state("first", rule, lambda r: r["bound"] == f"{ip}:{listen}" and not r["error"])
            shared = json.loads(call("host", "forward", "list", "--json"))["peers"]["rules"]["first"]
            assert shared[rule]["target"] == f"{ip}:{dest}" and shared[rule]["listen"] == f"{ip}:{listen}"
            assert (root / "first.toml").read_text().count(f"[forwards.{rule}]") == 1
            exchange(ports, [0, 1, 2])

            # Keep two ports, reorder them, replace one, and change the target order from the peer.
            edited = f"{base + 1}-{base + 2},{base + 3}"
            new_dest = f"{target + 2},{target},{target + 1}"
            edit = ["forward", "edit", rule, "--owner", "first", "--listen", edited, "--target", new_dest]
            if not reverse:
                edit.append("--remote")
                with socket.socket(type=socket.SOCK_DGRAM) as busy:
                    busy.bind((ip, base + 3))
                    try:
                        call("host", *edit)
                        raise AssertionError("A failed group edit changed the existing mappings")
                    except subprocess.CalledProcessError as e:
                        assert "bind forward" in e.stderr, e.stderr
                    exchange(ports, [0, 1, 2])
            call("host", *edit)
            rule_state("first", rule, lambda r: r["bound"] == f"{ip}:{edited}" and r["protocol"] == "both")
            exchange(range(base + 1, base + 4), [2, 0, 1])
            call("host", "forward", "pause", rule, "--owner", "first")
            # A peer cannot bypass its default 32-port quota by growing a paused rule.
            try:
                call("host", "forward", "edit", rule, "--owner", "first", "--listen", "15000-15032",
                     "--target", "15000-15032")
                raise AssertionError("A peer expanded its rule beyond the limit")
            except subprocess.CalledProcessError as e:
                assert "port limit for this device" in e.stderr, e.stderr
            for port in range(base, base + 4):
                with socket.socket(type=socket.SOCK_DGRAM) as free:
                    free.bind((ip, port))
            call("first", "forward", "resume", rule)
            rule_state("first", rule, lambda r: r["bound"] == f"{ip}:{edited}")
            exchange(range(base + 1, base + 4), [2, 0, 1])
            call("first", "forward", "remove", rule)
    print("PASS: single-record ranges and lists, ordered TCP/UDP in both directions, rollback, retry, peer edit and pause/resume")


def check_paused_forward_creation(root, call, rule_state, target):
    for peer_request in (False, True):
        for direction in ("local", "remote"):
            with socket.socket() as occupied:
                occupied.bind(("127.0.0.1", 0))
                occupied.listen()
                listen = f"127.0.0.1:{occupied.getsockname()[1]}"
                rule = dict(name="moved paused", listen=listen, target=target, direction=direction)
                if peer_request:
                    local_request(root, "host", "manage_peer_forward", owner="first",
                                  action=dict(op="create", paused=True, **rule))
                else:
                    local_request(root, "first", "create_paused_forward", rule=dict(peer="host", **rule))
                rules = json.loads(call("first", "status", "--json"))["forwards"]
                rule_id, = [key for key, value in rules.items() if value.get("name") == rule["name"]]
                assert rules[rule_id]["enabled"] is False and not rules[rule_id]["bound"], rules[rule_id]
                assert rules["pull"]["enabled"] and rules["push"]["enabled"]
            call("first", "forward", "resume", rule_id)
            rule_state("first", rule_id, lambda r: r["bound"] == listen and r["enabled"])
            call("first", "forward", "remove", rule_id)
    print("PASS: local and peer creation preserve a paused rule in both directions with its port occupied")


def check_shared_forwards(root, call, start, rule_state, target_port):
    peers = ("first", "second", "unpaired")
    ids = {name: call(name, "identity", str(root / (name + ".key"))) for name in peers}
    address = f"127.0.0.1:{target_port}"
    host_file = root / "host.toml"
    host_file.write_text(
        f'version=1\n[peers.first]\nendpoint_id="{ids["first"]}"\n'
        f'[peers.second]\nendpoint_id="{ids["second"]}"\n')
    host_process, host = start("host")

    def greeting(bound):
        ip, port = bound.rsplit(":", 1)
        with socket.create_connection((ip, int(port)), timeout=8) as connection:
            try:
                with connection.makefile("rb") as reply:
                    return reply.readline()
            except ConnectionResetError:
                return b""

    listeners = {}
    for name in peers:
        (root / (name + ".toml")).write_text(
            f'version=1\n[peers.host]\nendpoint_id="{host["device_id"]}"\nticket="{host["ticket"]}"\n')
        start(name)
        call(name, "forward", "add", "pull", "--peer", "host", "--listen", "0", "--target", address)
        listeners[name] = rule_state(name, "pull", lambda rule: rule["bound"])["bound"]
    reverse = {}
    for name in peers[:2]:
        assert greeting(listeners[name]) == b"ready\n", name
        call(name, "forward", "add", "push", "--remote", "--peer", "host", "--listen", "0", "--target", address)
        reverse[name] = rule_state(name, "push", lambda rule: rule["bound"])["bound"]
        assert greeting(reverse[name]) == b"ready\n", name
    assert greeting(listeners["unpaired"]) == b"", "Unpaired identity could reach a local target"
    check_udp_forwards(root, call, rule_state, listeners, reverse)
    check_dual_forwards(root, call, rule_state, target_port)
    check_port_groups(root, call, rule_state)
    if os.name != "nt":
        check_paused_forward_creation(root, call, rule_state, address)
    call("unpaired", "forward", "add", "push", "--remote", "--peer", "host", "--listen", "0", "--target", address)
    rule_state("unpaired", "push", lambda rule: not rule["bound"] and
               any(reason in (rule["error"] or "") for reason in ("DENIED", "peer not paired")))

    def directory(node):
        return json.loads(call(node, "forward", "list", "--json"))["peers"]["rules"]

    call("host", "forward", "add", "private", "--peer", "second", "--listen", "0", "--target", address)
    shared = directory("host")
    for peer in peers[:2]:
        assert shared[peer]["pull"]["direction"] == "remote"
        assert shared[peer]["push"]["direction"] == "local"
        assert shared[peer]["push"]["bound"] == reverse[peer]
    assert set(directory("first")["host"]) == set(), "Third-party rule was disclosed"
    try:
        call("first", "forward", "remove", "private", "--owner", "host")
        raise AssertionError("Unrelated peer modified a rule")
    except subprocess.CalledProcessError as error:
        assert "Unknown forwarding rule for this pairing" in error.stderr, error.stderr
    assert "private" in directory("second")["host"]
    call("host", "forward", "pause", "pull", "--owner", "first")
    assert not rule_state("first", "pull", lambda r: not r["bound"])["enabled"]
    assert directory("host")["first"]["pull"]["enabled"] is False
    assert greeting(listeners["second"]) == b"ready\n"
    call("host", "forward", "resume", "pull", "--owner", "first")
    resumed_pull = rule_state("first", "pull", lambda r: r["bound"])["bound"]
    assert greeting(resumed_pull) == b"ready\n"
    # Rebind a local rule to a different interface on the same port and update its display name.
    pull_port = resumed_pull.rsplit(":", 1)[1]
    call("first", "forward", "edit", "pull", "--peer", "host", "--listen", f"0.0.0.0:{pull_port}", "--target", address)
    assert rule_state("first", "pull", lambda r: r["bound"] == f"0.0.0.0:{pull_port}")["bound"] == f"0.0.0.0:{pull_port}"
    assert greeting(f"127.0.0.1:{pull_port}") == b"ready\n"
    call("first", "forward", "edit", "pull", "--name", "Web UI", "--peer", "host", "--listen", f"0.0.0.0:{pull_port}", "--target", address)
    assert json.loads(call("first", "status", "--json"))["forwards"]["pull"]["name"] == "Web UI"
    assert rule_state("first", "pull", lambda r: r["bound"] == f"0.0.0.0:{pull_port}")["bound"] == f"0.0.0.0:{pull_port}"
    assert greeting(f"127.0.0.1:{pull_port}") == b"ready\n"
    # Update display name and flip direction from the other endpoint, keeping its view of the two addresses.
    call("host", "forward", "edit", "pull", "--name", "Shared Web", "--owner", "first", "--listen", "0", "--target", address)
    edited = rule_state("first", "pull", lambda r: r["direction"] == "remote" and r["bound"])
    assert edited["name"] == "Shared Web"
    assert directory("host")["first"]["pull"]["direction"] == "local"
    assert directory("host")["first"]["pull"]["name"] == "Shared Web"
    assert greeting(edited["bound"]) == b"ready\n"
    call("host", "forward", "remove", "pull", "--owner", "first")
    assert "pull" not in directory("host")["first"]
    assert "pull" in json.loads(call("second", "status", "--json"))["forwards"]

    # One host target can be reverse-forwarded to the same listen port on multiple different peers
    # with the exact same display name, while the same receiving host cannot reuse a listen port.
    with socket.socket() as reserve:
        reserve.bind(("127.0.0.1", 0))
        shared_port = reserve.getsockname()[1]
    call("host", "forward", "add", "web-first", "--name", "web", "--remote", "--peer", "first", "--listen", str(shared_port), "--target", address)
    call("host", "forward", "add", "web-second", "--name", "web", "--remote", "--peer", "second", "--listen", str(shared_port), "--target", address)
    host_forwards = json.loads(call("host", "status", "--json"))["forwards"]
    assert host_forwards["web-first"]["name"] == "web" and host_forwards["web-second"]["name"] == "web"
    # Wait for first to release or test port conflict on the same receiving peer:
    try:
        call("host", "forward", "add", "web-first-dup", "--remote", "--peer", "first", "--listen", str(shared_port), "--target", address)
        raise AssertionError("Duplicate listen port on the same receiving peer was allowed")
    except subprocess.CalledProcessError as error:
        assert "already forwarded" in error.stderr, error.stderr
    # On localhost, two local forwards cannot reuse the same listen port even for different peers.
    call("host", "forward", "add", "local-a", "--peer", "first", "--listen", "0", "--target", address)
    local_port = json.loads(call("host", "status", "--json"))["forwards"]["local-a"]["bound"].rsplit(":", 1)[1]
    call("host", "forward", "edit", "local-a", "--peer", "first", "--listen", local_port, "--target", address)
    try:
        call("host", "forward", "add", "local-b", "--peer", "second", "--listen", local_port, "--target", address)
        raise AssertionError("Duplicate listen port on this receiving host was allowed")
    except subprocess.CalledProcessError as error:
        assert "already used" in error.stderr, error.stderr
    call("host", "forward", "remove", "local-a")
    call("host", "forward", "remove", "web-first")
    call("host", "forward", "remove", "web-second")

    if hasattr(signal, "SIGSTOP"):
        check_peer_queries(root, call, host_process)

    print("PASS: forward and reverse TCP, same-name rules on different owners, shared targets across receiving peers, per-receiver duplicate port block, bilateral list/edit/rename/pause/resume/remove, same-port rebind, third-party and unpaired isolation")


def check_unpair(root, keys, call, start, wait, echo_port):
    def wait_confirmation():
        deadline = time.monotonic() + 70
        while time.monotonic() < deadline:
            if not json.loads(call("client", "status", "--json"))["pairing"].get("pending_unpairs"):
                return
            time.sleep(.4)
        raise AssertionError("Peer did not confirm the saved unpair notice")

    address = f"127.0.0.1:{echo_port}"
    spare = call("spare", "identity", str(root / "spare.key"))
    (root / "host.toml").write_text(
        f'version=1\ndevice_name="Host"\n[peers.client]\nendpoint_id="{keys["client"]}"\n')
    host_process, host = start("host")
    peer = f'endpoint_id="{keys["host"]}"\nticket="{host["ticket"]}"\n'
    (root / "client.toml").write_text(
        f'version=1\ndevice_name="Client"\n[peers.host]\n{peer}[peers.other-name]\n{peer}'
        f'[peers.spare]\nendpoint_id="{spare}"\n'
        f'[forwards.pull]\npeer="host"\nlisten="127.0.0.1:0"\ntarget="{address}"\n'
        f'[forwards.push]\npeer="other-name"\ndirection="remote"\nlisten="127.0.0.1:0"\ntarget="{address}"\n'
        # A restored local pairing supersedes a notice that still has time for delivery.
        f'[pending_unpairs."{keys["host"]}"]\nname="Host"\nticket="{host["ticket"]}"\nrequest_id="restored"\n'
        f'expires_at_ms={int(time.time() * 1000) + 120_000}\n')
    client, _ = start("client")
    wait_confirmation()
    assert json.loads(call("host", "status", "--json"))["peers"] == {"client": keys["client"]}
    rules = wait("client", lambda s: all(r["bound"] for r in s["forwards"].values()))["forwards"]
    addresses = [(ip, int(port)) for ip, port in (r["bound"].rsplit(":", 1) for r in rules.values())]
    with contextlib.ExitStack() as stack:
        flows = [stack.enter_context(socket.create_connection(addr, timeout=8)) for addr in addresses]
        for flow in flows:
            flow.sendall(b"x")
            assert flow.recv(1) == b"x"
        udp_client = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
        udp_target = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
        udp_target.bind(("127.0.0.1", 0))
        udp_client.settimeout(6)
        udp_target.settimeout(6)
        associations = []
        for rule_id, flags in [("udp-pull", []), ("udp-push", ["--remote"])]:
            call("client", "forward", "add", rule_id, "--protocol", "udp", "--peer", "host", *flags,
                 "--listen", "0", "--target", str(udp_target.getsockname()[1]))
            state = wait("client", lambda s: s["forwards"][rule_id]["bound"])
            ip, port = state["forwards"][rule_id]["bound"].rsplit(":", 1)
            dest = (ip, int(port))
            udp_client.sendto(b"before unpair", dest)
            data, source = udp_target.recvfrom(64)
            assert data == b"before unpair"
            udp_target.sendto(b"ready", source)
            assert udp_client.recvfrom(64) == (b"ready", dest)
            associations.append((dest, source))
        assert "locally" in call("client", "pair", "remove", "other-name")
        for flow in flows:
            try:
                assert flow.recv(1) == b"", "An unpaired connection still carries data"
            except ConnectionResetError:
                pass
        for dest, source in associations:
            for sock, addr in [(udp_client, dest), (udp_target, source)]:
                with contextlib.suppress(ConnectionResetError, ConnectionRefusedError):
                    sock.sendto(b"revoked", addr)
        for sock in (udp_client, udp_target):
            sock.settimeout(.4)
            try:
                sock.recvfrom(64)
                raise AssertionError("An unpaired UDP association still carries data")
            except (socket.timeout, ConnectionResetError, ConnectionRefusedError):
                pass
    def cleaned(state):
        assert state["peers"] == {"spare": spare} and state["forwards"] == {}
    cleaned(json.loads(call("client", "status", "--json")))
    wait("host", lambda s: not s["peers"])
    wait_confirmation()
    for dest, _ in associations:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            probe.bind(dest)
    for addr in addresses:
        with socket.socket() as probe:
            probe.settimeout(2)
            assert probe.connect_ex(addr) != 0, "Forward still listening"
    client.terminate()
    client.wait(timeout=10)
    client, restarted = start("client")
    cleaned(restarted)
    remote = json.loads(call("host", "status", "--json"))
    assert not remote["peers"]

    def pair_again():
        call("client", "pair", "join", call("host", "pair", "code"))
        incoming = wait("host", lambda s: s["pairing"]["incoming"])["pairing"]["incoming"][0]
        call("host", "pair", "accept", keys["client"])
        wait("client", lambda s: s["peers"].get("Host") == keys["host"])
        return incoming["request_id"]

    pair_again()
    if hasattr(signal, "SIGSTOP"):
        wait("client", lambda s: s["peer_connections"].get("Host"))
        # The host sends neither a reply nor a disconnect. Local revocation must still return.
        host_process.send_signal(signal.SIGSTOP)
        try:
            started = time.monotonic()
            assert "locally" in call("client", "pair", "remove", keys["host"][:8])
            assert time.monotonic() - started < 4, "Local unpair waited for a network reply"
        finally:
            host_process.kill()
            host_process.wait(timeout=10)
    else:
        host_process.terminate()
        host_process.wait(timeout=10)
        assert "locally" in call("client", "pair", "remove", keys["host"][:8])
    client.terminate()
    client.wait(timeout=10)
    client, state = start("client")
    assert state["pairing"]["pending_unpairs"] == ["Host"] and "Host" not in state["peers"]
    assert call("client", "pair", "status") == "No pairing in progress."
    # Keep the old notice to simulate a late retry after another approved pairing.
    path = root / "client.toml"
    saved_profile = path.read_bytes()
    client_scope = b"client.toml"
    notice_fields = "profile, endpoint_id, name, ticket, request_id, pairing_id, expires_at_ms"
    save_notice = f"INSERT OR REPLACE INTO pending_unpairs({notice_fields}) VALUES (?, ?, ?, ?, ?, ?, ?)"
    with state_database(root) as db:
        saved_notice = db.execute(f"SELECT {notice_fields} FROM pending_unpairs WHERE profile=? AND endpoint_id=?",
                                  (client_scope, keys["host"])).fetchone()
    assert saved_notice is not None
    _, host = start("host")

    wait_confirmation()
    assert not json.loads(call("host", "status", "--json"))["peers"]
    generation = pair_again()
    client.terminate()
    client.wait(timeout=10)
    path.write_bytes(saved_profile)
    with state_database(root) as db:
        db.execute(save_notice, saved_notice)
    client, _ = start("client")
    wait_confirmation()
    assert json.loads(call("host", "status", "--json"))["peers"] == {"Client": keys["client"]}
    # This peer is offline and has no ticket.
    call("client", "pair", "remove", spare[:8])
    status = json.loads(call("client", "status", "--json"))
    assert not status["peers"]
    assert status["pairing"]["pending_unpairs"] == ["spare"]
    client.terminate()
    client.wait(timeout=10)
    now = int(time.time() * 1000)
    deadline = state_value(root, "SELECT expires_at_ms FROM pending_unpairs WHERE profile=? AND endpoint_id=?",
                           (client_scope, spare))
    assert now < deadline <= now + 120_000
    assert "pending_unpairs" not in path.read_text()
    stable = file_snapshot(path)
    # Restart near expiry. The second notice would revoke a real pairing if sent.
    with state_database(root) as db:
        db.execute("UPDATE pending_unpairs SET expires_at_ms=? WHERE profile=? AND endpoint_id=?",
                   (now + 3000, client_scope, spare))
        db.execute(save_notice, (client_scope, keys["host"], "Host", host["ticket"], "expired", generation, 1))
    start("client")
    wait("client", lambda s: not s["pairing"].get("pending_unpairs")
         and state_value(root, "SELECT count(*) FROM pending_unpairs WHERE profile=?", (client_scope,)) == 0)
    assert file_snapshot(path) == stable
    assert json.loads(call("host", "status", "--json"))["peers"] == {"Client": keys["client"]}
    print("PASS: unpair closes live TCP and UDP in both directions, releases listeners, removes all identity aliases, "
          "returns locally on disconnect, retries only to the saved deadline, deletes expired notices on disk "
          "and preserves restored and newer pairings")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--ipc-transport", choices=("socket", "fifo"), help="override IPC for the two foreground gateways")
    parser.add_argument("--client", choices=("paxri", "paxri-gui"), default="paxri",
                        help="client executable to use for gateway commands")
    parser.add_argument("--probe", action="store_true", help="test a foreground probe and Ctrl-C on Unix")
    parser.add_argument("--unpair", action="store_true", help="revoke an online or offline device and its active forwards")
    parser.add_argument("--pairing-only", action="store_true", help="exercise expiring pairing codes, rotation and bilateral approval")
    parser.add_argument("--native-terminal", action="store_true", help="exercise a native PTY between two local Linux gateways")
    parser.add_argument("--terminal-forwarding", action="store_true", help="test CLI reattachment, native X11 windows and SSH agent signatures on Linux")
    parser.add_argument("--session-tools", action="store_true", help="check the tool environment between two unprivileged gateways")
    parser.add_argument("--pair-listen", action="store_true", help="exercise temporary invitation issuers and listeners")
    parser.add_argument("--no-ipc", action="store_true", help="serve provisioned peers without a local control socket")
    parser.add_argument("--oneshot", action="store_true", help="exercise temporary gateways over private named pipes")
    parser.add_argument("--pipe-exec", action="store_true", help="check binary command I/O between two unprivileged gateways")
    parser.add_argument("--file-copy", action="store_true", help="copy files and directories between two isolated gateways")
    parser.add_argument("--forwarding", action="store_true", help="exercise shared forwarding and management from both endpoints")
    parser.add_argument("--permissions", action="store_true", help="check global and per-device permissions")
    parser.add_argument("--update", action="store_true", help="guard gateway updates during file transfers on Unix sockets")
    parser.add_argument("--lifecycle", action="store_true", help="exercise background launch, restart and stop")
    args = parser.parse_args()
    if args.update and (os.name != "posix" or args.ipc_transport == "fifo"):
        parser.error("--update requires Unix socket IPC")
    if (args.native_terminal or args.terminal_forwarding) and (not sys.platform.startswith("linux") or os.geteuid() == 0):
        parser.error("these terminal checks require a standard Linux user")
    bins = args.bin_dir.resolve()
    suffix = ".exe" if os.name == "nt" else ""
    cli, gateway = (str(bins / (n + suffix)) for n in (args.client, "paxri-gateway"))

    if args.probe:
        if os.name != "posix":
            parser.error("--probe checks Unix process replacement and SIGINT")
        return asyncio.run(check_foreground_probe(cli))
    if args.lifecycle:
        return check_lifecycle(cli)

    with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
        root = Path(tmp)
        if args.pair_listen:
            return asyncio.run(check_pair_listener(root, cli))
        target = stack.enter_context(TargetServer(("127.0.0.1", 0), Target))
        threading.Thread(target=target.serve_forever, daemon=True).start()
        stack.callback(target.shutdown)
        finish_first = stack.enter_context(TargetServer(("127.0.0.1", 0), FinishFirst))
        finish_first.received = threading.Event()
        threading.Thread(target=finish_first.serve_forever, daemon=True).start()
        stack.callback(finish_first.shutdown)
        streaming = stack.enter_context(TargetServer(("127.0.0.1", 0), StreamingEcho))
        threading.Thread(target=streaming.serve_forever, daemon=True).start()
        stack.callback(streaming.shutdown)

        def ipc(node):
            return f"test-{root.name}-{node}" if os.name == "nt" else str(root / (node + ".sock"))

        def call(node, *args):
            return subprocess.check_output([cli, "--ipc", ipc(node), *args], encoding="utf-8", stderr=subprocess.PIPE).strip()

        def wait(node, condition, timeout=14):
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                state = json.loads(call(node, "status", "--json"))
                if condition(state):
                    return state
                time.sleep(.08)
            raise AssertionError(f"Timed out waiting for pairing on {node}")

        def rule_state(node, name, match):
            end = time.monotonic() + 25
            while time.monotonic() < end:
                rule = json.loads(call(node, "status", "--json"))["forwards"][name]
                if match(rule):
                    return rule
                time.sleep(.1)
            raise AssertionError(f"Forward {name} did not reach expected state: {rule}")

        keys = {node: call(node, "identity", str(root / (node + ".key"))) for node in ("client", "host")}

        def start(node, key=None):
            log = stack.enter_context((root / (node + ".log")).open("a+", encoding="utf-8"))
            env = None
            if args.native_terminal or args.terminal_forwarding:
                env = {**os.environ, "SHELL": "/bin/sh", "NO_COLOR": "1", "COLORTERM": ""}
            if args.terminal_forwarding:
                for name in ("SSH_AUTH_SOCK", "DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY"):
                    env.pop(name, None)
            transport_args = ["--ipc-transport", args.ipc_transport] if args.ipc_transport else []
            if args.update:
                transport_args.append("--user-managed")
            process = subprocess.Popen([gateway, *transport_args, "--no-relay", "--config", str(root / (node + ".toml")),
                                        "--key", str(key or root / (node + ".key")), "--ipc", ipc(node)], stderr=log, env=env)

            def stop():
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=12)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()

            stack.callback(stop)
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    log.seek(0)
                    raise RuntimeError(log.read())
                try:
                    return process, json.loads(call(node, "status", "--json"))
                except subprocess.CalledProcessError:
                    time.sleep(0.1)
            raise RuntimeError(f"{node} IPC did not become ready")

        if args.unpair:
            return check_unpair(root, keys, call, start, wait, streaming.server_address[1])
        if args.forwarding:
            return check_shared_forwards(root, call, start, rule_state, target.server_address[1])
        if args.native_terminal:
            check_native_terminal(root, keys, call, start, cli, ipc, wait)
            return
        if args.pairing_only:
            check_pairing(root, keys, call, start, target.server_address[1], wait)
            return

        (root / "host.toml").write_text(f'''version=1
device_name="host"
[peers.client]
endpoint_id="{keys['client']}"
''')
        host_process, host = start("host")
        assert host["device_id"] == keys["host"]
        ticket = call("host", "ticket")
        with socket.socket() as reserve:
            reserve.bind(("127.0.0.1", 0))
            listen_port = reserve.getsockname()[1]
        client_config = f'''version=1
[peers.host]
endpoint_id="{keys['host']}"
ticket="{ticket}"
'''
        if args.terminal_forwarding:
            client_config += "\n[gui.controls]\nssh_agent_forwarding=true\n"
        if args.oneshot:
            check_oneshot_pairing(root, cli, call, wait, keys["host"])
            with tempfile.TemporaryDirectory(dir=root) as directory:
                invalid = Path(directory) / "config.toml"
                invalid.write_text("version=0\n")
                failed = subprocess.run([cli, "--oneshot", "--profile", invalid, "status", "--json"],
                                        capture_output=True, timeout=30)
                assert failed.returncode != 0
                assert b"unsupported configuration version 0" in failed.stderr, failed.stderr
                assert not (invalid.parent / "gateway.log").exists()
            profile = root / "client.toml"
            profile.write_text(client_config + '\n[gateway]\nstartup="temporary"\n[network]\nrelay_urls=[]\ndirectory_urls=[]\n')
            key = root / "device.key"
            (root / "client.key").rename(key)
            temporary = [cli, "--oneshot", "--profile", str(profile)]
            snapshot = subprocess.run([*temporary, "status", "--json"], check=True, capture_output=True,
                                      timeout=30)
            assert json.loads(snapshot.stdout)["peers"] == {"host": keys["host"]}
            source = root / "fifo-upload.bin"
            remote = root / "fifo-received.bin"
            downloaded = root / "fifo-downloaded.bin"
            source.write_bytes(bytes(range(256)) * 4096)
            for src, dst in [(str(source), f"host:{remote}"), (f"host:{remote}", str(downloaded))]:
                subprocess.run([*temporary, "cp", src, dst], check=True, capture_output=True, timeout=30)
            assert source.read_bytes() == downloaded.read_bytes()
            print("PASS: command-owned status and file uploads/downloads")
            check_pipe(temporary)
            data = bytes(range(256)) * 1024
            echo = subprocess.run([*temporary, "connect", "host", str(target.server_address[1])],
                                  input=data, capture_output=True, timeout=20)
            assert echo.returncode == 0 and echo.stdout == b"ready\n" + data[::-1], echo.stderr
            for _ in range(6):
                finish_first.received.clear()
                asyncio.run(check_remote_eof([*temporary, "connect", keys["host"][:8], str(finish_first.server_address[1])]))
                assert finish_first.received.wait(5), "one-shot exit lost bytes sent after remote FIN"
            # Exercise automatic selection with an isolated default user profile and socket.
            if sys.platform.startswith("linux") and not Path("/run/paxri/gateway.sock").exists():
                user = root / "paxri"
                user.mkdir()
                shutil.copyfile(profile, user / "node.toml")  # previous default on upgrade
                os.link(key, user / "device.key")
                env = {**os.environ, "XDG_CONFIG_HOME": str(root), "XDG_RUNTIME_DIR": str(root)}
                env.pop("PAXRI_IPC", None)
                with subprocess.Popen([cli, "pair", "join", call("host", "pair", "code")], env=env,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE) as join:
                    try:
                        wait("host", lambda s: any(p["device_id"] == keys["client"] for p in s["pairing"]["incoming"]))
                        call("host", "pair", "accept", keys["client"][:8])
                        out, err = join.communicate(timeout=20)
                        assert join.returncode == 0 and out.strip() == b"Paired with host.", err
                    finally:
                        if join.poll() is None:
                            join.kill()
                assert (user / "config.toml").is_file() and not (user / "node.toml").exists()
                def auto():
                    return subprocess.run([cli, "exec", "--pipe", "host", "--", sys.executable, "-c", "print(42)"],
                                          env=env, capture_output=True, timeout=30)
                result = auto()
                assert result.returncode == 0 and result.stdout.strip() == b"42", result
                assert not (root / ".paxri" / "gateway.sock").exists()
                # An explicitly started socket gateway is shared by normal CLI commands.
                subprocess.run([cli, "gateway", "start"], env=env, check=True, capture_output=True, timeout=40)
                try:
                    result = auto()
                    assert result.returncode == 0 and result.stdout.strip() == b"42", result
                finally:
                    subprocess.run([cli, "gateway", "stop"], env=env, check=True, capture_output=True, timeout=20)
            # A forced one-shot command cannot steal an externally managed gateway's identity.
            start("client", key=key)
            conflict = subprocess.run([*temporary, "connect", "host", "22"], capture_output=True, timeout=8)
            assert conflict.returncode and b"Another gateway is using this device key" in conflict.stderr, conflict
            print("PASS: temporary TCP half-close, short device ID, identity exclusion and reuse")
            return
        (root / "client.toml").write_text(client_config)
        direct, status = start("client")
        assert not status["forwards"] and not host["forwards"]
        if args.no_ipc:
            invitation = call("host", "pair", "code")
            host_process.terminate()
            host_process.wait(15)
            path = root / "host.toml"
            path.write_text(f'version=1\n[peers.client]\nendpoint_id="{keys["client"]}"\nticket="{status["ticket"]}"\n'
                            f'[forwards.test]\npeer="client"\nlisten="127.0.0.1:{listen_port}"\n'
                            f'target="127.0.0.1:{target.server_address[1]}"\n')
            unused = root / "unused" / "gateway.sock"
            args_host = [gateway, "--no-ipc", "--no-relay", "--config", path, "--key", root / "host.key"]
            log_path = root / "standalone.log"
            log = stack.enter_context(log_path.open("wb"))
            host = subprocess.Popen(args_host, env={**os.environ, "PAXRI_IPC": str(unused)}, stderr=log)
            try:
                deadline = time.monotonic() + 15
                while b"local IPC disabled" not in log_path.read_bytes():
                    assert host.poll() is None and time.monotonic() < deadline, log_path.read_text()
                    time.sleep(.1)
                cmd = 'import os; assert "PAXRI_IPC" not in os.environ; print(os.environ["PAXRI_CALLER_ID"])'
                assert call("client", "exec", "--pipe", "host", "--", sys.executable, "-c", cmd) == keys["client"]
                with socket.create_connection(("127.0.0.1", listen_port), timeout=12) as sock:
                    sock.sendall(b"paired gateway")
                    sock.shutdown(socket.SHUT_WR)
                    assert sock.makefile("rb").read() == b"ready\nyawetag deriap"
                fresh = root / "guest" / "config.toml"
                fresh.parent.mkdir()
                fresh.write_text('version=1\n[network]\nrelay_urls=[]\ndirectory_urls=[]\n')
                denied = subprocess.run([cli, "--oneshot", "--profile", fresh, "pair", "join", invitation],
                                        capture_output=True, timeout=25)
                assert denied.returncode and b"New pairing is disabled" in denied.stderr, denied.stderr
                assert not unused.parent.exists()
            finally:
                host.terminate()
                host.wait(15)
            print("PASS: standalone exec, caller environment, configured forward and rejection of a valid invitation")
            return
        if args.terminal_forwarding:
            wait("client", lambda s: s.get("peer_capabilities", {}).get("host", {}).get("terminal_forwarding"))
            helper = Path(__file__).with_name("check-terminal-forwarding.py")
            subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 800x600x24 -nolisten tcp -noreset",
                            sys.executable, str(helper), cli, ipc("client"), str(root)], check=True, timeout=90)
            return
        if args.permissions:
            return check_permissions(root, call, cli, ipc, wait, rule_state, target.server_address[1])
        if args.session_tools:
            wait("client", lambda s: s["peer_connections"].get("host"))
            return check_session_tools(root, keys, call, cli)
        if args.update:
            wait("client", lambda s: s["peer_connections"].get("host"))
            return check_update(root, call, direct, start, wait, streaming.server_address[1])
        if args.pipe_exec:
            wait("client", lambda s: s["peer_connections"].get("host"))
            client = [cli, "--ipc", ipc("client")]
            check_pipe(client)
            if sys.platform.startswith("linux"):
                if shutil.which("rsync"):
                    check_rsync_resume(client, root)
                else:
                    print("SKIP: rsync resume checks require rsync")
            return
        if args.file_copy:
            return check_file_copy(root, cli, ipc, keys["host"][:8])
        command = [cli, "--ipc", ipc("client"), "connect", "host"]
        payload = bytes(range(256)) * 1024
        echo = subprocess.run([cli, "--ipc", ipc("client"), "connect", keys["host"][:8], str(target.server_address[1])],
                              input=payload, capture_output=True, timeout=15)
        assert echo.returncode == 0 and echo.stdout == b"ready\n" + payload[::-1], echo.stderr
        duplex = subprocess.run([*command, str(streaming.server_address[1])], input=payload, capture_output=True, timeout=15)
        assert duplex.returncode == 0 and duplex.stdout == payload, duplex.stderr
        asyncio.run(check_remote_eof([*command, str(finish_first.server_address[1])]))
        assert finish_first.received.wait(5)
        with socket.socket() as unused:
            unused.bind(("127.0.0.1", 0))
            refused_port = str(unused.getsockname()[1])
        denial = subprocess.run([*command, refused_port], input=b"", capture_output=True, timeout=10)
        assert denial.returncode != 0 and not denial.stdout and b"TARGET_REFUSED" in denial.stderr
        direct.terminate()
        direct.wait(timeout=12)
        print("PASS: stdio TCP access with no forwards, binary data, EOF in both orders and target refusal")
        (root / "client.toml").write_text(client_config + f'''[forwards.test]
listen="127.0.0.1:{listen_port}"
peer="host"
target="{target.server_address[1]}"
[forwards.refused]
listen="127.0.0.1:0"
peer="host"
target="{refused_port}"
''')
        process, status = start("client")

        def connect(state, rule):
            host, port = state["forwards"][rule]["bound"].rsplit(":", 1)
            return socket.create_connection((host, int(port)), timeout=8)

        with connect(status, "test") as conn, conn.makefile("rb") as replies:
            assert replies.readline() == b"ready\n"  # target speaks first
            call("client", "forward", "pause", "test")
            assert json.loads(call("client", "status", "--json"))["forwards"]["test"]["bound"] is None
            try:
                with connect(status, "test"):
                    raise AssertionError("paused listener accepted a connection")
            except ConnectionRefusedError:
                pass
            conn.sendall(payload)
            conn.shutdown(socket.SHUT_WR)
            assert replies.read() == payload[::-1]  # half-close, data survives pause
        with connect(status, "refused") as conn:
            assert conn.recv(64) == b""
        deadline = time.monotonic() + 3
        while "TARGET_REFUSED" not in (root / "client.log").read_text(encoding="utf-8"):
            assert time.monotonic() < deadline, "missing target refusal for local forward"
            time.sleep(.02)
        with socket.socket() as blocker:
            blocker.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            blocker.bind(("127.0.0.1", listen_port))
            blocker.listen()
            try:
                call("client", "forward", "resume", "test")
                raise AssertionError("port collision was not reported")
            except subprocess.CalledProcessError as error:
                assert "bind forward" in error.stderr
            assert json.loads(call("client", "status", "--json"))["forwards"]["test"]["bound"] is None
        call("client", "forward", "resume", "test")
        resumed = json.loads(call("client", "status", "--json"))
        with connect(resumed, "test") as conn, conn.makefile("rb") as replies:
            assert replies.readline() == b"ready\n"

        process.kill()  # stale socket recovery after a crash, same key and rules
        process.wait(timeout=10)
        with socket.socket() as blocker:
            blocker.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            blocker.bind(("127.0.0.1", listen_port))
            blocker.listen()
            _, restarted = start("client")
            assert restarted["device_id"] == keys["client"]
            assert restarted["forwards"]["test"]["bound"] is None
            assert "bind forward" in (restarted["forwards"]["test"]["error"] or "")
        call("client", "forward", "resume", "test")
        restarted = json.loads(call("client", "status", "--json"))
        with connect(restarted, "test") as conn, conn.makefile("rb") as replies:
            assert replies.readline() == b"ready\n"
        print("PASS: paired TCP forwarding, server greeting, 256 KiB after half-close, "
              "pause/resume, bind conflict, target refusal and gateway crash recovery")

        # Both directions work with just the pairing.
        with TargetServer(("127.0.0.1", 0), Target) as extra:
            threading.Thread(target=extra.serve_forever, daemon=True).start()
            target_port = str(extra.server_address[1])
            call("client", "forward", "add", "pull", "--peer", "host", "--listen", "0", "--target", target_port)
            state = json.loads(call("client", "status", "--json"))
            call("client", "forward", "add", "push", "--remote", "--peer", "host", "--listen", "0", "--target", target_port)
            reverse = rule_state("client", "push", lambda f: f["bound"])
            assert reverse["direction"] == "remote" and reverse["bound"].startswith("127.0.0.1:")
            with connect(state, "pull") as conn, conn.makefile("rb") as replies:
                assert replies.readline() == b"ready\n"
                conn.sendall(payload)
                conn.shutdown(socket.SHUT_WR)
                assert replies.read() == payload[::-1]
            remote_state = {"forwards": {"push": reverse}}
            with connect(remote_state, "push") as first, first.makefile("rb") as replies:
                assert replies.readline() == b"ready\n"  # server speaks before the peer TCP client
                with connect(remote_state, "push") as second, second.makefile("rb") as other:
                    assert other.readline() == b"ready\n"
                    second.sendall(payload)
                    second.shutdown(socket.SHUT_WR)
                    assert other.read() == payload[::-1]
                # Scope incoming sockets to the right listener even while another rule is active.
                call("client", "forward", "add", "sibling", "--remote", "--peer", "host", "--listen", "0",
                     "--target", str(streaming.server_address[1]))
                sibling = rule_state("client", "sibling", lambda f: f["bound"])
                with connect({"forwards": {"sibling": sibling}}, "sibling") as other, other.makefile("rb") as echo:
                    other.sendall(b"sibling")
                    other.shutdown(socket.SHUT_WR)
                    assert echo.read() == b"sibling"
                links = json.loads(call("client", "status", "host", "--json"))["connections"]
                assert len(links) == 1 and links[0]["streams"]["listen"] == 2, links
                call("client", "forward", "remove", "sibling")
                call("client", "forward", "pause", "push")
                try:
                    with connect(remote_state, "push"):
                        raise AssertionError("paused remote listener accepted a connection")
                except ConnectionRefusedError:
                    pass
                first.sendall(b"still open")
                first.shutdown(socket.SHUT_WR)
                assert replies.read() == b"nepo llits"
            call("client", "forward", "resume", "push")
            rule_state("client", "push", lambda f: f["bound"])
            call("client", "forward", "remove", "push")
            call("client", "forward", "remove", "pull")
            extra.shutdown()
        print("PASS: local and remote TCP listeners, concurrent streams and half-close through pause")


if __name__ == "__main__":
    main()
