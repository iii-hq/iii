"""A call that computes for long does not hold up the others, and nobody can tell that it was stopped meanwhile.
This is the engine: it starts long calls of every kind at once, asks for short ones meanwhile, and compares what the long
ones say with what each says when it is alone. `busy.py [rounds]`; `III_RELEASE=1` for the release build."""
import base64, hashlib, json, os, random, select, socket, struct, subprocess, sys, tempfile, time
iiic = os.environ.get("IIIC", os.path.join(os.path.dirname(os.path.abspath(__file__)), "../target/release/iiic"))
SOURCE = '''resource Count = memory<Int>()
resource Kept = memory<String>("kept.log")

fn deep(n: Int): Int {
  if n < 2 { return n }
  return (deep(n - 1) + deep(n - 2)) % 1000003
}

fn mix(seed: Int, n: Int): String {
  let s = ""
  let sum = 0.5
  let xs: Int[] = []
  for i in 0..n {
    const x = (seed * 31 + i * i) % 9973
    xs.push(x)
    sum = sum * 0.999 + float(x) / 7.0
    if i % 64 == 0 { s = "${x}-${s.len()}-${i}:${s}" }
    if s.len() > 400 { s = s.slice(0, 200) }
  }
  const top = xs.map(x => x * 3 % 1009).filter(x => x % 2 == 0)
  let all = 0
  for x in top { all = (all * 7 + x) % 1000003 }
  return "${s}|${sum}|${all}|${deep(18 + seed % 3)}"
}

/// Computes for long
export fn long(seed: Int, n: Int): String {
  return mix(seed, n)

}
/// The same, in parts beside each other
export fn parts(seed: Int, n: Int): String {
  const a = spawn mix(seed, n)
  const b = spawn mix(seed + 1, n)
  const c = mix(seed + 2, n)
  return "${a} ${b} ${c}"
}

/// An answer comes while it computes
export fn early(seed: Int, n: Int): String {
  const a = spawn ask(seed)
  sleep(1)
  const c = mix(seed, n)
  return "${a} ${c}"
}
fn ask(seed: Int): String {
  return call("other::echo", { seed }) ?> { Ok(v) => "${v}", Err(e) => e.code }

}
/// Reads, computes and writes: nobody comes between
export fn add(n: Int): Int {
  const was = Count.get("n").or(0)
  const x = mix(was, n)
  Count.set("n", was + 1)
  Kept.set("n", x)
  return was + 1
}

/// How many there are
export fn count(): Int {
  return Count.get("n").or(0)

}
/// Answers at once
export fn quick(n: Int): Int {
  return n + 1

}
/// Never ends
export fn endless(): Int {
  let i = 1
  while i > 0 { i = i % 1000 + 1 }
  return i
}

/// Never ends, and has looked at the memory
export fn stuck(): Int {
  let i = Count.get("x").or(0) + 1
  while i > 0 { i = i % 1000 + 1 }
  return i
}
'''
class Engine:
    def __init__(s, program, folder, **env):
        L = socket.create_server(("127.0.0.1", 0)); s.b = b""; s.n = 0; s.came = {}; s.at = {}; s.name = os.path.basename(program)
        s.p = subprocess.Popen([program], cwd=folder, env={**os.environ, "III_URL": f"ws://127.0.0.1:{L.getsockname()[1]}", "III_TELEMETRY_ENABLED": "false", "OTEL_ENABLED": "false", **env})
        L.settimeout(10); s.s, _ = L.accept(); s.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); b = b""
        while b"\r\n\r\n" not in b: b += s.s.recv(4096)
        k = [l.split(b": ")[1] for l in b.split(b"\r\n") if l.lower().startswith(b"sec-websocket-key")][0]
        s.s.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + base64.b64encode(hashlib.sha1(k + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest()) + b"\r\n\r\n")
        s.say({"type": "workerregistered", "worker_id": "00000000-0000-4000-8000-000000000001"})
    def say(s, m):
        d = json.dumps(m).encode(); n = len(d); s.s.sendall(b"\x81" + (bytes([n]) if n < 126 else b"\x7e" + struct.pack(">H", n)) + d)
    def ask(s, f, **data):
        s.n += 1; i = f"00000000-0000-4000-9000-{s.n:012x}"; s.at[i] = time.time(); s.say({"type": "invokefunction", "invocation_id": i, "function_id": s.name + "::" + f, "data": data}); return i
    def hear(s, t):
        """What comes in `t` seconds."""
        if not select.select([s.s], [], [], t)[0]: return
        x = s.s.recv(1 << 20); assert x, "the worker ended"; s.b += x
        while len(s.b) >= 2:
            n = s.b[1] & 127; o = 2
            if n == 126: n = struct.unpack(">H", s.b[2:4])[0] if len(s.b) >= 4 else 1 << 60; o = 4
            elif n == 127: n = struct.unpack(">Q", s.b[2:10])[0] if len(s.b) >= 10 else 1 << 60; o = 10
            if len(s.b) < o + 4 + n: break
            m = s.b[o:o + 4]; d = bytes(c ^ m[i & 3] for i, c in enumerate(s.b[o + 4:o + 4 + n])); s.b = s.b[o + 4 + n:]
            try: q = json.loads(d)
            except ValueError: raise AssertionError(f"this is not JSON: {d[:200]}")
            if q.get("type") == "invocationresult": i = q["invocation_id"]; s.came[i] = (q.get("error") or {}).get("code") or q.get("result"); s.at[i] = time.time() - s.at[i]
            elif q.get("type") == "invokefunction" and q["function_id"] == "other::echo" and "invocation_id" in q: s.say({"type": "invocationresult", "invocation_id": q["invocation_id"], "function_id": "other::echo", "result": {"echo": [q["data"]["seed"]] * 50}})
    def wait(s, ids, t=60):
        end = time.time() + t
        while any(i not in s.came for i in ids):
            assert time.time() < end, f"no answer for {[i for i in ids if i not in s.came]}"; s.hear(.2)
        return [s.came[i] for i in ids]
def main(rounds):
    folder = tempfile.mkdtemp(); os.makedirs(folder + "/src"); open(folder + "/iii.worker.yaml", "w").write("name: busy\n"); open(folder + "/src/busy.iii", "w").write(SOURCE)
    release = os.environ.get("III_RELEASE"); made = subprocess.run([iiic, "build", *([] if release else ["--dev"]), folder], capture_output=True, text=True); assert made.returncode == 0, made.stdout + made.stderr
    r = random.Random(5); size = 2_000_000 if release else 300_000; worst = []
    for cores in ("1", "3"):
        e = Engine(folder + "/build/busy", folder, III_CORES=cores, III_STEP="1")
        try:
            time.sleep(.2); calls = [(f, seed) for seed in range(4) for f in ("long", "parts", "early")]
            alone = {c: e.wait([e.ask(c[0], seed=c[1], n=size)])[0] for c in calls}
            assert all(isinstance(v, str) and len(v) > 100 for v in alone.values()), {k: str(v)[:80] for k, v in alone.items()}
            had = e.wait([e.ask("count")])[0]
            for _ in range(rounds):
                r.shuffle(calls); ids = [e.ask(f, seed=k, n=size) for f, k in calls]; short = []
                while any(i not in e.came for i in ids): short.append(e.ask("quick", n=len(short))); e.hear(.005); time.sleep(.003)
                assert e.wait(short) == [i + 1 for i in range(len(short))]; worst += [e.at[i] for i in short]
                for i, c in zip(ids, calls): assert e.came[i] == alone[c], f"{c}: {e.came[i]!r:.300} and alone {alone[c]!r:.300}"
            adds = [e.ask(f, **a) for _ in range(6) for f, a in (("add", {"n": size // 20}), ("long", {"seed": 1, "n": size}), ("quick", {"n": 1}))]; e.wait(adds)
            assert e.wait([e.ask("count")])[0] == had + 6, "a call came between the reading and the writing of another"
            ends = [e.ask("endless"), e.ask("endless")]; short = []
            while any(i not in e.came for i in ends): short.append(e.ask("quick", n=1)); e.hear(.005); time.sleep(.003)
            e.wait(short); assert e.wait(ends) == ["too_long"] * 2, e.wait(ends); calm = max(e.at[i] for i in short)
            assert e.wait([e.ask("stuck")]) == ["too_long"]; assert e.wait([e.ask("quick", n=1)]) == [2]
        finally: e.p.kill(); e.p.wait()
    worst.sort(); print(f"{len(worst)} short calls beside long ones: half under {worst[len(worst) // 2] * 1e3:.1f} ms, 99 of 100 under {worst[len(worst) * 99 // 100] * 1e3:.1f} ms, the slowest {worst[-1] * 1e3:.1f} ms; beside calls without an end {calm * 1e3:.1f} ms")
if __name__ == "__main__": main(int(sys.argv[1]) if len(sys.argv) > 1 else 2)
