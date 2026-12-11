#!/usr/bin/env python3
"""A minimal offline-mode Minecraft client for the zero-kick reset IT (run.sh it13), stdlib only.

It joins ADDR as NAME into Play, waits for a `ClientboundTransferPacket`, reconnects to the host
and port the packet names with handshake intent 3 (transfer), and joins into Play again; then it
stays (answering keep-alives) until the file STOP exists. Each step is a JSON line on stdout:

  {"event": "play", "n": 1, "protocol": 777, "t": …}         joined (n = 1, then 2 after the transfer)
  {"event": "transfer", "host": "127.0.0.1", "port": 25600, "t": …}
  {"event": "stage", "n": 1, "stage": "slp", "t": …}                the status ping starts (the first event)
  {"event": "stage", "n": 1 | 2, "stage": "connected" | "login_finished" | "configured", "t": …}
  {"event": "kicked", "reason": …}  /  {"event": "error", "error": …}  (and exit 1)

`t` is time.monotonic() in seconds. The packet ids are Paper 26.3's (protocol 777), from the
server's own `--reports` (packets.json): a server on another protocol is refused, so a Paper bump
fails here first, asking for this table to be updated.

Login: Handshake → Login Start → (Set Compression) → Login Success → Login Acknowledged.
Configuration: Known Packs ↔ Known Packs, keep-alive/ping answered, Finish Configuration →
Acknowledge Finish Configuration. Play: Login (join game) is "in Play".
"""

import argparse
import hashlib
import json
import os
import select
import socket
import struct
import sys
import time
import zlib

PROTOCOL = 777  # Minecraft / Paper 26.3

# Login, clientbound / serverbound.
L_DISCONNECT, L_HELLO, L_FINISHED, L_COMPRESSION, L_CUSTOM_QUERY, L_COOKIE_REQUEST = 0x00, 0x01, 0x02, 0x03, 0x04, 0x05
LS_HELLO, LS_CUSTOM_QUERY_ANSWER, LS_ACKNOWLEDGED, LS_COOKIE_RESPONSE = 0x00, 0x02, 0x03, 0x04
# Configuration.
C_COOKIE_REQUEST, C_DISCONNECT, C_FINISH, C_KEEP_ALIVE, C_PING, C_KNOWN_PACKS, C_CODE_OF_CONDUCT = (
    0x00, 0x02, 0x03, 0x04, 0x05, 0x0F, 0x14)
CS_CLIENT_INFORMATION, CS_COOKIE_RESPONSE, CS_FINISH, CS_KEEP_ALIVE, CS_PONG, CS_KNOWN_PACKS, CS_ACCEPT_COC = (
    0x00, 0x01, 0x03, 0x04, 0x05, 0x07, 0x09)
# Play.
P_DISCONNECT, P_KEEP_ALIVE, P_LOGIN, P_PING, P_TRANSFER = 0x20, 0x2D, 0x32, 0x3E, 0x84
PS_KEEP_ALIVE, PS_PONG = 0x1C, 0x2D


class Kicked(Exception):
    pass


def varint(v):
    v &= 0xFFFFFFFF
    out = bytearray()
    while True:
        b = v & 0x7F
        v >>= 7
        if v:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def read_varint(buf, at=0):
    v = 0
    for i in range(5):
        b = buf[at]
        at += 1
        v |= (b & 0x7F) << (7 * i)
        if not b & 0x80:
            if v & 0x80000000:
                v -= 1 << 32
            return v, at
    raise ValueError("VarInt too long")


def string(s):
    b = s.encode()
    return varint(len(b)) + b


def read_string(buf, at=0):
    n, at = read_varint(buf, at)
    return buf[at:at + n].decode(errors="replace"), at + n


def offline_uuid(name):
    h = bytearray(hashlib.md5(("OfflinePlayer:" + name).encode()).digest())
    h[6] = (h[6] & 0x0F) | 0x30
    h[8] = (h[8] & 0x3F) | 0x80
    return bytes(h)


class Conn:
    def __init__(self, host, port, timeout):
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.threshold = -1

    def recv_exact(self, n):
        out = bytearray()
        while len(out) < n:
            chunk = self.sock.recv(n - len(out))
            if not chunk:
                raise ConnectionError("the server closed the connection")
            out += chunk
        return bytes(out)

    def recv_varint(self):
        v = 0
        for i in range(5):
            b = self.recv_exact(1)[0]
            v |= (b & 0x7F) << (7 * i)
            if not b & 0x80:
                return v
        raise ValueError("VarInt too long")

    def send(self, pid, payload=b""):
        body = varint(pid) + payload
        if self.threshold >= 0:
            if len(body) >= self.threshold:
                body = varint(len(body)) + zlib.compress(body)
            else:
                body = varint(0) + body
        self.sock.sendall(varint(len(body)) + body)

    def recv(self):
        data = self.recv_exact(self.recv_varint())
        if self.threshold >= 0:
            size, at = read_varint(data)
            data = zlib.decompress(data[at:]) if size else data[at:]
        pid, at = read_varint(data)
        return pid, data[at:]

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


def emit(**kv):
    kv["t"] = time.monotonic()
    print(json.dumps(kv), flush=True)


def status_protocol(host, port, timeout):
    c = Conn(host, port, timeout)
    try:
        c.sock.sendall(frame(0, varint(-1) + string(host) + struct.pack(">H", port) + varint(1)) + frame(0))
        pid, payload = c.recv()
        if pid != 0:
            raise ValueError("status answered with packet %#x" % pid)
        return json.loads(read_string(payload)[0])["version"]["protocol"]
    finally:
        c.close()


def frame(pid, payload=b""):
    body = varint(pid) + payload
    return varint(len(body)) + body


def join(host, port, name, intent, timeout, n):
    """Logs in and configures; returns the connection once in Play (after the Login packet).
    Each stage is a `stage` event (n, name), to see where a slow join spends its time."""
    c = Conn(host, port, timeout)
    emit(event="stage", n=n, stage="connected")
    c.send(0x00, varint(PROTOCOL) + string(host) + struct.pack(">H", port) + varint(intent))
    c.send(LS_HELLO, string(name) + offline_uuid(name))
    # Login.
    while True:
        pid, p = c.recv()
        if pid == L_COMPRESSION:
            c.threshold = read_varint(p)[0]
        elif pid == L_FINISHED:
            emit(event="stage", n=n, stage="login_finished")
            c.send(LS_ACKNOWLEDGED)
            break
        elif pid == L_DISCONNECT:
            raise Kicked("login: " + read_string(p)[0])
        elif pid == L_HELLO:
            raise Kicked("the server is in online mode")
        elif pid == L_CUSTOM_QUERY:
            c.send(LS_CUSTOM_QUERY_ANSWER, varint(read_varint(p)[0]) + b"\x00")
        elif pid == L_COOKIE_REQUEST:
            c.send(LS_COOKIE_RESPONSE, string(read_string(p)[0]) + b"\x00")
    # Configuration.
    c.send(CS_CLIENT_INFORMATION,
           string("en_us") + bytes([2]) + varint(0) + b"\x01" + bytes([0x7F]) + varint(1) + b"\x00\x01" + varint(0))
    while True:
        pid, p = c.recv()
        if pid == C_KNOWN_PACKS:
            c.send(CS_KNOWN_PACKS, p)  # the same packs: this client "has" the server's own
        elif pid == C_KEEP_ALIVE:
            c.send(CS_KEEP_ALIVE, p)
        elif pid == C_PING:
            c.send(CS_PONG, p)
        elif pid == C_CODE_OF_CONDUCT:
            c.send(CS_ACCEPT_COC)
        elif pid == C_COOKIE_REQUEST:
            c.send(CS_COOKIE_RESPONSE, string(read_string(p)[0]) + b"\x00")
        elif pid == C_DISCONNECT:
            raise Kicked("configuration: %r" % p[:200])
        elif pid == C_FINISH:
            emit(event="stage", n=n, stage="configured")
            c.send(CS_FINISH)
            break
    # Play: the Login packet means we are in.
    while True:
        pid, p = c.recv()
        if pid == P_LOGIN:
            return c
        if pid == P_DISCONNECT:
            raise Kicked("play: %r" % p[:200])
        if pid == P_KEEP_ALIVE:
            c.send(PS_KEEP_ALIVE, p)


def serve_play(c, until):
    """Answers keep-alives and pings until `until()` says stop; returns a transfer's
    (host, port) if one arrives first."""
    # Poll between packets only: a timeout inside one would drop the bytes read so far and
    # desynchronise the stream (a stalled nested-virt runner can pause mid-chunk).
    c.sock.settimeout(30)
    while not until():
        if not select.select([c.sock], [], [], 0.2)[0]:
            continue
        pid, p = c.recv()
        if pid == P_TRANSFER:
            host, at = read_string(p)
            port, _ = read_varint(p, at)
            return host, port
        if pid == P_KEEP_ALIVE:
            c.send(PS_KEEP_ALIVE, p)
        elif pid == P_PING:
            c.send(PS_PONG, p)
        elif pid == P_DISCONNECT:
            raise Kicked("play: %r" % p[:200])
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--addr", required=True, help="HOST:PORT")
    ap.add_argument("--name", required=True)
    ap.add_argument("--stop", required=True, help="exit once this file exists")
    ap.add_argument("--transfer-timeout", type=float, default=120.0)
    ap.add_argument("--no-transfer", action="store_true", help="join, then stay until STOP")
    a = ap.parse_args()
    host, port = a.addr.rsplit(":", 1)
    port = int(port)

    def stopped():
        return os.path.exists(a.stop)

    try:
        emit(event="stage", n=1, stage="slp")
        proto = status_protocol(host, port, 10)
        if proto != PROTOCOL:
            raise RuntimeError("the server speaks protocol %d; this client's packet ids are for %d" % (proto, PROTOCOL))
        c = join(host, port, a.name, 2, 30, 1)
        emit(event="play", n=1, protocol=proto)
        if a.no_transfer:
            serve_play(c, stopped)
            c.close()
            return
        deadline = time.monotonic() + a.transfer_timeout
        to = serve_play(c, lambda: stopped() or time.monotonic() > deadline)
        if to is None:
            raise RuntimeError("no transfer within %.0f s" % a.transfer_timeout)
        emit(event="transfer", host=to[0], port=to[1])
        # As the vanilla client does: leave, then connect where the packet says, intent 3.
        c.close()
        c = join(to[0], to[1], a.name, 3, 30, 2)
        emit(event="play", n=2, protocol=proto)
        serve_play(c, stopped)
        c.close()
    except Kicked as e:
        emit(event="kicked", reason=str(e))
        sys.exit(1)
    except Exception as e:  # noqa: BLE001 — report anything, then fail
        emit(event="error", error="%s: %s" % (type(e).__name__, e))
        sys.exit(1)


if __name__ == "__main__":
    main()
