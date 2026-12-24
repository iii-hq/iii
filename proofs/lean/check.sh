#!/usr/bin/env bash
# Builds the library and its examples, and compares two things with git: the fingerprints of
# `Iii.Proven` and `Iii.Stands` that iii knows, and the proof that its tests read. `--write` makes
# the second again.
# Needs Lean (`lake`, and `leanexport` of the same toolchain) and a Rust toolchain.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
cd "$here"
lake build
if grep -rnE '\b(sorry|axiom|native_decide|unsafe)\b' Iii Iii.lean examples --include='*.lean'; then
  echo "an unfinished proof, or an axiom" >&2
  exit 1
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
lake env leanexport Stock -- Stock.count_proven Stock.adjust_proven Stock.clear_proven Stock.count_stands > "$work/stock"
gzip -9nc "$work/stock" > "$work/stock.gz"
fixture="$here/../../crates/iii-fx-proof/tests/stock.gz"
if [ "${1:-}" = --write ]; then cp "$work/stock.gz" "$fixture"; fi
# `iii-fx-claims` refuses a proof whose library or axioms are not the ones in claim.rs.
cargo run --quiet --manifest-path "$here/../../Cargo.toml" -p iii-fx-proof --bin iii-fx-claims -- "$work/stock"
cmp <(gzip -dc "$fixture") "$work/stock" || { echo "$fixture is stale: run check.sh --write" >&2; exit 1; }
echo "the library is the one that iii knows, and the proof of the tests is current"
