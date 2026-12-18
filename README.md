# Dagster Designer Desktop

Tauri v2 (Rust) shell that wraps [Dagster Designer](https://github.com/eric-thomas-dagster/dagster_designer) as a native app for macOS (Apple Silicon), Windows and Linux: it starts the FastAPI backend as a sidecar process, loads the built Vite frontend, and adds:

- a native menu bar (File/Edit/View/Project/Actions/Window/Help), including **Project ▸ Import from…** for Airflow, ADF, SSIS, Control-M, Alteryx and other tools
- Open Recent, a `designer` terminal command, and opening project folders from the OS (see below)
- background mode with a tray icon, and native notifications when runs finish
- API keys and the Dagster+ token (from **Sign in to Dagster+**) kept in the OS keychain
- native folder and file pickers, drag-and-drop, and Open in VS Code / Cursor
- signed in-app updates, and a first launch that works with no network

## Layout assumption

This repo is meant to be checked out as the `src-tauri/` directory *inside* a `dagster_designer` checkout, as a sibling of `frontend/` and `backend/` — `tauri.conf.json` and the root-level `package.json`'s build scripts both resolve paths relative to that layout (`../frontend/dist`, `../backend/app`, etc.).

```
dagster_designer/
├── frontend/
├── backend/
├── package.json          # `npm run app:dev` / `app:build` (@tauri-apps/cli)
└── src-tauri/            # <- this repo
```

To set it up from scratch:

```sh
git clone https://github.com/eric-thomas-dagster/dagster_designer.git
cd dagster_designer
git clone https://github.com/eric-thomas-dagster/dagster-designer-desktop.git src-tauri
npm install
npm run app:dev
```

## Why a separate repo

`dagster_designer` is the actual product (web app usable on its own); this wrapper is optional desktop packaging for it. Keeping it separate means the wrapper's Rust/Tauri concerns (build targets, code signing, bundle config) don't clutter the app repo's history, and the app repo stays deployable as a plain web app without any of this.

## Linux

Releases include a `.AppImage` and a `.deb` (x86_64) alongside the macOS and Windows installers. To build one yourself you need Tauri's usual Linux prerequisites (WebKitGTK 4.1 and a few desktop libraries; see tauri.app/start/prerequisites), then the same `npm run app:build` as everywhere else: `scripts/fetch-uv.mjs` fetches the Linux `uv`, and `tauri.linux.conf.json` sets the bundle formats and a normal (decorated, opaque) window. The AppImage is also the in-app update package on Linux.

To try a change to the build without publishing anything, run the Release workflow from your branch with "Publish" unchecked: it builds every platform and keeps the installers as run artifacts.

## Works offline from the first launch

Release builds carry everything the app needs with no network (`scripts/build-offline-bundle.sh`, run by the Release workflow on each platform, writes it to `vendor/offline/`, bundled as `offline/`):

- a managed Python (python-build-standalone, the builds `uv python install` uses) and a wheelhouse of the backend's locked dependencies. The shell starts the backend with that Python running `launch_backend.py`, which installs the backend's environment into the app-data folder from the wheels on first launch (and after an update changes them), then runs uvicorn. No `uv run`, no downloads.
- the wheels a new project needs: create-dagster, dagster, the dg CLI, dagster-webserver, hatchling, and Eric's component library with its CLI. When the package index can't be reached, the backend points uv at the wheelhouse, so projects can still be created and components added (only extra requirements of a component that aren't bundled need the network). A project created offline is limited to the bundled Python's version until its next online dependency install.
- the catalog: the library wheel ships its own `manifest.json` and every `schema.json`, so it is also the catalog snapshot, matched to the library version a project gets offline. Designer uses it when GitHub is unreachable and says so ("Offline: using bundled catalog from <date>"); the live catalog comes back by itself.

The bundle adds roughly 125 MB of wheels and a ~25 MB (compressed) Python to each installer. The launch test runs the built app's backend with networking blocked and creates a project offline before anything is published. A build without the bundle (a local `npm run app:build`) still works: it starts the backend with `uv run` and downloads what it needs, as before.

## Updates

Release builds check GitHub releases on launch (and via **Dagster Designer ▸ Check for Updates…**) and ask before installing anything. Update packages are signed; the public key is in `tauri.conf.json` (`plugins.updater.pubkey`) and the private key is the `TAURI_SIGNING_PRIVATE_KEY` repo secret (a copy lives outside the repo at `~/.tauri/dagster-designer.key` on the maintainer's machine -- losing it means existing installs can't be updated). `release.yml` publishes `latest.json` alongside each build.

## Opening projects from the OS

- **Open Recent**: the Project menu (macOS menu bar), the Dock icon's right-click menu (macOS), the taskbar jump list (Windows), the tray menu, and the page's own Project menu (all platforms). The list lives in `recent-projects.json` in the app-data folder; the page reports each project it opens (`note_recent_project`).
- **`designer .`**: *Dagster Designer ▸ Install 'designer' Command in PATH…* (macOS) or *Project ▸ Install 'designer' command…* in the page writes a small script to the app-data `bin/` folder and links it as `/usr/local/bin/designer` (macOS, asking for an administrator password if needed, else `~/.local/bin`), `~/.local/bin/designer` (Linux), or adds that folder to the user PATH as `designer.cmd` (Windows).
- **Folder arguments**: `dagster-designer <folder>`, a second launch with a folder (forwarded by the single-instance plugin), a folder dropped on the Dock icon (`Info.plist` declares folders), and `dagster-designer://open?path=<absolute folder>` links all hand the folder to the page, which opens that project or offers to import it.

## Logs

The backend writes `backend.log` (plus the last three runs as `.1`–`.3`) to the app-data folder; **Help ▸ Reveal Logs in Finder** opens it.
