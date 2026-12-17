"""fxslow: never runs. Case CB2 cancels its build before scripts.install ends."""

from iii import register_worker

worker = register_worker()
worker.register_function("fxslow::never", lambda payload: {"ran": True})
