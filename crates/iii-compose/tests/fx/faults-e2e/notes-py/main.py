import json
import os
import threading

from iii import register_worker
from iii.fx import Folder, Read, Write, fx

NOTE = "/work/files/note.json"

worker = register_worker()


class Files(Folder):
    path = "/work/files"


def put(note):
    fx[Write[Files]](open(NOTE + ".tmp", "w")).write(json.dumps({"text": note["text"]}))
    try:
        fx[Write[Files]](os.replace(NOTE + ".tmp", NOTE))
    except OSError as error:
        return {"saved": False, "why": error.strerror}
    return {"saved": True}


def get(_):
    try:
        with fx[Read[Files]](open(NOTE)) as file:
            text = file.read()
    except OSError as error:
        return {"found": False, "why": error.strerror}
    return {"found": True, "text": json.loads(text)["text"]}


def size(_):
    with fx[Read[Files]](open(NOTE)) as file:
        text = file.read()
    found = []
    work = threading.Thread(target=lambda: found.append(len(text)))
    try:
        work.start()
        work.join()
    except RuntimeError:
        found.append(len(text))
    return {"size": found[0]}


worker.register_function("notes-py::put", put)
worker.register_function("notes-py::get", get)
worker.register_function("notes-py::size", size)
