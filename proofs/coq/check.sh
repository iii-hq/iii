#!/usr/bin/env bash
# Checks every proof from source, refuses axioms and unfinished proofs, rebuilds the cases
# that the Rust tests replay, and shows that the checks can fail. Needs Coq 8.18 and OCaml.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$here"/*.v "$here"/oracle.ml "$work"
cd "$work"

modules=(Grade Policy Sound)
if grep -nE '\b(Admitted|admit|Axiom|Parameter|Conjecture)\b' "${modules[@]/%/.v}"; then
  echo "an unfinished proof or an axiom" >&2
  exit 1
fi
for module in "${modules[@]}" Extract; do coqc -Q . IIIFx "$module.v" >/dev/null; done

# The kernel again, from the compiled files, by the separate checker.
coqchk -silent -o -Q . IIIFx "${modules[@]/#/IIIFx.}" >coqchk.txt 2>&1 || { cat coqchk.txt; exit 1; }

audit=$(coqc -Q . IIIFx Audit.v)
theorems=$(grep -c '^Print Assumptions' Audit.v)
closed=$(grep -c '^Closed under the global context$' <<<"$audit" || true)
if [ "$theorems" != "$closed" ]; then
  echo "$audit" >&2
  echo "$((theorems - closed)) of $theorems theorems rest on an assumption" >&2
  exit 1
fi

ocamlfind ocamlopt -package str -w -a model.mli model.ml oracle.ml -o oracle 2>/dev/null
./oracle
for cases in grade-table.csv policy-cases.txt; do
  if [ "${1:-}" = --write ]; then cp "$cases" "$here/$cases"; fi
  cmp "$cases" "$here/$cases" || { echo "$cases is stale: run check.sh --write" >&2; exit 1; }
done

# Broken variants. Each removes one condition, and its theorem must stop checking.
broken() { # name, module, text, replacement
  mkdir -p "broken-$1" && cp ./*.v "broken-$1"
  python3 - "broken-$1/$2.v" "$3" "$4" <<'PY'
import sys
path, old, new = sys.argv[1:]
text = open(path).read()
assert text.count(old) == 1, f"{old!r} is in {path} {text.count(old)} times"
open(path, "w").write(text.replace(old, new))
PY
  local answer=0
  (cd "broken-$1" && for m in "${modules[@]}"; do timeout 120 coqc -Q . IIIFx "$m.v" >/dev/null 2>&1 || exit $?; done) || answer=$?
  if [ "$answer" != 1 ]; then
    echo "the broken variant $1 was not refused (exit $answer)" >&2
    exit 1
  fi
  echo "  refused as expected: $1"
}
broken proven-without-a-seal Grade 'if negb sealed then capped' 'if negb (sealed || proved) then capped'
broken proof-past-a-ceiling Grade ' && (rank Confirmed <=? rank ceiling)' ''
broken dearest-tier-decides Policy 'if req t <? b then req t else b) end) ts None.' \
  'if b <? req t then req t else b) end) ts None.'
broken a-read-grant-covers-deletes Policy 'LDelete => a (deletes t)' \
  'LDelete => a (deletes t) || a (reads t)'

echo "$theorems theorems checked with no axioms; $(wc -l < policy-cases.txt) policy and $(wc -l < grade-table.csv) grade cases are current"
