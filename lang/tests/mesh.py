#!/usr/bin/env python3
"""Two workers on a real engine: III=<engine> python3 tests/mesh.py. What one takes of the other's types and errors, a start
that goes on without the other, and a stream that takes its time."""
import json, os, socket, subprocess, sys, tempfile, time
iiic, iii = os.environ.get("IIIC", os.path.join(os.path.dirname(os.path.abspath(__file__)), "../target/release/iiic")), os.environ.get("III", "iii")
GIVER = '''type Found = { ids: String[], at: Int? }
enum Trouble { Away "AWAY" { why: String } says "it is away: ${why}" }
/// Finds one
export fn find(id: String): Found throws Trouble {
  if id == "no" { throw Away { why: "lost" } }
  return { ids: [id] }
}
/// One each `gap` milliseconds
export fn slowly(n: Int, gap: Int): Stream<Int> { for i in 0..n { sleep(gap); yield i } }
/// Gives up in the middle
export fn breaks(): Stream<Int> throws Trouble { yield 1; sleep(300); throw Away { why: "lost" } }
enum Piece by fields { Sound(Bytes), Word { text: String } }
/// Words with sound between them, and no end for a while
export fn sing(to: Sink<Piece>): Bool {
  to.send(Word { text: "la" })
  to.send_bytes(list(70000, "x").join("").bytes())
  to.send(Word { text: "li" })
  for _ in 0..100 { if !to.open() { return true }; sleep(50) }
  return false
}
'''
TAKER = '''import { find, slowly, breaks, sing, Found } from giver

resource Began = memory<String>()
fn start() { Began.set("x", find("no") ?> { Ok(_) => "found", Err(_) => "without" }) }
/// What the start saw
export fn began(): String? = Began.get("x")
fn first(f: Found): String = f.ids.first().or("")
/// A type of the other worker
export fn typed(): String = first(find("a")?)
/// Its error goes on
export fn fails(): String = first(find("no")?)
/// When each came
export fn when(): Int[] {
  const from = uptime()
  let all: Int[] = []
  for _ in slowly(5, 100) { all.push(uptime() - from) }
  return all
}
enum Heard by fields { Sound(Bytes), Word { text: String } }
fn hear(all: Stream<Heard>): String[] {
  let said: String[] = []
  for p in all { said.push(p ?> { Sound(b) => "${b.len()}", Word { text } => text }) }
  return said
}
fn a_while(all: Stream<Heard>): String[] {
  const heard = spawn hear(all)
  sleep(400)
  all.close()
  return heard.join()
}
/// Looked at with a limit, and given up by who writes
export fn looked(): String {
  const all = breaks()
  let looks = 0
  while true {
    all.next(within: 50) ?> { Ok(Some(_)) => {}, Ok(None) => { return "whole" }, Err(NothingYet) => { looks += 1 }, Err(e) => { return "${looks > 2} ${e.message}" } }
  }
}
/// Bytes between words, read by a task until it is told to end
export fn listen(): { said: String[], saw_the_end: Bool } {
  const c: Channel<Heard> = channel()
  const singer = spawn sing(c.writer)
  const said = a_while(c.reader.stream())
  return { said, saw_the_end: singer.join() }
}
'''
def ticks(p): f = open(f"/proc/{p.pid}/stat").read().rsplit(")", 1)[1].split(); return int(f[11]) + int(f[12])
bad = 0
def expect(what, ok, got):
    global bad
    if not ok: bad += 1; print(f"{what}: {got}")
with tempfile.TemporaryDirectory() as t:
    for n, text in ("giver", GIVER), ("taker", TAKER):
        os.makedirs(f"{t}/{n}/iii/src"); open(f"{t}/{n}/iii/iii.worker.yaml", "w").write(f"name: {n}\n"); open(f"{t}/{n}/iii/src/main.iii", "w").write(text)
        made = subprocess.run([iiic, "build", f"{t}/{n}/iii"], capture_output=True, text=True); assert made.returncode == 0, made.stdout + made.stderr
    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    open(t + "/engine.yaml", "w").write(f"workers:\n  - name: iii-worker-manager\n    config:\n      port: {port}\n      host: 127.0.0.1\n")
    env = {**os.environ, "III_URL": f"ws://127.0.0.1:{port}", "III_TELEMETRY_ENABLED": "false"}
    run = lambda *a: subprocess.Popen(a, cwd=t, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    def call(f):
        r = subprocess.run([iii, "call", f, "--port", str(port), "--json", "{}"], cwd=t, env=env, capture_output=True, text=True, timeout=20); return r.stdout + r.stderr
    ps = [run(iii, "--no-update-check", "--config", t + "/engine.yaml")]
    try:
        time.sleep(2); ps.append(run(f"{t}/taker/iii/build/taker")); time.sleep(1); expect("a start without the other", "without" in (r := call("taker::began")), r)
        ps.append(run(f"{t}/giver/iii/build/giver")); time.sleep(1)
        expect("a type of the other", '"a"' in (r := call("taker::typed")), r)
        expect("an error that goes on", "it is away: lost" in (r := call("taker::fails")), r)
        was = ticks(ps[2]); r = call("taker::when"); used = ticks(ps[2]) - was
        at = json.loads(r[r.index("["):r.index("]") + 1]); expect("a slow stream comes piece by piece", len(at) == 5 and all(80 * (i + 1) < x < 100 * (i + 1) + 80 for i, x in enumerate(at)), r)
        r = call("taker::listen"); said = json.loads(r[r.index("{"):r.rindex("}") + 1]) if "{" in r else r
        expect("bytes between words, and an end", said == {"said": ["la", "70000", "li"], "saw_the_end": True}, r)
        r = call("taker::looked"); expect("a stream with a limit, and its break", "true the stream broke off: " in r, r)
        expect("who waits for a piece uses no processor", used < 10, f"{used * 10} ms")
    finally:
        for p in ps: p.kill(); p.wait()
print(f"7 checks, {bad} faults"); sys.exit(bool(bad))
