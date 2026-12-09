#!/usr/bin/env python3
"""IT-4's mock network on the host: a DNS server and TLS endpoints a guest with `egress = "nat"`
reaches through its slot's default route (spec §7.2 IT-4).

    mocknet.py serve STATE_DIR      # DNS on 198.18.0.53:53 (UDP+TCP), TLS on .11/.12:443
    mocknet.py ca STATE_DIR         # a test CA (ca.pem, ca.key)
    mocknet.py leaves STATE_DIR TARGET_UNIX_S
                                    # right.pem: valid around TARGET; wrong.pem: expired 1 h before

The zone is STATE_DIR/zone.json ({"name": "ip"}; a missing `*.it.test` name is NXDOMAIN), read
on every query, so a test flips answers while a snapshot sleeps. Every other name goes to
1.1.1.1: the bake boot resolves through the recipe's nameservers too (Paperclip downloads). The TLS endpoints read their leaf
(`right.pem`/`wrong.pem` + key) on every connection. Needs root (port 53, 443) and
python3-cryptography.
"""

import datetime
import json
import os
import socket
import socketserver
import ssl
import struct
import sys
import threading

DNS_IP = "198.18.0.53"
UPSTREAM = ("1.1.1.1", 53)
ZONE = "it.test"
TLS = {"198.18.0.11": "right", "198.18.0.12": "wrong"}


def zone(state):
    try:
        with open(os.path.join(state, "zone.json")) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def upstream(q):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.settimeout(3)
        s.sendto(q, UPSTREAM)
        return s.recv(65535)


def answer(state, q):
    """A DNS reply to query `q`: A records from the zone, NXDOMAIN (rcode 3) for the rest of
    `it.test`, anything else from upstream."""
    qid, _flags, qd = struct.unpack(">HHH", q[:6])
    i, labels = 12, []
    while q[i]:
        labels.append(q[i + 1 : i + 1 + q[i]].decode("ascii", "replace"))
        i += 1 + q[i]
    qend = i + 5
    name = ".".join(labels).lower()
    qtype = struct.unpack(">H", q[i + 1 : i + 3])[0]
    if name != ZONE and not name.endswith("." + ZONE):
        return upstream(q)
    ip = zone(state).get(name)
    with open(os.path.join(state, "queries.log"), "a") as log:
        log.write(f"{name} {qtype} -> {ip or 'NXDOMAIN'}\n")
    question = q[12:qend]
    if ip is None:
        return struct.pack(">HHHHHH", qid, 0x8183, 1, 0, 0, 0) + question
    if qtype != 1:  # AAAA and others: no data
        return struct.pack(">HHHHHH", qid, 0x8180, 1, 0, 0, 0) + question
    rr = b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 0, 4) + socket.inet_aton(ip)
    return struct.pack(">HHHHHH", qid, 0x8180, 1, 1, 0, 0) + question + rr


def serve(state):
    class Udp(socketserver.BaseRequestHandler):
        def handle(self):
            data, sock = self.request
            try:
                sock.sendto(answer(state, data), self.client_address)
            except OSError:
                pass  # upstream timed out: the client retries

    class Tcp(socketserver.BaseRequestHandler):
        def handle(self):
            n = struct.unpack(">H", self.request.recv(2))[0]
            try:
                r = answer(state, self.request.recv(n))
            except OSError:
                return
            self.request.sendall(struct.pack(">H", len(r)) + r)

    class TlsHandler(socketserver.BaseRequestHandler):
        def handle(self):
            which = TLS[self.server.server_address[0]]
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.load_cert_chain(os.path.join(state, f"{which}.pem"), os.path.join(state, f"{which}.key"))
            try:
                with ctx.wrap_socket(self.request, server_side=True) as s:
                    s.recv(1)
            except (ssl.SSLError, OSError):
                pass

    socketserver.ThreadingUDPServer.allow_reuse_address = True
    socketserver.ThreadingTCPServer.allow_reuse_address = True
    servers = [socketserver.ThreadingUDPServer((DNS_IP, 53), Udp), socketserver.ThreadingTCPServer((DNS_IP, 53), Tcp)]
    servers += [socketserver.ThreadingTCPServer((ip, 443), TlsHandler) for ip in TLS]
    for s in servers:
        threading.Thread(target=s.serve_forever, daemon=True).start()
    print("mocknet: serving", flush=True)
    threading.Event().wait()


def ca(state):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "propel IT CA")])
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(days=1))
        .not_valid_after(now + datetime.timedelta(days=3650))
        .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True)
        .sign(key, hashes.SHA256())
    )
    with open(os.path.join(state, "ca.pem"), "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.PEM))
    with open(os.path.join(state, "ca.key"), "wb") as f:
        f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))


def leaves(state, target):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    with open(os.path.join(state, "ca.pem"), "rb") as f:
        ca_cert = x509.load_pem_x509_certificate(f.read())
    with open(os.path.join(state, "ca.key"), "rb") as f:
        ca_key = serialization.load_pem_private_key(f.read(), None)
    t = datetime.datetime.fromtimestamp(target, datetime.timezone.utc)
    hour = datetime.timedelta(hours=1)
    # right: valid only around the target time; wrong: expired an hour before it.
    for which, host, nb, na in [("right", "tls-right.it.test", t - hour, t + hour), ("wrong", "tls-wrong.it.test", t - 3 * hour, t - hour)]:
        key = ec.generate_private_key(ec.SECP256R1())
        cert = (
            x509.CertificateBuilder()
            .subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, host)]))
            .issuer_name(ca_cert.subject)
            .public_key(key.public_key())
            .serial_number(x509.random_serial_number())
            .not_valid_before(nb)
            .not_valid_after(na)
            .add_extension(x509.SubjectAlternativeName([x509.DNSName(host)]), critical=False)
            .sign(ca_key, hashes.SHA256())
        )
        with open(os.path.join(state, f"{which}.pem"), "wb") as f:
            f.write(cert.public_bytes(serialization.Encoding.PEM))
        with open(os.path.join(state, f"{which}.key"), "wb") as f:
            f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))


if __name__ == "__main__":
    cmd, state = sys.argv[1], sys.argv[2]
    os.makedirs(state, exist_ok=True)
    {"serve": lambda: serve(state), "ca": lambda: ca(state), "leaves": lambda: leaves(state, float(sys.argv[3]))}[cmd]()
