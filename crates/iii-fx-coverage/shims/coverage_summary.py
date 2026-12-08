import json, os, subprocess, sys
state, root = sys.argv[1], sys.argv[2]
# -i: a source file that is gone is left out of the JSON, with a warning on
# stderr, and does not fail each later summary.
subprocess.run([sys.executable, "-m", "coverage", "json", "--data-file", f"{state}/coverage.data",
                "--show-contexts", "-o", f"{state}/coverage.json", "-q", "-i"], cwd=root, check=True)
# A context is the time between two snapshots. `last` is each context that no
# summary printed yet: after a snapshot that failed, it covers that one too.
printed_file = f"{state}/coverage-contexts.json"
printed = set(json.load(open(printed_file))) if os.path.exists(printed_file) else set()
files = json.load(open(f"{state}/coverage.json"))["files"]
new = {c for data in files.values() for contexts in data.get("contexts", {}).values() for c in contexts} - printed
result = {"last": {}, "total": {}}
for file, data in files.items():
    try:
        text = open(os.path.join(root, file)).read().split("\n")
    except OSError:
        text = []
    executed, missing = set(data["executed_lines"]), set(data["missing_lines"])
    partly = sorted({a for a, b in data.get("missing_branches", []) if a in executed})
    line = lambda n: text[n - 1].strip() if 0 < n <= len(text) else ""
    result["last"][file] = sorted(int(n) for n, contexts in data.get("contexts", {}).items() if new & set(contexts))
    result["total"][file] = {
        "lines": len(executed | missing),
        "ran": len(executed) - len(partly),
        "partly": [[n, line(n)] for n in partly],
        "not_run": [[n, line(n)] for n in sorted(missing)],
    }
with open(printed_file + ".tmp", "w") as out:
    json.dump(sorted(printed | new), out)
os.replace(printed_file + ".tmp", printed_file)
print(json.dumps(result))
