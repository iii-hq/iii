#!/usr/bin/env bash
# Offline checks of the driver: no host change, no network, nothing written beside the sources.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
project=$here/../project

# bash -n parses its first file only: one call per script.
for script in build.sh collect-logs.sh selftest.sh sign.sh; do
  bash -n "$here/$script"
done
# Parse every Python file without writing __pycache__.
python3 -I -c 'import ast, sys
for path in sys.argv[1:]:
    with open(path) as handle:
        ast.parse(handle.read(), path)' "$here"/*.py "$project"/*/main.py
python3 -I -c 'import json, sys
for path in sys.argv[1:]:
    with open(path) as handle:
        json.load(handle)' "$project"/*/cases.json
python3 -I -B -m unittest discover -s "$here" -p 'test_*.py'
for lane in x86_64-vm x86_64-jail aarch64-jail; do
  python3 -I -B "$here/fxproof.py" run --dry-run --lane "$lane" --build "$here" --report /dev/null >/dev/null
done
echo "selftest: ok"
