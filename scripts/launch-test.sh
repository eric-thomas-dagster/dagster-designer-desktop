#!/usr/bin/env bash
# Starts the backend from a BUILT app's resources exactly the way the app does and checks that it comes up and answers. It
# catches what unit tests can't: a file missing from the bundle, a uv that won't run, a dependency that won't install on this
# OS, a backend that fails to import.
#
# A build with the offline bundle (resources/offline/, see build-offline-bundle.sh) starts like the app does then: the bundled
# Python runs launch_backend.py, which installs the backend's environment from the bundled wheels. It runs as on a fresh
# machine: its own empty uv cache, home folder and Python install dir. With OFFLINE=1 it goes further, and expects no network
# at all (the Release workflow runs it with networking blocked): the catalog must come from the bundle, and a new project must
# be created, get its dependencies, and take a component from Eric's component library, all from the bundled wheels.
#
# A build without the bundle starts with `uv run` (uv fetches Python and the dependencies), as before.
#
# usage: launch-test.sh <resource dir>      e.g. ".../Dagster Designer.app/Contents/Resources"
# env:   PORT (default 18765), TIMEOUT seconds to wait for the first start (default 900), OFFLINE=1 (see above)
set -uo pipefail

RES="${1:?usage: launch-test.sh <resource dir>}"
RES="$(cd "$RES" 2>/dev/null && pwd)" || { echo "LAUNCH TEST FAILED: no such resource dir: $1" >&2; exit 1; }   # absolute: the script changes directory
PORT="${PORT:-18765}"
TIMEOUT="${TIMEOUT:-900}"
OFFLINE="${OFFLINE:-0}"
UV="$RES/bin/uv"
[ -e "$UV" ] || { [ -e "$UV.exe" ] && UV="$UV.exe"; }   # Windows names it uv.exe
BACKEND="$RES/backend"
BUNDLE="$RES/offline"

fail() { echo "LAUNCH TEST FAILED: $*" >&2; exit 1; }

[ -e "$UV" ] || fail "the bundled uv is missing: $RES/bin/uv"
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) ;;  # Windows has no executable bit; running it below is the real check
  *) [ -x "$UV" ] || fail "the bundled uv is not executable: $UV" ;;
esac
[ -f "$BACKEND/app/main.py" ] || fail "the bundled backend is missing app/main.py: $BACKEND"
[ -f "$BACKEND/uv.lock" ] || fail "the bundled backend is missing uv.lock: $BACKEND"
"$UV" --version > /dev/null || fail "the bundled uv doesn't run"

PY=""
if [ -f "$BUNDLE/bundle.json" ]; then
  # Where the Python is, as the app reads it (src/main.rs offline_launch).
  rel=$(sed -n 's/.*"python_exe": *"\([^"]*\)".*/\1/p' "$BUNDLE/bundle.json" | head -1)
  PY="$BUNDLE/$rel"
  [ -n "$rel" ] && [ -f "$PY" ] || fail "the offline bundle's Python is missing: $BUNDLE/${rel:-<no python_exe in bundle.json>}"
  [ -f "$BUNDLE/launch_backend.py" ] || fail "the offline bundle is missing launch_backend.py: $BUNDLE"
  [ -d "$BUNDLE/wheelhouse" ] || fail "the offline bundle is missing its wheelhouse: $BUNDLE"
  "$PY" -c 'import sys' || fail "the bundled Python doesn't run: $PY"
  echo "offline bundle: $(tr -d '\n' < "$BUNDLE/bundle.json")"
elif [ "$OFFLINE" = 1 ]; then
  fail "OFFLINE=1 but this build has no offline bundle ($BUNDLE/bundle.json)"
fi
json() { if [ -n "$PY" ]; then "$PY" -c "$1"; else "$UV" run python -c "$1"; fi; }   # no `uv run` offline: it would sync

work=$(mktemp -d)
log="$work/backend.log"
cd "$BACKEND" || fail "can't enter $BACKEND"
if [ -n "$PY" ]; then
  mkdir -p "$work/home"
  HOME="$work/home" USERPROFILE="$work/home" UV_CACHE_DIR="$work/uv-cache" UV_TOOL_DIR="$work/uv-tools" \
  UV_PYTHON_INSTALL_DIR="$work/uv-pythons" DESIGNER_OFFLINE_BUNDLE="$BUNDLE" \
  DATA_DIR="$work/data" PROJECTS_DIR="$work/projects" PYTHONUTF8=1 \
    "$PY" "$BUNDLE/launch_backend.py" --uv "$UV" --venv "$work/backend-env" -- \
      app.main:app --host 127.0.0.1 --port "$PORT" > "$log" 2>&1 &
else
  DATA_DIR="$work/data" PROJECTS_DIR="$work/projects" PYTHONUTF8=1 \
    "$UV" run uvicorn app.main:app --host 127.0.0.1 --port "$PORT" > "$log" 2>&1 &
fi
pid=$!
cleanup() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
trap cleanup EXIT

show_log() { echo "---- last lines of the backend log ----" >&2; tail -40 "$log" >&2; }
api() { curl -fsS --noproxy '*' "$@"; }

start=$(date +%s)
until api "http://127.0.0.1:$PORT/health" > /dev/null 2>&1; do
  kill -0 "$pid" 2>/dev/null || { show_log; fail "the backend exited before it came up"; }
  [ $(( $(date +%s) - start )) -lt "$TIMEOUT" ] || { show_log; fail "no answer from /health after ${TIMEOUT}s"; }
  sleep 3
done
echo "backend up after $(( $(date +%s) - start ))s"

# Past /health: routes that touch the app's own code and settings, not just the web server.
for path in /api/v1/ai/providers /api/v1/projects/summary; do
  body=$(api "http://127.0.0.1:$PORT$path") || { show_log; fail "GET $path failed"; }
  echo "$body" | json 'import json,sys; json.load(sys.stdin)' 2>/dev/null || fail "GET $path did not return JSON: ${body:0:200}"
  echo "ok  GET $path"
done

if [ "$OFFLINE" = 1 ]; then
  B="http://127.0.0.1:$PORT/api/v1"
  # The catalog, from the bundled library wheel.
  manifest=$(api "$B/templates/manifest") || { show_log; fail "GET /templates/manifest failed offline (no bundled catalog?)"; }
  count=$(echo "$manifest" | json 'import json,sys; print(len(json.load(sys.stdin)["components"]))') || fail "the manifest is not JSON"
  [ "$count" -gt 100 ] || fail "the bundled catalog has only $count components"
  status=$(api "$B/templates/catalog-status") || fail "GET /templates/catalog-status failed"
  echo "$status" | json 'import json,sys; s=json.load(sys.stdin); assert s["source"]=="bundled" and s["offline"] and s["bundled"], s' \
    || fail "the catalog should say it is the bundled one, offline: $status"
  echo "ok  offline catalog: $count components ($status)"
  # A component to add later: one with no extra requirements of its own, so nothing past the library itself is needed.
  component=$(echo "$manifest" | json 'import json,sys; print(next(c["id"] for c in json.load(sys.stdin)["components"] if not (c.get("dependencies") or {}).get("pip") and c.get("category") not in ("resources","sensors","io_managers")))')

  # A new project: create-dagster, then its dependencies, from the bundled wheels.
  t=$(date +%s)
  project=$(api -X POST "$B/projects" -H 'Content-Type: application/json' -d '{"name":"offline launch test"}') \
    || { show_log; fail "creating a project offline failed"; }
  project_id=$(echo "$project" | json 'import json,sys; print(json.load(sys.stdin)["id"])')
  echo "ok  project created offline in $(( $(date +%s) - t ))s"
  t=$(date +%s)
  while :; do
    deps=$(api "$B/projects/$project_id/dependency-status") || fail "GET dependency-status failed"
    state=$(echo "$deps" | json 'import json,sys; print(json.load(sys.stdin).get("status"))')
    [ "$state" = success ] && break
    [ "$state" = error ] && { echo "$deps" | json 'import json,sys; d=json.load(sys.stdin); print(d.get("error")); print("\n".join(d.get("output","").splitlines()[-25:]))' >&2; fail "installing the new project's dependencies offline failed"; }
    [ $(( $(date +%s) - t )) -lt 900 ] || fail "the new project's dependencies were still installing after 900s"
    sleep 5
  done
  echo "ok  project dependencies installed offline in $(( $(date +%s) - t ))s"
  t=$(date +%s)
  added=$(api -X POST "$B/templates/install-via-cli/$component" -H 'Content-Type: application/json' \
    -d "{\"project_id\":\"$project_id\",\"config\":{},\"template_only\":true}") || { show_log; fail "adding $component from the library offline failed"; }
  echo "$added" | json 'import json,sys; assert json.load(sys.stdin)["success"]' || fail "adding $component offline: $added"
  echo "ok  added $component from Eric's component library offline in $(( $(date +%s) - t ))s"
fi
echo "LAUNCH TEST PASSED"
