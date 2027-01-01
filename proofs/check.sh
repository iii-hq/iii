#!/bin/sh
# Checks the proofs, and that the real code does what the proven models do.
# LEAN is the program of Lean 4.27, or of a later one.
set -eu
cd "$(dirname "$0")"
lean=${LEAN:-lean}
out=$(mktemp -d)
trap 'rm -r "$out"' EXIT
for model in Effects Identity; do
  "$lean" -DwarningAsError=true -o "$out/$model.olean" "$model.lean"
done
LEAN_PATH=$out "$lean" --run CheckEffects.lean effects.trace
LEAN_PATH=$out "$lean" --run CheckIdentity.lean identity.trace
