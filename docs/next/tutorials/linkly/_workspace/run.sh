#!/usr/bin/env bash
# End-to-end test for one Linkly chapter, or for every chapter with `all`.
#
#   ./run.sh 1
#   ./run.sh all
#
# TEMPLATES_DIR points at the `iii` directory of a templates checkout.
# ENGINE_PORT, HTTP_PORT and BROWSER_PORT move the engine, the http worker and
# the rbac-proxy listener off their tutorial defaults (49134, 3111, 3110), and
# NAMESPACE moves the project off `default`, so a run can share a host with
# another engine. KEEP_WORK=1 keeps each chapter's
# project and logs after it passes.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../../../.." && pwd)"
TEMPLATES_DIR="${TEMPLATES_DIR:-$REPO/../templates-linkly/iii}"
# The queue provider is namespace-scoped from 0.23.0 on. Point III_BIN
# at a build that has it when the installed iii is older.
III_BIN="${III_BIN:-$REPO/target/release/iii}"
[[ -x "$III_BIN" ]] || III_BIN="$(command -v iii)"
NAMESPACE="${NAMESPACE:-default}"
HTTP_PORT="${HTTP_PORT:-3111}"
ENGINE_PORT="${ENGINE_PORT:-49134}"
BROWSER_PORT="${BROWSER_PORT:-3110}"

if [[ ! -d "$TEMPLATES_DIR/linkly" ]]; then
  echo "error: no linkly template at $TEMPLATES_DIR/linkly" >&2
  exit 2
fi

port_open() { nc -z 127.0.0.1 "$1" >/dev/null 2>&1; }

wait_for_port() {
  local port=$1 tries=${2:-120}
  for ((i = 0; i < tries; i++)); do
    port_open "$port" && return 0
    sleep 1
  done
  return 1
}

# VM workers build their image, dependencies included, on their first start
# (iii call sandbox::build), so the engine and http ports open long before every
# worker has registered. Wait for compose to report every container running.
# Fail as soon as one did not start: a container that is not required fails
# without failing the up, which compose reports as `✗ Containers Running (n/m)`.
# Compose shows that header whenever a container is failed, so one that fails and
# would recover through `restart:` also fails the chapter at once; for the
# tutorial that is acceptable.
wait_for_containers() {
  local log=$1 tries=${2:-600}
  local status
  for ((i = 0; i < tries; i++)); do
    # The latest status decides: a container can fail after an earlier line
    # reported every one running.
    # LC_ALL=C: BSD grep (macOS) fails a backreference on UTF-8 input in a UTF-8 locale.
    status="$(LC_ALL=C grep -oE '(✗ )?Containers (Running \([0-9]+/[0-9]+\)|Cancelled|Failed)' "$log" | tail -n 1)"
    case "$status" in
      "✗ "* | *Cancelled | *Failed) return 1 ;;
    esac
    LC_ALL=C grep -qE '^Containers Running \(([0-9]+)/\1\)$' <<<"$status" && return 0
    sleep 1
  done
  return 1
}

stop_compose() {
  local pid=$1 waited=0 rc=0
  kill -TERM "$pid" 2>/dev/null
  while kill -0 "$pid" 2>/dev/null && ((waited < 60)); do
    sleep 1
    ((waited++))
  done
  if kill -0 "$pid" 2>/dev/null; then
    echo "  FAIL: compose daemon $pid still alive after SIGTERM" >&2
    kill -KILL "$pid" 2>/dev/null
    rc=1
  fi
  wait "$pid" 2>/dev/null
  return $rc
}

# The scaffold ships worker-clients with the calls of `state` only. Chapters 3
# and 4 add the calls of `database` and `queue` with fx::generate, which reads
# the interface.json of the installed packages.
generate_clients() {
  local project=$1 chapter=$2 log=$3
  local rc=1
  local -a workers=(worker=database)
  ((chapter >= 4)) && workers+=(worker=queue)

  python3 "$HERE/clients.py" "$project" || return 1
  (cd "$project" && exec env -u III_URL "$III_BIN" compose --up -n "$NAMESPACE" --file clients-compose.yaml) >"$log" 2>&1 &
  local pid=$!
  if wait_for_port "$ENGINE_PORT" && wait_for_containers "$log"; then
    rc=0
    generate javascript "${workers[@]}" >>"$log" 2>&1 || rc=1
    if ((chapter >= 4)); then
      generate python worker=database >>"$log" 2>&1 || rc=1
    fi
  fi
  stop_compose "$pid" || rc=1
  return $rc
}

generate() {
  local target=$1
  shift
  "$III_BIN" call -n "$NAMESPACE" --engine "ws://127.0.0.1:$ENGINE_PORT" fx::generate "target=$target" "$@"
}

run_chapter() {
  local chapter=$1
  local work
  work="$(mktemp -d)"
  local project="$work/linkly"
  local log="$work/compose.log"
  local rc=0

  echo "== Ch. $chapter =="

  # A per-run state directory keeps one chapter's engine configuration out of
  # the next one's. The package cache stays shared.
  export III_COMPOSE_STATE_DIR="$work/compose-state"
  mkdir -p "$III_COMPOSE_STATE_DIR"
  mkdir -p "$HOME/.iii/compose/packages"
  ln -s "$HOME/.iii/compose/packages" "$III_COMPOSE_STATE_DIR/packages"

  (cd "$work" && "$III_BIN" project init linkly -t linkly --skip-iii --template-dir "$TEMPLATES_DIR") \
    >"$work/init.log" 2>&1 </dev/null || {
    echo "  FAIL: scaffold" >&2
    sed -n '1,40p' "$work/init.log" >&2
    rm -rf "$work"
    return 1
  }

  python3 "$HERE/enable.py" "$project" "$chapter" || {
    rm -rf "$work"
    return 1
  }

  python3 "$HERE/ports.py" "$project" "$ENGINE_PORT" "$HTTP_PORT" "$BROWSER_PORT" "$NAMESPACE" || {
    rm -rf "$work"
    return 1
  }

  if ((chapter >= 7)); then
    cp -R "$HERE/browser-stand-in" "$project/"
    # The browser SDK has the version of the scaffold's iii-sdk, as in the chapter.
    (cd "$project/browser-stand-in" &&
      npm pkg set "dependencies.iii-browser-sdk=$(node -p 'require("../link/package.json").dependencies["iii-sdk"]')") || {
      echo "  FAIL: no iii-sdk version for browser-stand-in" >&2
      rm -rf "$work"
      return 1
    }
  fi

  if ((chapter >= 3)); then
    generate_clients "$project" "$chapter" "$work/clients.log" || {
      echo "  FAIL: fx::generate for worker-clients" >&2
      tail -30 "$work/clients.log" >&2
      rm -rf "$work"
      return 1
    }
  fi

  if grep -q "^[^#[:space:]]" "$project/analytics/src/main.py"; then
    (cd "$project/analytics" && python3 -m venv .venv &&
      .venv/bin/pip install --quiet -r requirements.txt) >>"$work/pip.log" 2>&1 || {
      echo "  FAIL: pip install in analytics" >&2
      tail -20 "$work/pip.log" >&2
      rm -rf "$work"
      return 1
    }
  fi

  local entry dir source
  for entry in link:src/index.ts click-streamer:src/index.ts \
    bulk-importer:src/index.ts auth:src/index.ts channel-client:import-links.js \
    browser-stand-in:confirm.js; do
    dir="${entry%%:*}"
    source="${entry#*:}"
    [[ -f "$project/$dir/$source" ]] || continue
    grep -q "^[^/[:space:]]" "$project/$dir/$source" || continue
    (cd "$project/$dir" && npm install --silent) >>"$work/npm.log" 2>&1 || {
      echo "  FAIL: npm install in $dir" >&2
      tail -20 "$work/npm.log" >&2
      rm -rf "$work"
      return 1
    }
  done

  # III_URL would point compose at an existing engine instead of starting the
  # one the compose file describes.
  (cd "$project" && exec env -u III_URL "$III_BIN" compose --up -n "$NAMESPACE" --file worker-compose.yaml) >"$log" 2>&1 &
  local compose_pid=$!

  if ! wait_for_port "$ENGINE_PORT"; then
    echo "  FAIL: engine never listened on $ENGINE_PORT" >&2
    tail -30 "$log" >&2
    rc=1
  elif ! wait_for_port "$HTTP_PORT"; then
    echo "  FAIL: http worker never listened on $HTTP_PORT" >&2
    tail -30 "$log" >&2
    rc=1
  elif ! wait_for_containers "$log"; then
    echo "  FAIL: compose never reported every container running" >&2
    tail -30 "$log" >&2
    rc=1
  else
    sleep 5
    PROJECT="$project" NAMESPACE="$NAMESPACE" III_NAMESPACE="$NAMESPACE" HTTP="http://127.0.0.1:$HTTP_PORT" \
      III_URL="ws://127.0.0.1:$ENGINE_PORT" BROWSER_URL="ws://localhost:$BROWSER_PORT" \
      BROWSER_PORT="$BROWSER_PORT" III_BIN="$III_BIN" LOG="$log" bash "$HERE/assert/ch$chapter.sh"
    rc=$?
  fi

  stop_compose "$compose_pid" || rc=1

  local port
  for port in "$ENGINE_PORT" "$HTTP_PORT" "$BROWSER_PORT"; do
    if port_open "$port"; then
      echo "  FAIL: port $port still open after shutdown" >&2
      rc=1
    fi
  done

  if ((rc != 0)) && grep -q "queue provider\|queue_provider_namespace_unsupported" "$log" \
    "$III_COMPOSE_STATE_DIR"/*/*/logs/*.log 2>/dev/null; then
    echo "  note: the published queue worker is not namespace-aware; chapters 4-7" >&2
    echo "        need a queue release built against a namespace-aware SDK." >&2
  fi

  if ((rc == 0)); then
    echo "  PASS"
    if [[ "${KEEP_WORK:-}" == 1 ]]; then
      echo "  work kept at $work"
    else
      rm -rf "$work"
    fi
  else
    echo "  work kept at $work" >&2
  fi
  return $rc
}

chapters=()
if [[ "${1:-}" == all ]]; then
  chapters=(1 2 3 4 5 6 7)
elif [[ -n "${1:-}" ]]; then
  chapters=("$1")
else
  echo "usage: $0 <chapter|all>" >&2
  exit 2
fi

failed=0
for chapter in "${chapters[@]}"; do
  run_chapter "$chapter" || failed=1
done
exit $failed
