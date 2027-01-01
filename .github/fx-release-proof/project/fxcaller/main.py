"""fxcaller: an unsealed host worker with the built-in effect set `enforced`.

It gives the policy decision of a routed call from a worker with an effect set: `fxcaller::call` makes
the call, `fxcaller::preview` asks `engine::fx::check` with the caller's own context. The driver
compares both decisions across the lanes (VM and jail must give the same decision).
"""

from iii import register_worker

worker = register_worker()


def refusal(error):
    return {
        "ok": False,
        "code": getattr(error, "code", None),
        "error": type(error).__name__,
        "message": str(error)[:400],
    }


def call(payload):
    try:
        result = worker.call({"function_id": payload["target"], "payload": payload.get("payload", {})})
        return {"ok": True, "result": result}
    except Exception as error:  # noqa: BLE001 - the code is the evidence
        return refusal(error)


def preview(payload):
    # engine::fx::check previews the decision of a call in this caller's own context (its effect set).
    request = {"calls": [{"function_id": payload["target"], "namespace": payload.get("namespace", "fxproof")}]}
    try:
        return {"ok": True, "result": worker.call({"function_id": "engine::fx::check", "payload": request})}
    except Exception as error:  # noqa: BLE001
        return refusal(error)


worker.register_function("fxcaller::call", call)
worker.register_function("fxcaller::preview", preview)
