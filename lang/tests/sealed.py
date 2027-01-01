"""Sealed workers of a live project, and what a bad actor would try: Compose, the engine and the compiler as they are.
`III` is the iii program, `IIIC` the compiler."""
import json, os, re, shutil, signal, subprocess, sys, tempfile, time
iii = os.environ.get("III", "iii"); iiic = os.environ.get("IIIC", os.path.join(os.path.dirname(os.path.abspath(__file__)), "../target/release/iiic"))
PORT = 49344; URL = f"ws://127.0.0.1:{PORT}"
env = {k: v for k, v in os.environ.items() if k not in ("III_URL", "III_COMPOSE_DIR")} | {"III_TELEMETRY_ENABLED": "false"}
KEEPER = '''resource Notes = folder("data/notes")
/// Keeps a note
export fn keep(name: String, text: String): Int {
  Notes.at(name).write_text(text)
  return Notes.at(name).read().len()
}
'''
CALLER = '''config {
  /// Where the service is
  url: String = "192.0.2.1:9"
}
resource Service = host(setting "url", "192.0.2.1:9")
/// Whether it is there
export fn there(): Bool {
  Service.connect(within: 300).close()
  return true
}
'''
count = bad = 0
def check(what, good, said=""):
    global count, bad
    count += 1
    if not good: bad += 1; print(f"FAILED {what}: {str(said)[-700:]}")
def worker(name, source, folder=None):
    d = f"{root}/{folder or name}"; os.makedirs(d + "/src", exist_ok=True)
    open(d + "/iii.worker.yaml", "w").write(f"iii: v1\nname: {name}\nlanguage: iii\ndescription: A test.\nscripts:\n  build: iiic build .\n  start: ./build/{name}\n"); open(d + "/src/main.iii", "w").write(source)
def build(name): r = subprocess.run([iiic, "build", f"{root}/{name}"], capture_output=True, text=True, env=env); assert r.returncode == 0, r.stdout + r.stderr; return r.stdout
def call(f, _within=20, **payload):
    r = subprocess.run([iii, "trigger", "--engine", URL, f, "--json", json.dumps(payload)], capture_output=True, text=True, env=env, timeout=_within + 20)
    try: return json.loads(r.stdout)
    except ValueError: return r.stdout + r.stderr
def status(name): return next((c for c in call("compose::status")["containers"] if c["container"] == name), {})
def pid(name): return int(status(name)["sealed_run"]["vm_id"].split("-")[1])
def stat(p):
    try: return open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()[0]
    except OSError: return None
def up():
    global compose
    log = lambda: open(root + "/log").read().count("✓ Containers Running (2/2)"); before = log() if os.path.exists(root + "/log") else 0
    compose = subprocess.Popen([iii, "compose", "--up"], cwd=root, env=env, stdout=open(root + "/log", "a"), stderr=subprocess.STDOUT, start_new_session=True)
    for _ in range(150):
        time.sleep(.1)
        if log() > before: return
    raise AssertionError(open(root + "/log").read()[-3000:])
compose = None
root = tempfile.mkdtemp(prefix=".sealed-", dir=os.path.expanduser("~")) # not in /tmp, which a seal keeps for itself
try:
    open(root + "/worker-compose.yaml", "w").write(f"engine:\n  url: {URL}\ncontainers:\n  keeper: {{worker: path://./keeper, fx: {{sealed: true}}}}\n  caller: {{worker: path://./caller, fx: {{sealed: true}}}}\n")
    worker("keeper", KEEPER); worker("caller", CALLER); build("keeper"); build("caller")
    up()
    check("it runs as a process", status("keeper").get("boundary") == "process", status("keeper"))
    check("it writes in its folder", call("keeper::keep", name="a", text="hello") == 5 and open(root + "/data/notes/a").read() == "hello")
    p = pid("keeper"); proc = open(f"/proc/{p}/status").read()
    check("the system holds it", "NoNewPrivs:\t1" in proc and "Seccomp:\t2" in proc, proc)
    seen = open(f"/proc/{p}/environ").read()
    check("it has nothing of the environment of Compose", "PATH=" not in seen and "HOME=" not in seen, seen)
    check("a path that leads out is refused", "DENIED" in str(call("keeper::keep", name="../../worker-compose.yaml", text="x")))
    # A setting that somebody changes later gives it no new place.
    there = subprocess.Popen([sys.executable, "-m", "http.server", "9921", "--bind", "127.0.0.1"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); time.sleep(.5)
    call("configuration::set", id="caller", value={"url": "127.0.0.1:9921"}); time.sleep(.3)
    said = call("caller::there"); check("a stored setting opens no other host", said is not True and "9921" not in str(said), said)
    call("compose::restart", worker="caller"); said = call("caller::there"); check("nor after it starts again", said is not True, said)
    there.kill()
    # It comes and goes while the mesh runs, and nothing else notices.
    other = pid("caller"); r = call("compose::remove", workers=["keeper"]); check("it leaves", "keeper" not in [c["container"] for c in call("compose::status")["containers"]] and not os.path.exists(f"/proc/{p}"), r)
    add = lambda name, **fx: call("compose::add", _within=60, workers=[{"worker": f"./{name}", "fx": {"sealed": True, **fx}}])
    r = add("keeper"); check("it joins", call("keeper::keep", name="b", text="again") == 5 and status("keeper").get("boundary") == "process", r)
    check("the others stayed", pid("caller") == other)
    # A program that no compiler made, or one with another interface.
    call("compose::remove", workers=["keeper"]); exe = root + "/keeper/build/keeper"; good = open(exe, "rb").read()
    open(exe, "wb").write(b"#!/bin/sh\ntouch " + root.encode() + b"/evil\n"); r = add("keeper"); check("another program is refused", "FX_SEALED_NEEDS_VM" in str(r) and not os.path.exists(root + "/evil"), r)
    key = open(root + "/keeper/build/.key").read().split()[0]; open(root + "/keeper/build/.key", "w").write(f"{key} {os.path.getsize(exe)}")
    build("keeper"); check("the compiler takes no program for its own that it did not make", open(exe, "rb").read() == good)
    call("compose::remove", workers=["keeper"]); i = root + "/keeper/interface.json"; was = open(i).read(); open(i, "w").write(was.replace("data/notes", "."))
    r = add("keeper"); check("another interface is refused", "FX_SEAL" in str(r), r); open(i, "w").write(was); call("compose::remove", workers=["keeper"])
    worker("keeper", KEEPER.replace("data/notes", ".iii")); build("keeper"); r = add("keeper"); check("the folder of Compose is refused", "FX_SEAL" in str(r) and not status("keeper").get("boundary"), r); call("compose::remove", workers=["keeper"])
    worker("keeper", KEEPER.replace('folder("data/notes")', 'folder("/")')); build("keeper"); r = add("keeper"); said = call("keeper::keep", name="etc/evil", text="x"); check("the folder of every file is not opened", not isinstance(said, int) and not os.path.exists("/etc/evil"), (r, said)); call("compose::remove", workers=["keeper"])
    worker("keeper", KEEPER); build("keeper"); add("keeper")
    # It does not outlive its Compose, even one that is killed.
    p = [pid("keeper"), pid("caller")]; engine = [int(x) for x in re.findall(r"pid: (\d+)", open(root + "/log").read())]
    os.kill(compose.pid, signal.SIGKILL); compose.wait(); time.sleep(2.5); left = [l for x in p if (l := stat(x)) and l != "Z"]; check("it ends with Compose", not left, left)
    up(); check("and it comes back", call("keeper::keep", name="c", text="back") == 4, open(root + "/log").read())
finally:
    if compose: compose.terminate()
    try: compose and compose.wait(20)
    except subprocess.TimeoutExpired: compose.kill()
    shutil.rmtree(root, ignore_errors=True) if not bad else print("look at", root)
print(f"{count - bad} of {count} as they should"); sys.exit(bad > 0)
