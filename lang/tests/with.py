"""What `with { .. }` says of a call is in the message that goes out: on the dev build, on the release build, and on one in
many parts."""
import json, os, subprocess, sys, tempfile, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import busy
SOURCE = '''/// Calls with all that can be said
export fn all(id: String): Json {
  return call("other::echo", { seed: 1 }) with { trace: id, namespace: "there", queue: "line", metadata: { tenant: id } } ?> { Ok(v) => v, Err(e) => e.code }
}
/// Only a trace
export fn trace(id: String): Json {
  return call("other::echo", { seed: 2 }) with { trace: id } ?> { Ok(v) => v, Err(e) => e.code }
}
/// Waits for no answer
export fn alone(id: String): Json {
  call("other::echo", { seed: 3 }) with { wait: false, metadata: { tenant: id } }
  return call("other::echo", { seed: 4 }) ?> { Ok(v) => v, Err(e) => e.code }
}
/// Nobody answers it
export fn late(): String {
  return call("other::silent", { seed: 5 }) with { timeout: 50 } ?> { Ok(_) => "", Err(e) => e.code }
}
'''
ID = "0123456789abcdef0123456789abcdef"; PARENT = f"00-{ID}-{ID[:16]}-01"
WANT = {1: {"traceparent": PARENT, "namespace": "there", "action": {"type": "enqueue", "queue": "line"}, "metadata": {"tenant": ID}}, 2: {"traceparent": PARENT}, 3: {"action": {"type": "void"}, "metadata": {"tenant": ID}}, 4: {}}
said = {}; plain = json.loads
def loads(d):
    q = plain(d)
    if isinstance(q, dict) and q.get("function_id") == "other::echo" and "data" in q: said[q["data"]["seed"]] = {k: q[k] for k in ("traceparent", "namespace", "action", "metadata") if k in q}
    return q
bad = 0
with tempfile.TemporaryDirectory() as t:
    os.makedirs(t + "/src"); open(t + "/iii.worker.yaml", "w").write("name: with\n"); open(t + "/src/main.iii", "w").write(SOURCE)
    for how, flags, env in ("dev", ["--dev"], {}), ("release", [], {}), ("parts", [], {"III_PART": "100"}):
        subprocess.run(["rm", "-rf", t + "/build"]); made = subprocess.run([busy.iiic, "build", *flags, t], capture_output=True, text=True, env={**os.environ, **env}); assert made.returncode == 0, made.stdout + made.stderr
        said.clear(); json.loads = loads; e = busy.Engine(t + "/build/with", t); time.sleep(.2)
        try:
            e.wait([e.ask(f, id=ID) for f in ("all", "trace", "alone")], 10); began = time.time(); code = e.wait([e.ask("late")], 10)[0]
            if said != WANT: bad += 1; print(f"{how}: the messages say {said}")
            if code != "TIMEOUT" or time.time() - began > 2: bad += 1; print(f"{how}: a call with a timeout of 50 ms ended with {code} after {time.time() - began:.1f} s")
        finally: json.loads = plain; e.p.kill(); e.p.wait()
print(f"3 builds, {bad} faults"); sys.exit(bool(bad))
