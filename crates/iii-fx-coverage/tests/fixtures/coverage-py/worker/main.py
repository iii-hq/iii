# Two calls: `a` runs a(), any other line runs b().
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fx


def a(n):
    total = 0
    for i in range(n):
        total += i
    fx.record("a", total)
    return total


def b(text):
    kind = "long" if len(text) > 3 else "short"
    if kind == "long":
        print("long", file=sys.stderr)
    return kind


def never():
    return "not run"


print("ready", flush=True)
for line in sys.stdin:
    line = line.strip()
    result = a(4) if line == "a" else b(line)
    print(f"done {line} {result}", flush=True)
if len(sys.argv) > 99:
    never()
