#!/usr/bin/env bash
# Builds vendor/offline/ -- what the installed app needs to start, and to create a project, with no network:
#
#   python/                    a managed CPython (python-build-standalone, the same builds `uv python install` uses)
#   wheelhouse/                every wheel the backend needs, plus what a new project needs: create-dagster, dagster, the
#                              dg CLI, dagster-webserver, hatchling (projects build with it), Eric's component library and
#                              its CLI. The library wheel also carries the catalog snapshot (manifest.json + every schema.json).
#   backend-requirements.txt   the backend's locked dependencies (from backend/uv.lock), installed offline from wheelhouse/
#   project-requirements.txt   what a new project resolves to, pinned to the versions in wheelhouse/
#   bundle.json                versions and dates, read by the backend ("using bundled catalog from <date>")
#   launch_backend.py          starts the backend from all of the above (see that file)
#
# Run on each platform's runner before `tauri build` (wheels and Python are per platform). Needs network, uv and curl.
# usage: build-offline-bundle.sh            env: UV (default vendor/uv/uv, else uv on PATH), OFFLINE_PYTHON (default 3.12),
#                                                LIBRARY_VERSION / CREATE_DAGSTER_VERSION (default: latest on PyPI)
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(dirname "$here")"
backend="$(cd "${BACKEND_DIR:-$root/../backend}" && pwd)"
out="$root/vendor/offline"
PYVER="${OFFLINE_PYTHON:-3.12}"
UV="${UV:-}"
if [ -z "$UV" ]; then
  if [ -s "$root/vendor/uv/uv" ]; then UV="$root/vendor/uv/uv"; else UV="uv"; fi
fi
"$UV" --version

latest() { curl -fsS "https://pypi.org/pypi/$1/json" | "$UV" run --no-project --python "$PY" python -c 'import json,sys; print(json.load(sys.stdin)["info"]["version"])'; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
rm -rf "$out"
mkdir -p "$out/wheelhouse"

# 1. Python. Flattened into python/ so the app finds it at a fixed path.
"$UV" python install "$PYVER" --install-dir "$work/py" --no-bin
src="$(find "$work/py" -mindepth 1 -maxdepth 1 -type d -name 'cpython-*' | head -1)"
[ -n "$src" ] || { echo "uv did not install a Python into $work/py" >&2; exit 1; }
cp -R "$src" "$out/python"
if [ -f "$out/python/python.exe" ]; then
  PY="$out/python/python.exe"
else
  # bin/python and bin/python3 are symlinks to python3.X. The bundler copies a symlink as a second full copy of its
  # target, so keep only the real file (launch_backend.py and the backend look for python3.X).
  real="$(cd "$out/python/bin" && ls python3.* | grep -E '^python3\.[0-9]+$' | head -1)"
  for l in python python3; do [ -L "$out/python/bin/$l" ] && rm "$out/python/bin/$l"; done
  PY="$out/python/bin/$real"
fi
"$PY" -c 'import sys, ssl, sqlite3; print("bundled", sys.version)'

LIBRARY_VERSION="${LIBRARY_VERSION:-$(latest dagster-community-components)}"
CREATE_DAGSTER_VERSION="${CREATE_DAGSTER_VERSION:-$(latest create-dagster)}"
echo "library $LIBRARY_VERSION, create-dagster/dagster $CREATE_DAGSTER_VERSION"

# 2. The backend's locked dependencies, exactly as uv.lock pins them (the backend itself runs from its source folder).
(cd "$backend" && "$UV" export --frozen --no-dev --no-hashes --no-emit-project --no-header --no-annotate \
  --output-file "$out/backend-requirements.txt" > /dev/null)

# 3. What a new project needs, resolved for this Python and platform. create-dagster pins dagster to its own version, and
#    a project's dev group adds the dg CLI and the webserver; the library CLI runs `uv add dagster-community-components`;
#    projects build with hatchling (and its editables, for the editable install).
cat > "$work/project.in" <<EOF
create-dagster==$CREATE_DAGSTER_VERSION
dagster==$CREATE_DAGSTER_VERSION
dagster-dg-cli==$CREATE_DAGSTER_VERSION
dagster-dg-core==$CREATE_DAGSTER_VERSION
dagster-webserver==$CREATE_DAGSTER_VERSION
dagster-community-components==$LIBRARY_VERSION
dagster-community-components-cli
hatchling
editables
EOF
#    Seeded with the backend's pins: uv keeps an output file's existing versions where they still fit, so the project
#    shares the backend's numpy, pandas, grpcio, ... instead of shipping a second copy of each (~25 MB on Windows).
cp "$out/backend-requirements.txt" "$out/project-requirements.txt"
"$UV" pip compile "$work/project.in" --python "$PY" --no-header --no-annotate --quiet --output-file "$out/project-requirements.txt"

# 4. The wheels. Both lists are fully pinned (every transitive dependency), so --no-deps; separate runs because they pin
#    different dagster versions. pip wheel keeps published wheels as they are and builds any sdist-only package.
"$UV" venv --python "$PY" --seed --quiet "$work/venv"
if [ -f "$work/venv/Scripts/python.exe" ]; then VPY="$work/venv/Scripts/python.exe"; else VPY="$work/venv/bin/python"; fi
for req in backend-requirements.txt project-requirements.txt; do
  "$VPY" -m pip wheel --quiet --disable-pip-version-check --no-deps --wheel-dir "$out/wheelhouse" -r "$out/$req"
done

# 5. A project's `uv sync` / `uv add` lock for every platform the project allows, not just this one. Designer narrows a
#    project created offline to the bundled Python's minor version (the wheels are built for it alone -- see the backend's
#    core/offline_bundle.py), but the lock still needs *a* file for each package version that only applies on another
#    platform (uvloop off Windows, pywin32 on it, ...): never installed here, only read for its metadata. So resolve the
#    same set universally and add the smallest published file of each version the wheelhouse lacks.
PYMINOR="$("$PY" -c 'import sys; print(f"{sys.version_info[0]}.{sys.version_info[1]}")')"
PYNEXT="$("$PY" -c 'import sys; print(f"{sys.version_info[0]}.{sys.version_info[1] + 1}")')"
cp "$out/project-requirements.txt" "$work/universal.txt"
"$UV" pip compile "$work/project.in" --universal --python-version "$PYMINOR" --no-header --no-annotate --quiet --output-file "$work/universal.txt"
"$PY" - "$work/universal.txt" "$out/wheelhouse" <<'PY'
import json, os, re, sys, urllib.request
universal, wheelhouse = sys.argv[1:3]
norm = lambda n: re.sub(r"[-_.]+", "-", n).lower()
have = {(norm(f.split("-")[0]), f.split("-")[1]) for f in os.listdir(wheelhouse) if f.endswith((".whl", ".tar.gz", ".zip"))}
for line in open(universal):
    req = line.split(";")[0].strip()
    if not req or req.startswith("#") or "==" not in req:
        continue
    name, version = (x.strip() for x in req.split("=="))
    if (norm(name), version) in have:
        continue
    files = json.load(urllib.request.urlopen(f"https://pypi.org/pypi/{name}/{version}/json"))["urls"]
    smallest = min(files, key=lambda f: f["size"])
    print(f"  for other platforms' locks: {smallest['filename']} ({smallest['size'] // 1024} KB)")
    urllib.request.urlretrieve(smallest["url"], os.path.join(wheelhouse, smallest["filename"]))
PY

# 6. Prove it all works from the wheelhouse alone before anything ships: the backend's environment, and a new project
#    the way Designer makes one offline (create-dagster, `uv sync`, the library CLI's `uv add`).
"$UV" venv --python "$PY" --quiet "$work/check-backend"
"$UV" pip sync --quiet --offline --no-index --find-links "$out/wheelhouse" --python "$work/check-backend" "$out/backend-requirements.txt"
(
  # What the backend sets while offline (core/offline_bundle.py): wheelhouse only, the bundled Python first.
  export UV_OFFLINE=1 UV_NO_INDEX=1 UV_FIND_LINKS="$out/wheelhouse" UV_PYTHON_PREFERENCE=system UV_NO_WORKSPACE=1 \
         PATH="$(dirname "$PY"):$PATH" UV_CACHE_DIR="$work/check-cache" UV_TOOL_DIR="$work/check-tools"
  "$UV" tool run create-dagster project "$work/check-project" --no-uv-sync > /dev/null
  cd "$work/check-project"
  sed -i.bak -E "s/^requires-python = .*/requires-python = \">=$PYMINOR,<$PYNEXT\"/" pyproject.toml   # as Designer does offline
  "$UV" sync --quiet
  "$UV" add --quiet "dagster-community-components==$LIBRARY_VERSION"
  "$UV" run --quiet python -c 'import dagster_community_components, dagster; print("offline project ok: dagster", dagster.__version__)'
)

lib_whl="$(cd "$out/wheelhouse" && ls dagster_community_components-"$LIBRARY_VERSION"-*.whl | head -1)"
"$PY" - "$out" "$lib_whl" "$LIBRARY_VERSION" "$CREATE_DAGSTER_VERSION" "${PY#"$out/"}" <<'PY'
import datetime, json, platform, sys, zipfile
out, whl, lib, cd, python_exe = sys.argv[1:6]
manifest = json.loads(zipfile.ZipFile(f"{out}/wheelhouse/{whl}").read("dagster_community_components/manifest.json"))
json.dump({
    "python_exe": python_exe,
    "library_version": lib,
    "library_wheel": whl,
    "create_dagster_version": cd,
    "catalog_last_updated": manifest.get("last_updated", ""),
    "catalog_components": len(manifest.get("components", [])),
    "python": platform.python_version(),
    "built_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
}, open(f"{out}/bundle.json", "w"), indent=2)
PY
cp "$here/launch_backend.py" "$out/launch_backend.py"
cat "$out/bundle.json"
echo "wheelhouse: $(ls "$out/wheelhouse" | wc -l | tr -d ' ') wheels, $(du -sh "$out/wheelhouse" | cut -f1); python: $(du -sh "$out/python" | cut -f1); total: $(du -sh "$out" | cut -f1)"
