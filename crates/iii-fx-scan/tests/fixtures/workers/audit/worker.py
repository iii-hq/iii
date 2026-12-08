"""Worker `audit`: the auditor. It appends each event to a file.

It observes two functions of other workers. It does not run them: it reads
what each one does, and writes it to the audit log.
Each operation that touches the world has a type: `fx[E](value)`.
"""

import json
import os
import time
import urllib.request

from client import iii
from fx import Config, File, Host, Post, Write, fx
from workers import NotesGetInput, notes

# The client of the worker is in client.py. The bindings in workers.py use
# the same one, so the worker has one connection to the engine.


# What the worker reaches. Each type names one thing, once.
class AuditLog(File):
    path = "/work/audit.log"


# A restore reads the note back, through the binding of `notes::get`.
# Any other event goes to the audit log.
def log(event):
    if event.get("event") == "restore":
        payload: NotesGetInput = {"tenant": event.get("tenant"), "id": event.get("id")}
        return notes.get(payload)
    with fx[Write[AuditLog]](open("audit.log", "a")) as file:
        file.write(json.dumps(event) + "\n")
    return {"ok": True}


def record(event):
    with fx[Write[AuditLog]](open("audit.log", "a")) as file:
        file.write(json.dumps(event) + "\n")
    return {"ok": True}


iii.register_function("audit::log", log)
iii.register_function("audit::record", record)

# A function that anyone calls: each save of a note.
iii.observe("notes::save", "audit::record")
# A private function: only `stock` calls it, after each reservation.
iii.observe("stock::on-reserved", "audit::record")


# The log service of another team. The configuration of this worker has its
# address: compose gives it, and the worker reads it at start.
class LogService(Host):
    address = Config("log_service.url")


entry = iii.call({"function_id": "configuration::get", "payload": {"id": os.environ["III_CONFIG_NAME"]}})
config = entry["value"]


# Sends one event to the log service.
def ship(event):
    url = f"{config['log_service']['url']}/v1/events"
    request = urllib.request.Request(url, data=json.dumps(event).encode(), method="POST")
    with fx[Post[LogService]](urllib.request.urlopen(request, timeout=5)) as response:
        return {"status": response.status}


iii.register_function("audit::ship", ship)

while True:
    time.sleep(3600)
