import os, sys, threading
from iii import register_worker, InitOptions

iii = register_worker(os.environ.get("III_URL", "ws://localhost:49134"), InitOptions(worker_name="pystock"))
count: dict[str, int] = {}

def get(data):
    return count.get(data["sku"], 0)

def put(data):
    count[data["sku"]] = data["count"]
    return None

def add(data):
    count[data["sku"]] = count.get(data["sku"], 0) + data["more"]
    return count[data["sku"]]

iii.register_function("pystock::get", get)
iii.register_function("pystock::put", put)
iii.register_function("pystock::add", add)
threading.Event().wait()
