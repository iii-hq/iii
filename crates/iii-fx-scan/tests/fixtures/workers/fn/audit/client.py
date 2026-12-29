"""The client of the worker: its one connection to the engine.

The worker and its bindings (workers.py) import the same one.
"""

import os

from iii import register_worker

iii = register_worker(os.environ["III_URL"])
