"""fxslow: the worker of case CB2, whose second build the driver stops with compose::down."""

from iii import register_worker

worker = register_worker()
worker.register_function("fxslow::ping", lambda payload: {"ok": True})
