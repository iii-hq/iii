"""Run the registration test through a loopback TLS proxy to a running engine."""

import os
import select
import socket
import socketserver
import ssl
import subprocess
import sys
import tempfile
import threading
from pathlib import Path


def server_context(root):
    def openssl(args):
        subprocess.run(["openssl", *args.split()], cwd=root, check=True)

    openssl(
        "req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=TestCA "
        "-keyout ca.key -out ca.pem -addext basicConstraints=critical,CA:TRUE"
    )
    openssl(
        "req -newkey rsa:2048 -nodes -subj /CN=localhost -keyout server.key -out server.csr"
    )
    (root / "server.ext").write_text(
        "subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n"
    )
    openssl(
        "x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial "
        "-days 1 -extfile server.ext -out server.pem"
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "server.pem", root / "server.key")
    return context


def relay(client, engine):
    # Keep both directions of the TLS socket on one thread.
    while True:
        ready, _, _ = select.select([client, engine], [], [], 20)
        if not ready:
            return
        for source in ready:
            target = engine if source is client else client
            data = source.recv(65536)
            if not data:
                return
            target.sendall(data)


def check(root, context, engine_port, command, trusted):
    connected = threading.Event()
    rejected = threading.Event()

    class Proxy(socketserver.BaseRequestHandler):
        def handle(self):
            self.request.settimeout(20)
            try:
                client = context.wrap_socket(self.request, server_side=True)
            except ssl.SSLError as error:
                if error.reason == "TLSV1_ALERT_UNKNOWN_CA":
                    rejected.set()
                    return
                raise
            connected.set()
            with (
                client,
                socket.create_connection(
                    ("127.0.0.1", engine_port), timeout=20
                ) as engine,
            ):
                relay(client, engine)

    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Proxy) as server:
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = os.environ.copy()
        env.pop("SSL_CERT_DIR", None)
        env["SSL_CERT_FILE"] = str(root / ("ca.pem" if trusted else "empty.pem"))
        env["III_TEST_WSS_URL"] = f"wss://127.0.0.1:{server.server_address[1]}"
        try:
            result = subprocess.run(
                command,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                check=False,
            )
        finally:
            server.shutdown()
    if trusted:
        if result.returncode or not connected.is_set():
            raise RuntimeError(f"registration with the test CA failed\n{result.stdout}")
        print("Registered over WSS with the test CA")
    else:
        # A timeout alone could be a network failure or an empty trust store.
        if (
            not result.returncode
            or "TIMEOUT" not in result.stdout
            or connected.is_set()
            or not rejected.is_set()
        ):
            raise RuntimeError(
                f"expected the client to reject the test CA\n{result.stdout}"
            )
        print("Bundled roots alone rejected the test CA")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / "empty.pem").touch()
        context = server_context(root)
        for trusted in (True, False):
            check(root, context, int(sys.argv[1]), sys.argv[2:], trusted)
