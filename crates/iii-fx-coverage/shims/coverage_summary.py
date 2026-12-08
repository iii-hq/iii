import glob, json, os, subprocess, sys
state, root = sys.argv[1], sys.argv[2]
subprocess.run([sys.executable, "-m", "coverage", "json", "--data-file", f"{state}/coverage.data",
                "--show-contexts", "-o", f"{state}/coverage.json", "-q"], cwd=root, check=True)
acks = [int(open(f).read() or 0) for f in glob.glob(f"{state}/coverage-pids/*.ack")]
last = f"c{max(acks) - 1}" if acks else "c0"
result = {"last": {}, "total": {}}
for file, data in json.load(open(f"{state}/coverage.json"))["files"].items():
    text = open(os.path.join(root, file)).read().split("\n")
    executed, missing = set(data["executed_lines"]), set(data["missing_lines"])
    partly = sorted({a for a, b in data.get("missing_branches", []) if a in executed})
    line = lambda n: text[n - 1].strip() if 0 < n <= len(text) else ""
    result["last"][file] = sorted(int(n) for n, contexts in data.get("contexts", {}).items() if last in contexts)
    result["total"][file] = {
        "lines": len(executed | missing),
        "ran": len(executed) - len(partly),
        "partly": [[n, line(n)] for n in partly],
        "not_run": [[n, line(n)] for n in sorted(missing)],
    }
print(json.dumps(result))
