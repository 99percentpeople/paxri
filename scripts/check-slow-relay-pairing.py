#!/usr/bin/env python3
"""Exercise fresh one-shot pairing through a slow CONNECT proxy in a Linux network namespace."""
import argparse
import asyncio
import base64
import contextlib
import os
import ssl
from pathlib import Path
import subprocess
import sys
import tempfile
import time

DEFAULT_HOME = "usw1-1.relay.n0.iroh.link"
CUSTOM_HOME = "relay.test"
DIRECTORY = "paxri-node-directory.myzzzyearz-e00.workers.dev"
DELAY = 6.25


async def pipe(reader, writer):
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except ConnectionError:
        pass
    finally:
        writer.close()


def certificates(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True)

    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-subj", "/CN=paxri test CA", "-days", "1", "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-subj", f"/CN={CUSTOM_HOME}", "-keyout", "default.key", "-out", "relay.csr")
    (root / "extensions").write_text(f"subjectAltName=DNS:{CUSTOM_HOME},DNS:{DEFAULT_HOME},DNS:{DIRECTORY}\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "relay.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "extensions", "-out", "default.crt")


async def exercise(args, root):
    certificates(root)
    config = root / "relay.toml"
    config.write_text(f'''access.http.url="http://127.0.0.1:3343/check"
http_bind_addr="127.0.0.1:3340"
enable_metrics=false
enable_quic_addr_discovery=false
[tls]
cert_mode="Manual"
cert_dir="{root}"
https_bind_addr="127.0.0.1:3341"
''')
    home = DEFAULT_HOME if args.case == "default" else CUSTOM_HOME
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(root / "default.crt", root / "default.key")
    admissions = {}
    tunnels = []

    async def authorize(reader, writer):
        headers = (await reader.readuntil(b"\r\n\r\n")).lower().split(b"\r\n")
        identity = next(h.split(b":", 1)[1].strip().decode() for h in headers if h.startswith(b"x-iroh-endpoint-id:"))
        admissions.setdefault(identity, time.monotonic())
        body = b"false" if args.case == "denied" else b"true"
        writer.write(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
        await writer.drain()
        writer.close()

    async def directory(reader, writer):
        await reader.readuntil(b"\r\n\r\n")
        body = f'{{"version":1,"ttl_seconds":600,"relays":["https://{CUSTOM_HOME}"]}}'.encode()
        writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: " +
                     str(len(body)).encode() + b"\r\n\r\n" + body)
        await writer.drain()
        writer.close()

    async def proxy(client, output):
        try:
            head = await client.readuntil(b"\r\n\r\n")
            method, authority, _ = head.split(b"\r\n", 1)[0].decode().split()
            host = authority.split(":")[0].rstrip(".")
            serve_directory = args.case == "directory" and host == DIRECTORY
            if args.case == "directory" and host.endswith(".relay.n0.iroh.link"):
                # Official relay dials stall while the directory supplies the only working node.
                await client.read()
                return
            if method != "CONNECT" or (host != home and not serve_directory):
                output.write(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                await output.drain()
                return
            await asyncio.sleep(DELAY)
            output.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            await output.drain()
            reader, upstream = await asyncio.open_connection("127.0.0.1", 3344 if serve_directory else 3341)
            if not serve_directory:
                tunnels.append(time.monotonic())
            await asyncio.gather(pipe(client, upstream), pipe(reader, output))
        except (ConnectionError, asyncio.IncompleteReadError):
            pass
        finally:
            output.close()

    cli = args.bin_dir.resolve() / "paxri"
    env = {k: v for k, v in os.environ.items() if k.lower() not in
           {"http_proxy", "https_proxy", "all_proxy", "no_proxy", "ssl_cert_file", "ssl_cert_dir"}}
    addr = "http://127.0.0.1:3342"
    env.update(HTTP_PROXY=addr, HTTPS_PROXY=addr, SSL_CERT_FILE=str(root / "ca.pem"), NO_PROXY="")
    children = []

    async def paxri(name, *command):
        directory = root / name
        directory.mkdir()
        profile = directory / "config.toml"
        profile.write_text("version=1\n" + ("" if args.case in ("default", "directory") else
                           f'[network]\ndirectory_urls=[]\nrelay_urls=["https://{home}"]\n'))
        with (directory / "stderr").open("wb") as log:
            proc = await asyncio.create_subprocess_exec(
                str(cli), "--oneshot", "--profile", str(profile), "pair", *command,
                env=env, stdout=asyncio.subprocess.PIPE, stderr=log)
        children.append(proc)
        return proc

    async with contextlib.AsyncExitStack() as stack:
        await stack.enter_async_context(await asyncio.start_server(proxy, "127.0.0.1", 3342))
        await stack.enter_async_context(await asyncio.start_server(authorize, "127.0.0.1", 3343))
        await stack.enter_async_context(await asyncio.start_server(directory, "127.0.0.1", 3344, ssl=tls))
        with (root / "relay.log").open("wb") as log:
            server = await asyncio.create_subprocess_exec(
                str(args.relay_bin.resolve()), "-c", str(config), stderr=log, stdout=log,
                env={**os.environ, "NO_PROXY": "*", "no_proxy": "*"})
        try:
            start = time.monotonic()
            issuer = await paxri("issuer", "listen", "--auto-accept", "--timeout", "30")
            code = (await asyncio.wait_for(issuer.stdout.readline(), 31)).strip()
            elapsed = time.monotonic() - start
            if args.case == "denied":
                assert not code and await issuer.wait() != 0
                issuer_id = subprocess.check_output([cli, "identity", root / "issuer/device.key"], text=True).strip()
                assert issuer_id in admissions, "relay must have denied the issuer itself"
                assert "No address candidates" in (root / "issuer/stderr").read_text()
                print(f"Denied relay authentication: no code after {elapsed:.2f}s")
                return
            assert code.startswith(b"paxri1.endpoint"), (root / "issuer/stderr").read_text()[-500:]
            ticket = code.split(b".")[1][len(b"endpoint"):].upper()
            wire = base64.b32decode(ticket + b"=" * (-len(ticket) % 8))
            # Postcard v1 ticket: version, 32-byte endpoint ID, candidate count, relay variant.
            assert wire[0] == 0 and wire[33:35] == bytes([1, 0]) and home.encode() in wire, "expected one relay and no IPs"
            assert admissions[wire[1:33].hex()] <= start + elapsed, "issuer must authenticate before printing"
            assert tunnels and DELAY <= elapsed < 20, elapsed
            peer = await paxri("peer", "join", code.decode())
            out = await asyncio.wait_for(peer.stdout.read(), 30)
            assert await peer.wait() == 0 and b"Paired with" in out, (root / "peer/stderr").read_text()[-500:]
            assert await asyncio.wait_for(issuer.wait(), 5) == 0, (root / "issuer/stderr").read_text()[-500:]
            print(f"{args.case}: first code at {elapsed:.2f}s, only {home}, bilateral pairing succeeded")
        finally:
            for proc in [*children, server]:
                if proc.returncode is None:
                    with contextlib.suppress(ProcessLookupError):
                        proc.terminate()
                await proc.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--relay-bin", type=Path, default=Path("target/debug/iroh-relay"))
    parser.add_argument("--case", choices=["default", "directory", "explicit", "denied"], default="default")
    args = parser.parse_args()
    if os.environ.get("PAXRI_SLOW_RELAY_CHILD") != "1":
        # Only the fresh namespace is changed. TCP loopback routing works without assigning
        # an interface address that the CLI could accidentally include in its invitation.
        setup = 'ip link set lo up && ip addr flush dev lo && ip route add local 127.0.0.0/8 dev lo && exec "$@"'
        os.execvpe("unshare", ["unshare", "-Urn", "sh", "-ec", setup, "sh", sys.executable, *sys.argv],
                   {**os.environ, "PAXRI_SLOW_RELAY_CHILD": "1"})
    with tempfile.TemporaryDirectory(prefix="paxri-slow-home-") as directory:
        asyncio.run(exercise(args, Path(directory)))
