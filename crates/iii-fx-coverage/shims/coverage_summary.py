import ast, coverage, glob, json, os, sys, tokenize
state, root, archive = sys.argv[1], sys.argv[2], sys.argv[3]
# A context is the time between two snapshots. `last` is each context that no
# summary printed yet: after a snapshot that failed, it covers that one too.
printed_file = f"{state}/coverage-contexts.json"
next_file = printed_file + ".next"
# A summary writes its archive (a temp file, then a rename), then commits its
# state. One that stopped after it wrote the `.next` state: when its archive is
# out (no temp file), its commit ends here; else both go, and the same
# contexts are read again. The temp file says that the archive is not out: it
# goes last, and stays while the `.next` state stays.


def is_there(path):
    # Only "no such file" is a no: any other error stops the summary.
    try:
        os.stat(path)
        return True
    except FileNotFoundError:
        return False


try:
    if is_there(next_file):
        with open(next_file) as f:
            earlier = json.load(f)
        if is_there(earlier["archive"] + ".tmp"):
            os.remove(next_file)
            os.remove(earlier["archive"] + ".tmp")
        else:
            os.replace(next_file, printed_file)
except OSError as error:
    print(f"iii-fx-coverage: snapshot failed: cannot end the commit of an earlier summary: {error}",
          file=sys.stderr)
    sys.exit(3)
os.chdir(root)  # the JSON has the files as paths from here
cov = coverage.Coverage(data_file=f"{state}/all.data", config_file=False)
cov.combine(glob.glob(f"{glob.escape(state)}/coverage.data.*"), strict=True, keep=True)
# Each line and each branch is code, also after `# pragma: no cover`.
for option in ("exclude_lines", "partial_branches"):
    cov.set_option(f"report:{option}", [])
# ignore_errors: a source file that is gone is left out of the JSON, with a
# warning on stderr, and does not fail each later summary.
cov.json_report(outfile=f"{state}/coverage.json", show_contexts=True, ignore_errors=True)
printed = set(json.load(open(printed_file))["printed"]) if os.path.exists(printed_file) else set()
files = json.load(open(f"{state}/coverage.json"))["files"]
new = {c for data in files.values() for contexts in data.get("contexts", {}).values() for c in contexts} - printed
result = {"last": {}, "total": {}}
other_file = f"{state}/other-text"
other = {json.loads(line) for line in open(other_file)} if os.path.exists(other_file) else set()
greenlets = os.path.exists(f"{state}/greenlets")
if greenlets:
    result["notes"] = ["the worker has greenlets (gevent, eventlet, SQLAlchemy) from a folder that Python "
                       "does not have at its start, or on a Python before 3.12, so the check does not know "
                       "which lines ran; install them in the environment of the worker, with Python 3.12 or later"]


def idle_lines(text):
    # The lines with only `...` or a text as their code, as in a Protocol: it does
    # nothing. Not `case x if save(x): ...`, and not `except kinds(): ...`.
    lines = {}
    names = (ast.Constant, ast.Name, ast.Attribute, ast.Tuple)
    for node in ast.walk(ast.parse(text)):
        if isinstance(node, (ast.stmt, ast.expr)):
            idle = isinstance(node, names) or isinstance(node, ast.Expr) and isinstance(node.value, ast.Constant)
            lines[node.lineno] = lines.get(node.lineno, True) and idle
    return {line for line, idle in lines.items() if idle}


for file, data in files.items():
    changed = file in other
    if changed:
        result.setdefault("notes", []).append(
            f"{file}: an import hook changes the code of this file, "
            "so the check does not know which of its lines ran")
    # A file that nothing imported has no line that ran, also with greenlets.
    if changed or greenlets and data["executed_lines"]:
        lines = len(data["executed_lines"]) + len(data["missing_lines"])
        result["total"][file] = {"lines": lines, "ran": 0, "partly": [], "not_run": []}
        continue
    # The text in the encoding that the file declares: a coding line or a BOM.
    try:
        with tokenize.open(os.path.join(root, file)) as source:
            text = source.read()
            idle = idle_lines(text)
            text = text.split("\n")
    except (OSError, SyntaxError, UnicodeDecodeError) as error:
        print(f"iii-fx-coverage: note: {file} is left out: {error}", file=sys.stderr)
        continue
    executed, missing = set(data["executed_lines"]), set(data["missing_lines"]) - idle
    partly = sorted({a for a, b in data.get("missing_branches", []) if a in executed})
    line = lambda n: text[n - 1].strip() if 0 < n <= len(text) else ""
    result["last"][file] = sorted(int(n) for n, contexts in data.get("contexts", {}).items() if new & set(contexts))
    result["total"][file] = {
        "lines": len(executed | missing),
        "ran": len(executed) - len(partly),
        "partly": [[n, line(n)] for n in partly],
        "not_run": [[n, line(n)] for n in sorted(missing)],
    }
try:
    with open(archive + ".tmp", "w") as out:
        out.write(json.dumps(result) + "\n")
    with open(next_file + ".tmp", "w") as out:
        json.dump({"archive": archive, "printed": sorted(printed | new)}, out)
    os.replace(next_file + ".tmp", next_file)
    os.replace(archive + ".tmp", archive)
except OSError as error:
    # Not out: the next summary reads the same contexts again. The temp
    # archive goes only after the `.next` state; else the next summary does it.
    try:
        os.remove(next_file + ".tmp")
    except OSError:
        pass
    try:
        if os.path.exists(next_file):
            os.remove(next_file)
        os.remove(archive + ".tmp")
    except OSError:
        pass
    print(f"iii-fx-coverage: snapshot failed: cannot write the archive {archive}: {error}", file=sys.stderr)
    sys.exit(3)
try:
    os.replace(next_file, printed_file)
except OSError as error:
    # The archive is out: the next summary ends the commit.
    print(f"iii-fx-coverage: note: the state is not committed yet: {error}", file=sys.stderr)
