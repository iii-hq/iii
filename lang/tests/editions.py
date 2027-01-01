"""What was written for an edition goes on as it was: see `EDITIONS.md`.
Every worker in `editions/<n>/` builds, passes its own tests, and its interface still says all that it said; and what an
older one left on the disk is read. `editions.py write` adds what is new. Nothing in there changes once it is released."""
import json, os, shutil, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor
here = os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0, here)
from busy import Engine, iiic
write = sys.argv[1:] == ["write"]; root = os.path.join(here, "..", "editions"); bad = []
def lost(was, now, at=""):
    """The first place where `now` no longer has what `was` has."""
    if isinstance(was, dict) and isinstance(now, dict):
        for k in was:
            if k not in now: return f"{at}.{k} is gone"
            if (l := lost(was[k], now[k], f"{at}.{k}")): return l
        return None
    if isinstance(was, list) and isinstance(now, list):
        for i, x in enumerate(was):
            if not any(lost(x, y) is None for y in now): return f"{at}[{i}] is gone: {json.dumps(x)[:200]}"
        return None
    return None if was == now and type(was) is type(now) else f"{at} was {json.dumps(was)[:160]} and is {json.dumps(now)[:160]}"
def one(folder, name):
    def no(why): bad.append(f"{name}: {why}")
    r = subprocess.run([iiic, "build", "--dev", f"{folder}/{name}"], capture_output=True, text=True)
    if r.returncode: return no("it no longer builds: " + (r.stdout + r.stderr)[-500:])
    now = json.load(open(f"{folder}/{name}/interface.json")); now.pop("source", None); at = f"{root}/{os.path.basename(folder)}/{name}/interface.json"
    if write and not os.path.exists(at): json.dump(now, open(at, "w"), indent=1, ensure_ascii=False); open(at, "a").write("\n")
    if (l := lost(json.load(open(at)), now)): no("a caller sees a change: " + l)
    if "\ntest " in "".join(open(f"{folder}/{name}/src/{f}").read() for f in os.listdir(f"{folder}/{name}/src")):
        r = subprocess.run([iiic, "test", f"{folder}/{name}"], capture_output=True, text=True)
        if r.returncode: no("its tests no longer pass: " + (r.stdout + r.stderr)[-900:])
def keeps(folder):
    f = f"{folder}/keeps"; log = f"{root}/{os.path.basename(folder)}/keeps/things.log"; says = log[:-3] + "json"
    def run(program=f + "/build/keeps"): e = Engine(program, f); time.sleep(.2); return e
    if write and not os.path.exists(log):
        e = run(); ids = [e.ask("keep", name=n, n=i, by=b) for i, (n, b) in enumerate([("one", None), ("two", "Ada"), ("é \"\n", "x"), ("one", "again"), ("gone", None)])] + [e.ask("forget", name="gone")]; e.wait(ids); e.p.kill(); e.p.wait(); shutil.copy(f + "/things.log", log)
    shutil.copy(log, f + "/things.log"); e = run(); names = e.wait([e.ask("names")])[0]; now = {n: e.wait([e.ask("kept", name=n)])[0] for n in names}; e.p.kill(); e.p.wait()
    if write and not os.path.exists(says): json.dump(now, open(says, "w"), indent=1, ensure_ascii=False)
    if now != json.load(open(says)): bad.append(f"keeps: what is on the disk reads as {json.dumps(now)[:600]}")
count = 0
for n in sorted(os.listdir(root)):
    with tempfile.TemporaryDirectory() as t:
        folder = f"{t}/{n}"; shutil.copytree(f"{root}/{n}", folder, ignore=shutil.ignore_patterns("build", "interface.json"))
        names = sorted(d for d in os.listdir(folder) if os.path.isdir(f"{folder}/{d}")); count += len(names)
        # A worker that calls others here reads their interfaces.
        for d in names:
            if os.path.exists(f"{root}/{n}/{d}/interface.json"): shutil.copy(f"{root}/{n}/{d}/interface.json", f"{folder}/{d}/")
        todo = [d for d in names if d == "shelf"] + [d for d in names if d != "shelf"]; one(folder, todo[0]) if todo[0] == "shelf" else None
        with ThreadPoolExecutor(4) as p: list(p.map(lambda d: one(folder, d), [d for d in todo if d != "shelf"]))
        if "keeps" in names and not any(b.startswith("keeps") for b in bad): keeps(folder)
print("\n".join(bad)); print(f"{count} workers of older editions, {len(bad)} faults"); sys.exit(bool(bad))
