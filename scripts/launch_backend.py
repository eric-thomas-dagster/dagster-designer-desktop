"""Starts the Dagster Designer backend from the installed app's offline bundle, with no network.

Run by the app (src/main.rs) with the bundled Python, from the backend's source folder:

    <offline>/python/bin/python3.12 <offline>/launch_backend.py --uv <uv> --venv <app data>/backend-env -- <uvicorn args>

The first launch (and the first after an update changes the backend's dependencies, or after the app moves) builds the
backend's environment at --venv from <offline>/wheelhouse with `uv pip sync --offline --no-index`: nothing is downloaded.
Later launches find it ready and start straight away. If the offline install ever fails it tries once more with the
network, so a damaged bundle still starts on a connected machine. Then it runs uvicorn from that environment.

Only the standard library: it runs on the bare bundled Python, before any environment exists.
"""

import argparse
import hashlib
import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REQUIREMENTS = HERE / "backend-requirements.txt"
WHEELHOUSE = HERE / "wheelhouse"
STAMP = ".designer-bundle"
# Bump to force every install to rebuild its environment once.
LAYOUT = "1"


def log(msg: str) -> None:
    print(f"[launch_backend] {msg}", flush=True)


def venv_python(venv: Path) -> Path:
    return venv / "Scripts" / "python.exe" if sys.platform == "win32" else venv / "bin" / "python"


def stamp_for() -> str:
    """What the environment was built from: the locked requirements, the wheels and the interpreter it points at (an
    AppImage is mounted somewhere new on every launch, and a venv stops working when its base Python moves)."""
    h = hashlib.sha256()
    h.update(LAYOUT.encode())
    h.update(REQUIREMENTS.read_bytes())
    h.update("\n".join(sorted(p.name for p in WHEELHOUSE.glob("*.whl"))).encode())
    h.update(str(Path(sys.executable).resolve()).encode())
    return h.hexdigest()


def run(cmd: list[str]) -> int:
    log("$ " + " ".join(cmd))
    return subprocess.run(cmd).returncode


def ensure_env(uv: str, venv: Path) -> None:
    want = stamp_for()
    stamp = venv / STAMP
    if venv_python(venv).exists() and stamp.exists() and stamp.read_text().strip() == want:
        return
    started = time.time()
    log(f"preparing the backend environment at {venv} from the bundled wheels (first launch or an update)")
    shutil.rmtree(venv, ignore_errors=True)
    if run([uv, "venv", "--quiet", "--python", sys.executable, str(venv)]) != 0:
        sys.exit("launch_backend: could not create the backend environment")
    sync = [uv, "pip", "sync", "--python", str(venv_python(venv)), "--find-links", str(WHEELHOUSE), str(REQUIREMENTS)]
    if run(sync[:3] + ["--offline", "--no-index"] + sync[3:]) != 0:
        log("installing from the bundled wheels failed; trying again with the network")
        if run(sync) != 0:
            sys.exit("launch_backend: could not install the backend's dependencies")
    stamp.write_text(want)
    log(f"backend environment ready in {time.time() - started:.0f}s")


def ignore_stray_console_events() -> list[str]:
    """Windows: don't let a stray console Ctrl+Break/Ctrl+C stop the backend through this launcher.

    Every process the app starts shares one hidden console, and Windows delivers a console control event to all of
    them. If this launcher got Ctrl+C, subprocess.run would raise KeyboardInterrupt and kill uvicorn on its way out
    (one such event, probably sent while a project's dev server was torn down, once took the whole app down). The app
    stops the backend by killing it (child.kill() and taskkill /F in src/main.rs), never with a console event, so
    ignoring them here loses nothing. Ctrl+C still works when someone runs this by hand in a terminal (stdin is a TTY).
    DESIGNER_IGNORE_CONSOLE_CTRL=0 turns this off, =1 always ignores Ctrl+C too. Returns the signal names ignored."""
    if sys.platform != "win32":
        return []
    switch = os.environ.get("DESIGNER_IGNORE_CONSOLE_CTRL", "").strip()
    if switch == "0":
        return []
    try:
        interactive = bool(sys.stdin) and sys.stdin.isatty()
    except (AttributeError, ValueError, OSError):
        interactive = False
    names = ["SIGBREAK"] + (["SIGINT"] if switch == "1" or not interactive else [])
    ignored = []
    for name in names:
        sig = getattr(signal, name, None)
        if sig is None:
            continue
        try:
            signal.signal(sig, lambda signum, frame: log(f"ignored a stray console event ({signum})"))
            ignored.append(name)
        except (ValueError, OSError):
            pass
    return ignored


def main() -> None:
    ignored = ignore_stray_console_events()
    if ignored:
        log("ignoring stray console events: " + ", ".join(ignored))
    parser = argparse.ArgumentParser()
    parser.add_argument("--uv", required=True)
    parser.add_argument("--venv", required=True, type=Path)
    parser.add_argument("uvicorn_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    uvicorn_args = args.uvicorn_args[1:] if args.uvicorn_args[:1] == ["--"] else args.uvicorn_args

    ensure_env(args.uv, args.venv)

    # What `uv run` used to give the backend: its environment active, so anything it starts finds that environment's tools.
    py = venv_python(args.venv)
    env = os.environ.copy()
    env["VIRTUAL_ENV"] = str(args.venv)
    env["PATH"] = f"{py.parent}{os.pathsep}{env.get('PATH', '')}"
    env.pop("PYTHONHOME", None)
    cmd = [str(py), "-m", "uvicorn", *uvicorn_args]
    log("$ " + " ".join(cmd))
    if sys.platform == "win32":
        # No exec on Windows (os.exec* starts a new process and exits this one, which the app would read as a crash).
        sys.exit(subprocess.run(cmd, env=env).returncode)
    os.execve(str(py), cmd, env)


if __name__ == "__main__":
    main()
