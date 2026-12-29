"""fxplain: an ordinary VM worker with no `fx.sealed` and no interface.json (no-seal regression).

Its network is not sealed: it can reach the address that the seal refuses to fxproof, and no
breach is recorded for it.
"""

import platform
import socket

from iii import register_worker

worker = register_worker()


def probe(payload):
    try:
        with socket.create_connection((str(payload["host"]), int(payload["port"])), timeout=5) as conn:
            conn.sendall(b"fxplain\n")
        return {"ok": True}
    except OSError as error:
        return {"ok": False, "errno": error.errno, "error": type(error).__name__}


def whoami(payload):
    return {"kernel": platform.release(), "machine": platform.machine()}


worker.register_function("fxplain::probe", probe)
worker.register_function("fxplain::whoami", whoami)
