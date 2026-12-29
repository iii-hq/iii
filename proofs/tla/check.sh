#!/usr/bin/env bash
# Checks the models with TLC: the design holds in every order of events, and without each
# safeguard that it needs, it does not. `check.sh large` also runs the sizes that take minutes.
# Needs Java 11 or later. TLA2TOOLS names a tla2tools.jar; without it, the release below is used.
set -euo pipefail
cd "$(dirname "$0")"

version=v1.7.4
sha256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
jar=${TLA2TOOLS:-$work/tla2tools.jar}
if [ -z "${TLA2TOOLS:-}" ]; then
  curl -fsSL -o "$jar" \
    "https://github.com/tlaplus/tlaplus/releases/download/$version/tla2tools.jar"
  echo "$sha256  $jar" | sha256sum --check --quiet
fi

# tlc <model> [constant=value ...]: runs the model with these constants changed.
tlc() {
  local model=$1 change
  shift
  cp "$model.cfg" "$work/run.cfg"
  for change in "$@"; do
    grep -q "^    ${change%%=*} = " "$work/run.cfg" || { echo "no constant ${change%%=*}" >&2; exit 1; }
    sed -i.bak "s/^    ${change%%=*} = .*/    ${change%%=*} = ${change#*=}/" "$work/run.cfg"
  done
  # TLC names its folder by the second, and refuses one that is there.
  rm -rf "$work/states"
  java -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto -nowarning \
    -metadir "$work/states" -config "$work/run.cfg" "$model.tla" >"$work/log" 2>&1 || true
}

holds() {
  tlc "$@"
  grep -q "No error has been found" "$work/log" || { cat "$work/log"; echo "FAILED: $*" >&2; exit 1; }
  echo "holds   $*: $(grep -oE '[0-9]+ distinct states found, 0 states left' "$work/log" | tail -1 | cut -d' ' -f1) states"
}

# breaks <what must fail> <model> [constant=value ...]
breaks() {
  local property=$1
  shift
  tlc "$@"
  grep -qE "$property (is violated|were violated)" "$work/log" ||
    { cat "$work/log"; echo "NOT CAUGHT: $*" >&2; exit 1; }
  echo "breaks  $*: $property"
}

# A run of N steps, each a durable call.
holds DurableRun
holds DurableRun 'SaveRule="keys"'
breaks EffectOnce DurableRun EffectHasKey=FALSE
breaks DoneIsKept DurableRun SavedBeforeAnswer=FALSE
breaks "Action property OnlyForward" DurableRun 'SaveRule="any"'
breaks "Action property OnlyForward" DurableRun 'SaveRule="last key"'
# These two only save work.
holds DurableRun NextHasKey=FALSE OldRunRefused=FALSE

# A function with a durable observer.
holds DurableEvent
breaks AnsweredIsStored DurableEvent StoredBeforeAnswer=FALSE
breaks AnsweredIsStored DurableEvent ObserverOnDisk=FALSE
breaks Once DurableEvent EventHasKey=FALSE
breaks Once DurableEvent CallHasKey=FALSE
# This one only saves work, so a queue on RabbitMQ can do without it.
holds DurableEvent QueueKnowsKeys=FALSE
# Not a fault of the design, but its limit: a caller that gives up after an error.
breaks "Temporal properties" DurableEvent CallerCallsAgain=FALSE

if [ "${1:-}" = large ]; then
  holds DurableRun Faults=3
  holds DurableRun N=3
  holds DurableEvent Faults=12
fi
