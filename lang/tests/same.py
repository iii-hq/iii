#!/usr/bin/env python3
"""Random programs whose answers are known, on the dev build (Cranelift), and on the release build (LLVM), in one piece and in many.
    IIIC=.. python3 tests/same.py [programs] [seed]
Each function is written twice from one tree, in iii and in Python, and the two have to say the same. What goes past the
numbers has to stop the call in all of them. A program that goes wrong stays in the folder that is printed."""
import os, random, re, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor

IIIC, N, SEED = os.environ.get("IIIC", "iiic"), int((sys.argv + ["24"])[1]), int((sys.argv + ["", "1"])[2])
LIMIT, FNS = 1 << 63, 24
class Trap(Exception): pass

# What the Python text uses. An Int has 64 bits, `/` goes toward zero, and nothing wraps.
def ok(n):
    if not -LIMIT <= n < LIMIT: raise Trap
    return n
def div(a, b):
    if b == 0: raise Trap
    q = abs(a) // abs(b)
    return ok(q if (a < 0) == (b < 0) else -q)
def rem(a, b):
    if b == 0: raise Trap
    return a - b * (abs(a) // abs(b)) * (1 if (a < 0) == (b < 0) else -1)
def sh(a, n, left): return (a << n) % (1 << 64) if left else a >> n
def at(xs, i): return xs[i] if 0 <= i < len(xs) else -1
def add(xs, x):
    if len(xs) > 2000: raise Long
    xs.append(x)
def put(xs, i, x):
    if 0 <= i < len(xs): xs[i] = x
def show(v):
    if isinstance(v, bool): return "true" if v else "false"
    if isinstance(v, list): return "[" + ",".join(map(show, v)) + "]"
    if isinstance(v, dict): return "{" + ",".join(f'"{k}":{v[k]}' for k in sorted(v)) + "}"
    return str(v)
def made(k): return [("A",), ("B", k), ("C", k, f"c{k}")][abs(rem(k, 3))]
def weigh(e, k): return 1 if e[0] == "A" else ok(e[1] - k) if e[0] == "B" and e[1] > k else e[1] if e[0] == "B" else ok(e[1] + len(e[2]))
LIB = '''enum E { A, B(Int), C { n: Int, s: String } }
type P = { x: Int, y: Int, s: String, in_it: E }
fn size(n: Int): Int = if n < 0 { 0 - n } else { n }
fn at(xs: Int[], i: Int): Int {
  if i < 0 || i >= xs.len() { return -1 }
  return xs[i]
}
fn made(k: Int): E {
  const m = size(k % 3)
  if m == 0 { return A }
  if m == 1 { return B(k) }
  return C { n: k, s: "c${k}" }
}
fn weigh(e: E, k: Int): Int = e ?> {
  A => 1
  B(n) if n > k => n - k
  B(n) => n
  C { n, s } => n + s.len()
}
'''
EDGE = [0, 1, -1, 2, 3, 7, -8, 10, 63, 64, 255, 256, 65535, 1 << 31, -(1 << 31), (1 << 32) + 1, LIMIT - 1, 1 - LIMIT]

class Fn:
    """`self.out` has lines of (iii, python)."""
    def __init__(self, r, name, before):
        self.r, self.name, self.before = r, name, before
        self.ints, self.texts, self.lists, self.fixed = ["a", "b"], ["s"], ["xs"], set()
        self.recs, self.maps, self.n, self.out, self.depth = [], [], 0, [], 1
        self.loops = 0
        for _ in range(r.randint(4, 9)): self.stmt(3)
        parts = self.ints + self.texts + self.lists + self.maps
        parts += [f"{p}.{f}" for p in self.recs for f in "xys"]
        self.say('return "' + " ".join("${%s}" % p for p in parts) + '"', "return ' '.join(show(v) for v in [" + ", ".join(parts) + "])")
    def text(self, lang):
        if lang == 0: return [f"fn {self.name}(a: Int, b: Int, s: String, xs0: Int[]): String {{", "  let xs = xs0"] + [i for i, _ in self.out] + ["}"]
        return [f"def {self.name}(a, b, s, xs0):", "  xs = list(xs0)"] + [p for _, p in self.out]
    def say(self, iii, py=None): self.out.append(tuple("  " * self.depth + t for t in (iii, py if py is not None else iii)))
    def new(self, kind): self.n += 1; return f"{kind}{self.n}"

    def num(self, d=3):
        r = self.r
        if d == 0 or r.random() < .2:
            k = r.random()
            if k < .6: return (r.choice(self.ints),) * 2
            if k < .7 and self.recs: return (f"{r.choice(self.recs)}.{r.choice('xy')}",) * 2
            n = r.choice(EDGE) if k > .96 else r.randint(-20, 100)
            return (f"({n})" if n < 0 else str(n),) * 2
        k = r.randrange(13)
        if k < 6:
            (a, x), (b, y), o = self.num(d - 1), self.num(d - 1), r.choice("+++---*/%")
            return f"({a} {o} {b})", {"/": f"div({x}, {y})", "%": f"rem({x}, {y})"}.get(o, f"ok({x} {o} {y})")
        if k == 6:
            (a, x), (b, y), o = self.num(d - 1), self.num(d - 1), r.choice("&|^")
            return (f"({a} {o} {b})", f"({x} {o} {y})")
        if k == 7: (a, x), n = self.num(d - 1), r.randint(0, 63); return f"({a} >> {n})", f"({x} >> {n})"
        if k == 8: (c, z), (a, x), (b, y) = self.yes(d - 1), self.num(d - 1), self.num(d - 1); return f"(if {c} {{ {a} }} else {{ {b} }})", f"({x} if {z} else {y})"
        if k == 9: l, (a, x) = r.choice(self.lists), self.num(d - 1); return f"at({l}, {a})", f"at({l}, {x})"
        if k == 10: l = r.choice(self.lists + self.texts); return f"{l}.len()", f"len({l})"
        if k == 11: (a, x), (b, y) = self.num(d - 1), self.num(d - 1); return f"weigh(made({a}), {b})", f"weigh(made({x}), {y})"
        l, (a, x) = r.choice(self.lists), self.num(1)
        return f"{l}.fold(0, (n, x) => n ^ (x & {a}))", f"fold({l}, lambda n, x: n ^ (x & {x}))"
    def yes(self, d=2):
        r = self.r
        if d <= 0 or r.random() < .5:
            o = r.choice(["<", "<=", ">", ">=", "==", "!="])
            if r.random() < .2: a, b = r.choice(self.texts), r.choice(self.texts); return f"{a} {o} {b}", f"{a} {o} {b}"
            (a, x), (b, y) = self.num(1), self.num(1)
            return f"{a} {o} {b}", f"({x} {o} {y})"
        (a, x), (b, y), o = self.yes(d - 1), self.yes(d - 1), r.choice(["&&", "||"])
        return f"(({a}) {o} ({b}))", f"(({x}) {'and' if o == '&&' else 'or'} ({y}))"
    def word(self):
        r, k, t = self.r, self.r.randrange(5), self.r.choice(self.texts)
        if k == 0: n, x = self.num(1); return f'"<${{{n}}}>"', f"'<' + show({x}) + '>'"
        if k == 1: return f"{t}.upper()", f"{t}.upper()"
        if k == 2: return f"{t}.reverse()", f"{t}[::-1]"
        if k == 3: u = r.choice(self.texts); return f"{t} + {u}", f"cut({t} + {u})"
        return (f'"{r.choice(["", "x", "tea", "a longer text that is no small one", "zz"])}"',) * 2
    def block(self, d, n):
        # What is made in a block is gone after it.
        kept = [list(l) for l in (self.ints, self.texts, self.lists, self.recs, self.maps)]
        self.depth += 1
        self.say("", "pass")
        for _ in range(n): self.stmt(d)
        self.depth -= 1
        self.ints, self.texts, self.lists, self.recs, self.maps = kept
    def stmt(self, d):
        r = self.r
        k = r.randrange(17 if d > 0 else 11)
        if k < 2: n = self.new("n"); e = self.num(); self.say(f"let {n} = {e[0]}", f"{n} = {e[1]}"); self.ints.append(n)
        elif k < 4:
            n, e = r.choice([i for i in self.ints if i not in self.fixed and i not in "ab"] or [None]), self.num()
            if n: self.say(f"{n} = {e[0]}", f"{n} = {e[1]}")
        elif k == 4:
            t, e = self.new("t"), self.word()
            self.say(f"let {t} = {e[0]}", f"{t} = {e[1]}"); self.texts.append(t)
        elif k == 5:
            l, o = self.new("l"), r.choice(self.lists)
            (a, x), f = self.num(1), r.randrange(6)
            i, p = [(f"{o}.map(x => x ^ {a})", f"[x ^ {x} for x in {o}]"), (f"{o}.filter(x => x > {a})", f"[x for x in {o} if x > {x}]"), (f"{o}.sorted()", f"sorted({o})"),
                    (f"{o}.reverse()", f"{o}[::-1]"), (o, f"list({o})"), (f"[{a}, {o}.len()]", f"[{x}, len({o})]")][f]
            self.say(f"let {l} = {i}", f"{l} = {p}"); self.lists.append(l)
        elif k == 6: l, e = r.choice(self.lists), self.num(2); self.say(f"{l}.push({e[0]})", f"add({l}, {e[1]})")
        elif k == 7:
            l, n, e = r.choice(self.lists), r.randrange(3), self.num(2)
            v = self.new("v")
            self.say(f"const {v} = {e[0]}", f"{v} = {e[1]}")
            self.say(f"if {l}.len() > {n} {{ {l}[{n}] = {v} }}", f"put({l}, {n}, {v})")
        elif k == 8:
            p, (a, x), (b, y), (c, z) = self.new("p"), self.num(2), self.num(1), self.word()
            if self.recs and r.random() < .5:
                o = r.choice(self.recs)
                self.say(f"let {p} = P {{ ..{o}, x: {a} }}", f"{p} = {o}.but({x})")
            else: self.say(f"let {p} = P {{ x: {a}, y: {b}, s: {c}, in_it: made({b}) }}", f"{p} = P({x}, {y}, {z}, made({y}))")
            self.recs.append(p)
        elif k == 9:
            if self.recs: p, e = r.choice(self.recs), self.num(2); self.say(f"{p}.y = {e[0]} ^ weigh({p}.in_it, 3)", f"{p}.y = {e[1]} ^ weigh({p}.in_it, 3)")
        elif k == 10:
            if not self.maps or r.random() < .4: m = self.new("m"); self.say(f"let {m}: Map<String, Int> = map()", f"{m} = {{}}"); self.maps.append(m)
            m, (a, x), (b, y) = r.choice(self.maps), self.num(1), self.num(1)
            self.say(f'{m}.set("k${{{a} & 7}}", {b})', f"{m}['k' + show({x} & 7)] = {y}")
        elif k < 13:
            c, z = self.yes()
            self.say(f"if {c} {{", f"if {z}:"); self.block(d - 1, r.randint(1, 3))
            if r.random() < .6: self.say("} else {", "else:"); self.block(d - 1, r.randint(1, 2))
            self.say("}", "pass")
        elif k < 15 and self.loops < 2:
            i, n = self.new("i"), r.randint(1, 9)
            self.say(f"for {i} in 0..{n} {{", f"for {i} in range({n}):")
            self.loops += 1; self.fixed.add(i); self.ints.append(i)
            self.block(d - 1, r.randint(1, 3))
            if r.random() < .4: self.depth += 1; c, z = self.yes(1); self.say(f"if {c} {{ {(w := r.choice(['break', 'continue']))} }}", f"if {z}: {w}"); self.depth -= 1
            self.ints.remove(i); self.loops -= 1
            self.say("}", "pass")
        elif k == 15 and self.loops < 2:
            x, l, n = self.new("x"), r.choice(self.lists), self.new("n")
            self.say(f"let {n} = 0"  , f"{n} = 0"); self.ints.append(n)
            self.say(f"for {x} in {l} {{", f"for {x} in list({l}):")
            self.loops += 1; self.fixed.add(x); self.ints.append(x)
            self.block(d - 1, 1)
            self.depth += 1; self.say(f"{n} = {n} ^ {x}"); self.depth -= 1
            self.ints.remove(x); self.loops -= 1
            self.say("}", "pass")
        elif self.before and self.loops == 0:
            f, (a, x), (b, y), t, l, n = r.choice(self.before), self.num(1), self.num(1), r.choice(self.texts), r.choice(self.lists), self.new("t")
            self.say(f"let {n} = {f}({a}, {b}, {t}, {l})", f"{n} = {f}({x}, {y}, {t}, {l})"); self.texts.append(n)

class P:
    def __init__(self, x, y, s, in_it): self.x, self.y, self.s, self.in_it = x, y, s, in_it
    def but(self, x): return P(x, self.y, self.s, self.in_it)
class Long(Exception): pass
def cut(t):
    if len(t) > 20000: raise Long
    return t
def fold(xs, f):
    n = 0
    for x in xs: n = f(n, x)
    return n

def program(seed, folder):
    r, fns = random.Random(seed), []
    for i in range(FNS): fns.append(Fn(r, f"f{i}", [f.name for f in fns[-4:]]))
    known = {k: globals()[k] for k in "ok div rem at add put show made weigh P cut fold".split()}
    for f in fns: exec("\n".join(f.text(1)), known)
    tests, bad = [], set()
    for f in fns:
        for j in range(4):
            a = [r.choice(EDGE) if r.random() < .15 else r.randint(-50, 50), r.randint(-50, 50), r.choice(["", "tea", "aBc", "x" * 40]), [r.randint(-99, 99) for _ in range(r.randrange(7))]]
            try: want = known[f.name](*a)
            except Trap: want = None
            except Long: continue
            if want and len(want) > 2000: continue
            name = f"{f.name} {j}"
            if want is None: bad.add(name)
            args = f'{a[0]}, {a[1]}, "{a[2]}", {a[3]}'
            tests += [f'test "{name}" {{', f"  const xs: Int[] = {a[3]}", f'  expect {f.name}({a[0]}, {a[1]}, "{a[2]}", xs) == "' + (want or "").replace("\\", "\\\\").replace('"', '\\"') + '"', "}"]
    os.makedirs(folder + "/src")
    open(folder + "/iii.worker.yaml", "w").write("name: same\n")
    open(folder + "/src/same.iii", "w").write(LIB + "\n".join(l for f in fns for l in f.text(0) if l.strip()) + "\n" + "\n".join(tests) + "\n")
    return len(tests) // 4, bad

def one(seed, top):
    folder = f"{top}/{seed}/same"
    n, bad = program(seed, folder)
    for how, more in ("dev", {}), ("release", {"III_RELEASE": "1"}), ("parts", {"III_RELEASE": "1", "III_PART": "300"}):
        env = {**os.environ, **more}
        # The same text is the same program, and would not be built again.
        if how == "parts": subprocess.run(["rm", "-rf", folder + "/build"])
        try: ran = subprocess.run([IIIC, "test", folder], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=30)
        except subprocess.TimeoutExpired: return seed, 0, 0, f"{how}: it does not end  {folder}"
        said = ran.stdout.decode(errors="replace")
        failed, fine = ({m for m in re.findall(rf"^{w}\s+(f\d+ \d)", said, re.M)} for w in ("FAIL", "ok"))
        # A call that has to stop says so; another failure there is as wrong as an answer.
        wrong = (failed ^ bad) | {f for f in failed & bad if re.search(rf"^FAIL\s+{f}\n(?:(?!^(?:FAIL|ok)).*\n)*?.*left:", said, re.M)}
        if len(failed) + len(fine) != n or wrong: return seed, 0, 0, f"{how}: {sorted(wrong)[:4] or said[-600:]}  {folder}"
    return seed, n, len(bad), None

if __name__ == "__main__":
    top, wrong, calls, stops = tempfile.mkdtemp(prefix="same-"), 0, 0, 0
    with ThreadPoolExecutor(max(1, (os.cpu_count() or 2) // 2)) as pool:
        for seed, n, bad, why in pool.map(lambda s: one(s, top), range(SEED, SEED + N)):
            calls, stops = calls + n, stops + bad
            if why: wrong += 1; print(f"program {seed}: {why}", flush=True)
            else: subprocess.run(["rm", "-rf", f"{top}/{seed}"])
    print(f"{N - wrong} of {N} programs say the same in Python, on the dev build and on both release builds: {calls} calls, {stops} of them stop")
    if not wrong: os.rmdir(top)
    sys.exit(wrong > 0)
