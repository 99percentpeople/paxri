#!/usr/bin/env python3
"""Linux integration fixture invoked by check-gateway.py --terminal-forwarding."""
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import select
import socket
import struct
import subprocess
import sys
import termios
import time

cli, ipc, root_name = sys.argv[1:]
root = Path(root_name)
commands = [cli, "--ipc", ipc]

def run(*args, **kwargs):
    return subprocess.run(args, capture_output=True, check=True, timeout=10, **kwargs).stdout

def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()

class Terminal:
    def __init__(self, stack, *args):
        self.fd, slave = os.openpty()
        stack.callback(os.close, self.fd)
        stack.callback(os.close, slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
        self.proc = subprocess.Popen([*commands, "shell", "host", *args], stdin=slave, stdout=slave, stderr=slave)
        stack.callback(stop, self.proc)
        self.buffer = b""
        end = time.monotonic() + 12
        while termios.tcgetattr(slave)[3] & termios.ICANON:
            if self.proc.poll() is not None or time.monotonic() > end:
                msg = os.read(self.fd, 4096) if select.select([self.fd], [], [], 0)[0] else b""
                raise AssertionError(f"shell did not open: {msg!r}")
            time.sleep(.03)

    def send(self, line):
        os.write(self.fd, line.encode() + b"\r")

    def until(self, pattern):
        end = time.monotonic() + 12
        while True:
            match = re.search(pattern, self.buffer)
            if match:
                self.buffer = self.buffer[match.end():]
                return match
            if not select.select([self.fd], [], [], max(0, end - time.monotonic()))[0]:
                raise AssertionError(f"missing {pattern!r} in {self.buffer[-1300:]!r}")
            self.buffer += os.read(self.fd, 32768)

    def detach(self):
        os.write(self.fd, b"~")
        os.write(self.fd, b".")
        assert self.proc.wait(5) == 0

def identities(agent):
    agent.sendall(b"\0\0\0\x01\x0b")
    with agent.makefile("rb", buffering=0) as reply:
        size, = struct.unpack(">I", reply.read(4))
        payload = bytearray()
        while len(payload) < size:
            part = reply.read(size - len(payload))
            assert part
            payload.extend(part)
        assert payload[0] == 12 and int.from_bytes(payload[1:5], "big") == 1

def shell_features(session_id):
    number, nonce = session_id.split("-")
    key = {"number": int(number), "nonce": int(nonce, 16)}
    request = json.dumps({"version": 1, "command": "managed_terminal", "peer": "host",
                          "action": {"Forwarding": key}}).encode()
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(6)
        stream.connect(ipc)
        stream.sendall(struct.pack(">I", len(request)) + request)
        with stream.makefile("rb") as reader:
            size, = struct.unpack(">I", reader.read(4))
            return json.loads(reader.read(size))["result"]["Ok"]

with contextlib.ExitStack() as stack:
    agent_path = root / "local-agent"
    agent_process = subprocess.Popen(["ssh-agent", "-D", "-a", str(agent_path)], stdout=subprocess.DEVNULL)
    stack.callback(stop, agent_process)
    os.environ["SSH_AUTH_SOCK"] = str(agent_path)
    deadline = time.monotonic() + 5
    while not agent_path.is_socket():
        assert time.monotonic() < deadline
        time.sleep(.02)
    key = root / "test-identity"
    run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key))
    run("ssh-add", str(key))
    public = key.with_suffix(".pub")
    assert b"No sessions" in run(*commands, "shell", "host", "--list")
    # The fixture enables agent forwarding in GUI settings. CLI shells opt in per invocation.
    assert json.loads(run(*commands, "status", "--json"))["gui"]["controls"]["ssh_agent_forwarding"]
    plain_new = Terminal(stack)
    plain_new.send("stty -echo; test -z \"$SSH_AUTH_SOCK\"; printf 'NO_AGENT=%s\\n' \"$?\"; exit")
    plain_new.until(rb"NO_AGENT=0\r?\n")
    assert plain_new.proc.wait(5) == 0
    agent_only = Terminal(stack, "--agent", "--shell", "/bin/sh")
    agent_only.send(f"stty -echo; ssh-add -T {public} && test -z \"$DISPLAY\"; printf 'AGENT_ONLY=%s\\n' \"$?\"; exit")
    agent_only.until(rb"AGENT_ONLY=0\r?\n")
    assert agent_only.proc.wait(5) == 0
    terminal = Terminal(stack, "-AX")
    terminal.send("stty -echo; printf '\\nSTATE=%s|%s|%s|%s\\n' \"$$\" \"$DISPLAY\" \"$XAUTHORITY\" \"$SSH_AUTH_SOCK\"")
    state = terminal.until(rb"STATE=(\d+)\|(127\.0\.0\.1:\d+\.0)\|([^|\r\n]+)\|([^\r\n]+)\r?\n")
    pid, display, auth, remote_agent = (v.decode() for v in state.groups())
    assert Path(remote_agent).is_socket() and (Path(auth).parent.stat().st_mode & 0o077) == 0
    initial_cookie = Path(auth).read_bytes()
    terminal.send(f"ssh-add -T {public}; printf 'SIGNED=%s\\n' \"$?\"")
    terminal.until(rb"SIGNED=0\r?\n")
    terminal.send("ssh-add -D >/dev/null 2>&1; printf 'DENIED=%s\\n' \"$?\"")
    terminal.until(rb"DENIED=[1-9]\d*\r?\n")
    assert b"ED25519" in run("ssh-add", "-l")
    wrong = root / "wrong.Xauthority"
    wrong.touch(mode=0o600)
    run("xauth", "-f", str(wrong), input=f"add {display} . {os.urandom(16).hex()}\n".encode())
    def remote_test(*cmd):
        return subprocess.run([*commands, "exec", "--pipe", "host", "--", *cmd], capture_output=True, timeout=5)
    assert remote_test("env", f"DISPLAY={display}", f"XAUTHORITY={wrong}", "xdpyinfo").returncode != 0
    terminal.send("xmessage -center -title paxri-forwarding-check -buttons OK:37 -default OK -timeout 15 test; printf 'WINDOW=%s\\n' \"$?\"")
    window = run("xdotool", "search", "--sync", "--onlyvisible", "--name", "^paxri-forwarding-check$").splitlines()[0]
    assert b"Map State: IsViewable" in run("xwininfo", "-id", window)
    run("xdotool", "windowfocus", "--sync", window)
    run("xdotool", "key", "Return")
    terminal.until(rb"WINDOW=37\r?\n")
    full_id = re.search(rb"\b(\d+-[0-9a-f]{16})\b", run(*commands, "shell", "host", "--list")).group(1).decode()
    assert shell_features(full_id) == {"agent": True, "x11": True}
    conn = stack.enter_context(socket.socket(socket.AF_UNIX))
    conn.settimeout(4)
    conn.connect(remote_agent)
    identities(conn)
    terminal.detach()
    assert conn.recv(1) == b""
    assert remote_test("env", f"SSH_AUTH_SOCK={remote_agent}", "ssh-add", "-l").returncode != 0
    assert remote_test("env", f"DISPLAY={display}", f"XAUTHORITY={auth}", "xdpyinfo").returncode != 0
    plain = Terminal(stack, "--attach", full_id.split("-")[0])
    plain.until(rb"WINDOW=37\r?\n")
    plain.send("printf 'RESUMED=%s\\n' \"$$\"")
    plain.until(f"RESUMED={pid}\\r?\\n".encode())
    plain.send("ssh-add -l >/dev/null 2>&1; printf 'PLAIN=%s\\n' \"$?\"")
    plain.until(rb"PLAIN=[1-9]\d*\r?\n")
    resumed = Terminal(stack, "--attach", full_id, "-AX")
    plain.proc.wait(5)
    assert Path(auth).read_bytes() != initial_cookie
    resumed.send(f"ssh-add -T {public} && xdpyinfo >/dev/null; printf 'RESTORED=%s\\n' \"$?\"")
    resumed.until(rb"RESTORED=0\r?\n")
    old_auth = root / "previous.Xauthority"
    old_auth.write_bytes(initial_cookie)
    assert remote_test("env", f"DISPLAY={display}", f"XAUTHORITY={old_auth}", "xdpyinfo").returncode != 0
    takeover_conn = stack.enter_context(socket.socket(socket.AF_UNIX))
    takeover_conn.settimeout(4)
    takeover_conn.connect(remote_agent)
    identities(takeover_conn)
    final_view = Terminal(stack, "--attach", full_id)
    resumed.proc.wait(5)
    assert takeover_conn.recv(1) == b""
    final_view.send("exit 23")
    assert final_view.proc.wait(5) == 23
    assert b"No sessions" in run(*commands, "shell", "host", "--list")
    assert not Path(remote_agent).exists() and not Path(auth).exists()
    print("PASS: X11 window and input, cookie rejection and rotation, real agent signing, management denial, detach revocation, reattach/replay/PID and cleanup")
