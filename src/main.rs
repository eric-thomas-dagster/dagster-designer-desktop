// Prevents an extra console window from popping up on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cli_install;
#[cfg(target_os = "macos")]
mod dock;
mod editor;
#[cfg(windows)]
mod jumplist;
mod open_path;
mod recent;
mod secrets;

use recent::RecentList;
use secrets::SecretStore;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::UpdaterExt;

/// Windows: a console program (uv, netstat, taskkill, ...) started from this GUI app opens its own console window, and for
/// the backend that window stays up for as long as the app runs. CREATE_NO_WINDOW starts it without one, and everything the
/// backend launches in turn (dg, dagster, git, Claude Code) inherits that, so none of them can open a window either.
/// No-op elsewhere.
#[cfg(target_os = "windows")]
fn no_console(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000)
}
#[cfg(not(target_os = "windows"))]
fn no_console(cmd: &mut Command) -> &mut Command {
    cmd
}

/// One action the current page wants reachable from the menu bar (e.g.
/// Monitors' "Refresh" / "Generate with AI" / "New Monitor" header buttons).
/// `id` is whatever the page wants back in the "menu-action" event; it's
/// namespaced with the page title before reaching the menu so two pages
/// using the same short id (e.g. both calling theirs "refresh") can't
/// collide. Only build_menu (macOS-only, see below) actually reads these
/// fields back out -- on other platforms set_page_menu just discards the
/// whole struct, which is why the fields need allow(dead_code) there.
#[derive(serde::Deserialize, Clone)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct PageAction {
    id: String,
    label: String,
    accelerator: Option<String>,
}

const BACKEND_PORT: u16 = 8000;

/// Holds the child process for the FastAPI backend so we can kill it when
/// the app quits. Without this the `uv run uvicorn` process would keep
/// running as an orphan after the window closes.
struct BackendProcess(Mutex<Option<Child>>);

/// Set once the app is deliberately shutting down (quit or update), so the
/// watchdog doesn't mistake the backend we just killed for a crash.
static QUITTING: AtomicBool = AtomicBool::new(false);
/// While true, closing the window hides it to the tray instead of quitting, so the app keeps watching Dagster+ runs.
static BACKGROUND_MODE: AtomicBool = AtomicBool::new(false);
const TRAY_ID: &str = "main-tray";

/// The current page's menu (see set_page_menu), kept so the menu bar can be rebuilt when the recent list changes without losing it.
#[cfg(target_os = "macos")]
static PAGE_MENU: Mutex<Option<(String, Vec<PageAction>)>> = Mutex::new(None);

/// The recent-projects list (recent.rs), loaded at startup and saved on every change.
struct RecentState(Mutex<RecentList>);

/// Folders the OS asked us to open (command line, Dock, Open Recent) before the page was ready to take them. Once the page has
/// collected them (take_pending_open_paths) later ones go straight to it as "open-project-path" events.
#[derive(Default)]
struct PendingOpen {
    page_ready: bool,
    paths: Vec<String>,
}
struct PendingOpenState(Mutex<PendingOpen>);

const OS: &str = std::env::consts::OS;

/// Shows a native error dialog off the main thread (blocking dialogs deadlock
/// there on macOS) and optionally exits afterwards. Used instead of panic!,
/// which with `panic = "abort"` made the app vanish with no explanation.
fn show_error(app: &AppHandle, title: &str, message: String, exit_after: bool) {
    let app = app.clone();
    let title = title.to_string();
    std::thread::spawn(move || {
        app.dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Error)
            .blocking_show();
        if exit_after {
            app.exit(1);
        }
    });
}

/// Where the backend's source lives. In dev, that's the sibling `backend/`
/// directory in the repo; in a built app, `tauri.conf.json`'s
/// `bundle.resources` copies it into the app bundle's Resources dir instead.
fn backend_dir(app: &tauri::AppHandle) -> PathBuf {
    if cfg!(debug_assertions) {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../backend")
    } else {
        app.path()
            .resource_dir()
            .expect("could not resolve resource dir")
            .join("backend")
    }
}

/// The `uv` binary to run the backend with. In a built app this is the copy
/// bundled by `tauri.conf.json`'s `bundle.resources` (fetched via
/// `scripts/fetch-uv.sh` before packaging) rather than whatever `uv` happens
/// to be on the user's PATH -- or nothing at all. `uv` also manages its own
/// Python installs, downloading one that matches the backend's
/// `requires-python` on first run if needed, so this is the one binary that
/// makes the whole app work without Python *or* uv pre-installed. Dev builds
/// still use PATH, since whoever's building from source already has uv.
fn uv_path(app: &tauri::AppHandle) -> PathBuf {
    if cfg!(debug_assertions) {
        PathBuf::from("uv")
    } else {
        app.path()
            .resource_dir()
            .expect("could not resolve resource dir")
            .join("bin")
            .join("uv")
    }
}

/// How a Release build starts the backend with no network: `offline/` in the resources (scripts/build-offline-bundle.sh)
/// holds a managed Python, a wheelhouse of every dependency, and launch_backend.py, which builds the backend's environment
/// from those wheels on first launch and then runs uvicorn from it. `bundle.json` says where the Python is.
#[derive(Debug, PartialEq)]
struct OfflineLaunch {
    dir: PathBuf,
    python: PathBuf,
    launcher: PathBuf,
}

/// The offline bundle under `resource_dir`, if this build has a usable one (a dev build, or a build made without running
/// build-offline-bundle.sh, has none and starts the backend with `uv run` as before).
fn offline_launch(resource_dir: &std::path::Path) -> Option<OfflineLaunch> {
    let dir = resource_dir.join("offline");
    let info: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("bundle.json")).ok()?).ok()?;
    let python = dir.join(info["python_exe"].as_str()?);
    let launcher = dir.join("launch_backend.py");
    (python.is_file() && launcher.is_file()).then_some(OfflineLaunch { dir, python, launcher })
}

/// Small persisted app preferences, currently just the projects folder.
/// Lives in the (hidden) app-data dir -- it's the *pointer* to where
/// projects live that's fine to keep out of sight, not the projects
/// themselves. Separate from the backend's own data_dir (git clone
/// workspace, etc.), which stays under app-data unconditionally.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Preferences {
    projects_dir: Option<PathBuf>,
}

fn preferences_path(app: &tauri::AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .expect("could not resolve app data dir")
        .join("preferences.json")
}

fn load_preferences(app: &tauri::AppHandle) -> Preferences {
    std::fs::read_to_string(preferences_path(app))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_preferences(app: &tauri::AppHandle, prefs: &Preferences) -> Result<(), String> {
    let path = preferences_path(app);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(prefs).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| e.to_string())
}

/// Where user projects live. Unlike the backend's own internal working data
/// (git clone cache etc, which stays under `app_data_dir`/data unconditionally),
/// this is user-visible and user-choosable via the Settings dialog (see the
/// get/set_projects_dir commands below).
///
/// Defaults under `app_data_dir` (~/Library/Application Support/...) rather
/// than ~/Documents -- Documents is one of the folders macOS gates behind a
/// permission prompt, and that grant is tied to the app binary's code
/// signature. This app is only ad-hoc signed (no stable Developer ID team
/// identity), so every rebuild produces a signature TCC has never seen
/// before and re-prompts, regardless of any grant from a previous build.
/// Real users installing once won't hit that repeatedly, but it makes every
/// rebuild during development re-ask -- avoiding ~/Documents by default
/// sidesteps it entirely. A user who wants projects under Documents (or
/// anywhere else) can still point there via Settings; that grant comes from
/// the folder picker (NSOpenPanel), which isn't tied to code-signing
/// identity and survives rebuilds fine.
fn resolve_projects_dir(app: &tauri::AppHandle) -> PathBuf {
    if let Some(dir) = load_preferences(app).projects_dir {
        return dir;
    }
    // Existing installs from before this default changed already have real
    // projects sitting under the old ~/Documents location with no saved
    // preference pointing at it (they were always just relying on this same
    // fallback) -- keep resolving there for them instead of silently
    // switching to a new, empty folder and making their projects vanish.
    // Only a genuinely fresh install (no preference, nothing under the old
    // default yet) gets the new location.
    if let Some(old_default) = app.path().document_dir().ok().map(|d| d.join("Dagster Designer")) {
        if old_default.is_dir() {
            return old_default;
        }
    }
    // Lowercase to match Python's own default (Path("./projects") in
    // core/config.py) and every project folder that's actually existed on
    // disk so far. macOS/Windows both silently tolerate a case mismatch
    // here (case-insensitive-but-preserving filesystems), which is exactly
    // how this went unnoticed: file access "works" either way, but dg's
    // own internal project-root check does a strict string comparison
    // against this exact value and correctly flags the two as different --
    // "active virtual environment" vs "project virtual environment" --
    // confirmed live via a real PROJECTS_DIR=.../Projects env var next to
    // an on-disk .../projects/ folder. Harmless-looking warning on macOS,
    // but a genuinely broken path on any case-sensitive filesystem (Linux).
    app.path()
        .app_data_dir()
        .expect("could not resolve app data dir")
        .join("projects")
}

/// Kills whatever's already listening on `port`, if anything. Guards
/// against a stale backend surviving from a previous run -- a crash, or
/// (what actually happened during testing) the app bundle on disk getting
/// replaced by a fresh install while an old instance was still running.
/// That old backend's working directory reference goes stale the moment
/// the bundle it pointed into is replaced, but the process itself doesn't
/// die and keeps squatting on the port -- so our own backend fails to
/// bind, and every request silently hits the broken orphan instead,
/// producing confusing "No such file or directory" errors that have
/// nothing to do with whatever the user actually clicked.
#[cfg(not(target_os = "windows"))]
fn kill_stale_backend_on_port(port: u16) {
    let Ok(output) = Command::new("lsof").args(["-ti", &format!(":{port}")]).output() else {
        return;
    };
    let pids = String::from_utf8_lossy(&output.stdout);
    let mut killed_any = false;
    for pid in pids.lines().filter(|l| !l.is_empty()) {
        // Only ever kill what looks like our own backend -- never an
        // unrelated app that happens to be listening on this port.
        let cmd = Command::new("ps")
            .args(["-p", pid, "-o", "command="])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if !(cmd.contains("uvicorn") && cmd.contains("app.main")) {
            eprintln!("Port {port} is held by pid {pid} ({}), not ours -- leaving it alone", cmd.trim());
            continue;
        }
        eprintln!("Killing stale process on port {port}: pid {pid}");
        let _ = Command::new("kill").args(["-9", pid]).status();
        killed_any = true;
    }
    if killed_any {
        // Give the OS a moment to actually release the port before we try
        // to bind it ourselves.
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Windows has no `lsof`. `netstat -ano` is the closest built-in
/// equivalent (available since XP, no PowerShell dependency) -- parse its
/// fixed-width-ish columns for a LISTENING line on our port and grab the
/// last column (PID), then `taskkill /F` it. Same purpose as the Unix
/// version above: without this, an orphaned backend from a previous run
/// (crash, or the app bundle getting rebuilt while an old instance was
/// still running) squats on the port forever, since nothing here ever
/// killed it -- confirmed live: this exact scenario during development.
#[cfg(target_os = "windows")]
fn kill_stale_backend_on_port(port: u16) {
    let Ok(output) = no_console(&mut Command::new("netstat")).args(["-ano"]).output() else {
        return;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let needle = format!(":{port} ");
    let mut killed_any = false;
    for line in text.lines() {
        if line.contains(&needle) && line.contains("LISTENING") {
            let Some(pid) = line.split_whitespace().last() else {
                continue;
            };
            // Only kill python/uv processes (our backend), never an
            // unrelated app that happens to hold the port.
            let image = no_console(&mut Command::new("tasklist"))
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase())
                .unwrap_or_default();
            if !(image.contains("python") || image.contains("uvicorn") || image.contains("uv.exe")) {
                eprintln!("Port {port} is held by pid {pid} ({}), not ours -- leaving it alone", image.trim());
                continue;
            }
            eprintln!("Killing stale process on port {port}: pid {pid}");
            let _ = no_console(&mut Command::new("taskkill")).args(["/F", "/PID", pid]).status();
            killed_any = true;
        }
    }
    if killed_any {
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Keeps the last few backend logs (backend.log, .1, .2, .3) so the log from
/// a crash survives the next launch instead of being overwritten.
fn rotate_logs(dir: &std::path::Path) {
    for i in (1..=2).rev() {
        let _ = std::fs::rename(dir.join(format!("backend.log.{i}")), dir.join(format!("backend.log.{}", i + 1)));
    }
    let _ = std::fs::rename(dir.join("backend.log"), dir.join("backend.log.1"));
}

fn spawn_backend(app: &tauri::AppHandle) -> Result<Child, String> {
    kill_stale_backend_on_port(BACKEND_PORT);
    if TcpStream::connect(format!("127.0.0.1:{BACKEND_PORT}")).is_ok() {
        return Err(format!(
            "Port {BACKEND_PORT} is already in use by another application, so the Dagster Designer \
             backend can't start. Quit whatever is using it and relaunch."
        ));
    }
    let dir = backend_dir(app);
    let uv = uv_path(app);

    // The backend defaults to ./data and ./projects relative to its CWD,
    // which is `dir` above -- fine in a stable dev checkout, but in a
    // packaged app `dir` is inside Resources/, which `tauri build`
    // regenerates from scratch on every rebuild, silently deleting
    // everything there. data_dir (backend-internal working state) goes
    // under Tauri's app-data dir, which survives rebuilds, reinstalls, and
    // app updates; projects_dir is user-visible and user-configurable (see
    // resolve_projects_dir). pydantic-settings picks up DATA_DIR /
    // PROJECTS_DIR automatically (env vars map to Settings field names) --
    // no backend code change needed.
    let app_data_dir = app
        .path()
        .app_data_dir()
        .expect("could not resolve app data dir");
    std::fs::create_dir_all(&app_data_dir)
        .map_err(|e| format!("could not create app data dir {app_data_dir:?}: {e}"))?;
    let projects_dir = resolve_projects_dir(app);
    std::fs::create_dir_all(&projects_dir)
        .map_err(|e| format!("could not create projects dir {projects_dir:?}: {e}"))?;

    // stdout/stderr MUST go somewhere that never blocks. `Stdio::piped()`
    // gives the child an OS pipe with a small (~64KB on macOS) kernel
    // buffer; since nothing here ever reads from it, the backend's own
    // print()s (this codebase has plenty, including full CLI install
    // output) eventually fill that buffer and the next write() blocks --
    // freezing the entire single-process backend, silently hanging every
    // subsequent HTTP request with no error anywhere. A log file has no
    // such limit, so redirect to one instead.
    rotate_logs(&app_data_dir);
    let log_path = app_data_dir.join("backend.log");
    let stdout_log = std::fs::File::create(&log_path)
        .map_err(|e| format!("could not create backend log at {log_path:?}: {e}"))?;
    let stderr_log = stdout_log
        .try_clone()
        .map_err(|e| format!("could not clone backend log handle: {e}"))?;

    // API keys live in the OS keychain: move any that an older version left in the plain-text .env, then hand the backend its
    // keys through its environment (it loads .env without overriding, so these win). If the keychain isn't usable here the
    // keys simply stay in .env, as before.
    let keychain = secrets::KeychainStore;
    let moved = secrets::migrate_env_file(&app_data_dir.join("data").join(".env"), &keychain);
    if !moved.is_empty() {
        eprintln!("Moved {} API key(s) from the .env file into the keychain: {}", moved.len(), moved.join(", "));
    }

    let port = BACKEND_PORT.to_string();
    let uvicorn_args = ["app.main:app", "--host", "127.0.0.1", "--port", port.as_str()];
    let offline = if cfg!(debug_assertions) {
        None
    } else {
        app.path().resource_dir().ok().and_then(|r| offline_launch(&r))
    };
    let mut backend = match &offline {
        // Nothing to download: the bundled Python runs launch_backend.py, which installs the backend's environment from the
        // bundled wheels the first time (into app data, which survives updates) and then starts uvicorn from it.
        Some(b) => {
            let mut c = Command::new(&b.python);
            c.arg(&b.launcher)
                .arg("--uv")
                .arg(&uv)
                .arg("--venv")
                .arg(app_data_dir.join("backend-env"))
                .arg("--")
                .args(uvicorn_args)
                .env("DESIGNER_OFFLINE_BUNDLE", &b.dir);
            c
        }
        // `uv run` fetches Python and the dependencies itself (dev builds, or a build without the bundle).
        None => {
            let mut c = Command::new(&uv);
            c.arg("run").arg("uvicorn").args(uvicorn_args);
            c
        }
    };
    backend
        .current_dir(&dir)
        .env("DATA_DIR", app_data_dir.join("data"))
        .env("PROJECTS_DIR", &projects_dir)
        // So that it can say when a newer Designer is out, and when a project was last saved with one.
        .env("DESIGNER_VERSION", app.package_info().version.to_string())
        // Windows defaults text I/O to the system code page (cp1252
        // observed) rather than UTF-8 -- this codebase writes plenty of
        // emoji into generated files (definitions.py comments, etc.), not
        // just stdout (see main.py's own stdout/stderr reconfigure, which
        // only covers printing, not arbitrary open()/write() calls
        // elsewhere). PYTHONUTF8 forces UTF-8 as the default everywhere in
        // this process, closing the whole class of bug instead of hunting
        // down each open() call individually. No-op on macOS/Linux, which
        // are already UTF-8.
        .env("PYTHONUTF8", "1");
    for (name, value) in secrets::env_for_backend(&keychain) {
        backend.env(name, value);
    }
    backend
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log));
    no_console(&mut backend);
    backend
        .spawn()
        .map_err(|e| match &offline {
            Some(b) => format!(
                "failed to start the Dagster Designer backend with the bundled Python {:?} in {:?}: {e}",
                b.python, dir
            ),
            None => format!(
                "failed to start the Dagster Designer backend via `{:?} run` in {:?}: {e}\n\
                 In a dev build, make sure `uv` is installed and on PATH (https://docs.astral.sh/uv/).",
                uv, dir
            ),
        })
}

/// Restarts the backend if it dies mid-session. Gives up (with a dialog
/// pointing at the log) after 3 crashes within a minute, so a backend that
/// can never start doesn't loop forever.
fn watch_backend(app: AppHandle) {
    std::thread::spawn(move || {
        let mut crashes: Vec<Instant> = Vec::new();
        loop {
            std::thread::sleep(Duration::from_secs(3));
            if QUITTING.load(Ordering::SeqCst) {
                return;
            }
            let died = {
                let state: State<BackendProcess> = app.state();
                let mut guard = state.0.lock().unwrap();
                match guard.as_mut().map(|c| c.try_wait()) {
                    Some(Ok(Some(status))) => {
                        eprintln!("backend exited unexpectedly: {status}");
                        guard.take();
                        true
                    }
                    _ => false,
                }
            };
            if !died {
                continue;
            }
            crashes.retain(|t| t.elapsed() < Duration::from_secs(60));
            crashes.push(Instant::now());
            if crashes.len() > 3 {
                let _ = app.emit("backend-crashed", ());
                show_error(
                    &app,
                    "Dagster Designer backend stopped",
                    "The backend keeps crashing. Use Help ▸ Reveal Logs to see backend.log, then relaunch.".into(),
                    false,
                );
                return;
            }
            let _ = app.emit("backend-restarting", ());
            match spawn_backend(&app) {
                Ok(child) => {
                    let state: State<BackendProcess> = app.state();
                    *state.0.lock().unwrap() = Some(child);
                    wait_for_backend(BACKEND_PORT);
                    let _ = app.emit("backend-ready", ());
                }
                Err(e) => {
                    show_error(&app, "Dagster Designer backend stopped", e, false);
                    return;
                }
            }
        }
    });
}

/// Blocks (briefly, off the main thread via setup being sync-but-early) until
/// the backend is accepting connections, so the window doesn't flash a
/// connection-refused error while `uv` is still resolving/starting uvicorn.
/// Generous timeout because on a brand new install, `uv` may need to
/// download a Python build plus dagster and friends from PyPI before
/// uvicorn even starts -- a plain PATH `uv` with an already-warm cache
/// would normally be ready in a couple of seconds.
fn wait_for_backend(port: u16) {
    let addr = format!("127.0.0.1:{port}");
    for _ in 0..600 {
        if TcpStream::connect(&addr).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    eprintln!("warning: backend did not become ready on {addr} within 5m; continuing anyway");
}

/// Asks the backend to stop every `dg dev` it may have spawned for any
/// project (see /dagster-ui/stop-all) before we kill the backend itself.
/// The backend starts those with start_new_session=True so they survive
/// the backend process dying -- confirmed live via `ps aux` showing dozens
/// of `dg dev` processes for the same projects accumulated across many past
/// sessions, since nothing ever told them to stop. Best-effort: a short
/// curl timeout so a hung/unresponsive backend never delays quit, and `-s`
/// so a missing/old backend binary without this route doesn't print
/// anything. Shells out rather than adding an HTTP client crate, matching
/// how this file already shells out to lsof/netstat/taskkill elsewhere.
fn stop_all_dev_servers() {
    let url = format!("http://127.0.0.1:{BACKEND_PORT}/api/v1/dagster-ui/stop-all");
    let _ = no_console(&mut Command::new("curl"))
        .args(["-s", "-m", "3", "-X", "POST", &url])
        .output();
}

/// Kills the backend child process, if any. Shared by every quit path
/// (red-button close, Cmd+Q, Dock > Quit) so none of them can leave an
/// orphaned `uv run uvicorn` process behind.
///
/// `child.kill()` alone only signals the tracked `uv run uvicorn` process --
/// `uv run` execs a real child `uvicorn` subprocess rather than replacing
/// itself, so SIGKILLing just the `uv` PID leaves that grandchild orphaned
/// and still bound to the port (confirmed live: it survives every quit).
/// Falling back to the same lsof-by-port kill already used to clean up a
/// previous run's stale backend on startup catches it regardless of process
/// tree depth.
fn kill_backend(app: &AppHandle) {
    // Must happen while the backend is still alive to answer the request --
    // after child.kill() there's nothing left to ask.
    stop_all_dev_servers();

    let state: State<BackendProcess> = app.state();
    let taken = state.0.lock().unwrap().take();
    if let Some(mut child) = taken {
        let _ = child.kill();
    }
    kill_stale_backend_on_port(BACKEND_PORT);
}

/// A standard macOS menu bar (app / Edit / Window). Without this, the app
/// menu bar is effectively empty, which is also why copy/paste/undo/select-all
/// don't work in text fields by default: macOS dispatches those as menu
/// commands (`copy:`, `paste:`, ...) down the responder chain, and WKWebView
/// only receives them when a matching Edit-menu item exists to send them.
/// macOS-only (see call sites) -- gated here too so a non-macOS build
/// doesn't warn about this being unused dead code.
#[cfg(target_os = "macos")]
fn build_menu(
    app: &AppHandle,
    page: Option<(&str, &[PageAction])>,
) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    let quit = MenuItemBuilder::with_id("quit", "Quit Dagster Designer")
        .accelerator("CmdOrCtrl+Q")
        .build(app)?;
    // This is the app-menu's conventional ⌘, slot -- since macOS Ventura,
    // AppKit displays it as "Settings…" no matter what label we pass here
    // (the OS pushed its System Preferences -> System Settings rename onto
    // every app's menu bar for this specific item), so there's no way to
    // make this native menu item actually say "Preferences" anymore. Wire
    // it to the real Settings dialog (API keys, projects folder, GitHub)
    // to match what it will visibly say; the newer, lighter-weight
    // Preferences (appearance, group-by-location, ...) only has its own
    // nav-rail icon (see App.tsx), which isn't subject to this OS quirk.
    let settings = MenuItemBuilder::with_id("app:settings", "Settings…")
        .accelerator("CmdOrCtrl+,")
        .build(app)?;

    let check_updates = MenuItemBuilder::with_id("native:update", "Check for Updates…").build(app)?;
    let install_cli_item = MenuItemBuilder::with_id("native:install-cli", "Install 'designer' Command in PATH…").build(app)?;
    let reveal_logs_item = MenuItemBuilder::with_id("native:logs", "Reveal Logs in Finder").build(app)?;

    // The app's own About (version, links, who made it) lives in Settings; the system's stock panel has none of that.
    let about_item = MenuItemBuilder::with_id("help:about", "About Dagster Designer").build(app)?;
    let shortcuts_item = MenuItemBuilder::with_id("help:shortcuts", "Keyboard Shortcuts")
        .accelerator("CmdOrCtrl+/")
        .build(app)?;
    let whats_new_item = MenuItemBuilder::with_id("help:whats-new", "What's New").build(app)?;
    let release_notes_item = MenuItemBuilder::with_id("help:release-notes", "Release Notes").build(app)?;
    let docs_item = MenuItemBuilder::with_id("help:docs", "Documentation").build(app)?;
    let feedback_item = MenuItemBuilder::with_id("help:feedback", "Send Feedback…").build(app)?;

    let app_menu = SubmenuBuilder::new(app, "Dagster Designer")
        .item(&about_item)
        .item(&check_updates)
        .separator()
        .item(&settings)
        .item(&install_cli_item)
        .separator()
        .item(&PredefinedMenuItem::services(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::hide(app, None)?)
        .item(&PredefinedMenuItem::hide_others(app, None)?)
        .item(&PredefinedMenuItem::show_all(app, None)?)
        .separator()
        .item(&quit)
        .build()?;

    let edit_menu = SubmenuBuilder::new(app, "Edit")
        .item(&PredefinedMenuItem::undo(app, None)?)
        .item(&PredefinedMenuItem::redo(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::cut(app, None)?)
        .item(&PredefinedMenuItem::copy(app, None)?)
        .item(&PredefinedMenuItem::paste(app, None)?)
        .item(&PredefinedMenuItem::select_all(app, None)?)
        .build()?;

    // The app's sidebar, from the top, with the names it shows: Cmd+1..9 for the first nine (the same list as
    // TAB_SHORTCUT_ORDER in the app's lib/shortcuts.ts, so change both together), then the rest without one. The last
    // three sit behind the sidebar's Advanced switch, which the app turns on when one is picked. The frontend (App.tsx)
    // switches the page, and ignores one the open project doesn't have, such as "view:code" for Dagster+ projects.
    let view_items: [(&str, &str, Option<&str>); 15] = [
        ("home", "Insights", Some("CmdOrCtrl+1")),
        ("assets", "Map", Some("CmdOrCtrl+2")),
        ("catalog", "Catalog", Some("CmdOrCtrl+3")),
        ("templates", "Templates", Some("CmdOrCtrl+4")),
        ("ingestions", "Ingestions", Some("CmdOrCtrl+5")),
        ("resources", "Connections", Some("CmdOrCtrl+6")),
        ("agents", "Agents", Some("CmdOrCtrl+7")),
        ("activate", "Activate", Some("CmdOrCtrl+8")),
        // "&&" shows as one "&": a single one marks a shortcut letter and is dropped.
        ("primitives", "Schedules && triggers", Some("CmdOrCtrl+9")),
        ("monitors", "Monitors", None),
        ("alerts", "Alerts", None),
        ("runs", "Runs", None),
        ("dbt", "dbt", None),
        ("library", "Library", None),
        ("code", "Code", None),
    ];
    let mut view_menu_builder = SubmenuBuilder::new(app, "View");
    for (id, label, accel) in view_items {
        let mut item_builder = MenuItemBuilder::with_id(format!("view:{id}"), label);
        if let Some(accel) = accel {
            item_builder = item_builder.accelerator(accel);
        }
        view_menu_builder = view_menu_builder.item(&item_builder.build(app)?);
    }
    let view_menu = view_menu_builder.build()?;

    // Mirrors the "Project" dropdown in the app's own header (New/Import/
    // Open/Save) so those actions are reachable the way a Mac user expects
    // -- from the menu bar, with real accelerators -- not just from a
    // button inside the web content. Clicking these just emits a
    // "menu-action" event (see on_menu_event below); the frontend owns the
    // actual dialogs and behavior, same as when it's clicked in-page.
    let new_project = MenuItemBuilder::with_id("project:new", "New Project…")
        .accelerator("CmdOrCtrl+N")
        .build(app)?;
    let open_project = MenuItemBuilder::with_id("project:open", "Open Project…")
        .accelerator("CmdOrCtrl+O")
        .build(app)?;
    let import_project = MenuItemBuilder::with_id("project:import", "Import Project…").build(app)?;
    let import_dbt_cloud =
        MenuItemBuilder::with_id("project:import-dbt-cloud", "Import from dbt Cloud…").build(app)?;
    // Another orchestration or ETL tool (Airflow, ADF, SSIS, Control-M, ...): the page runs that tool's migration skill.
    let import_from_tool =
        MenuItemBuilder::with_id("project:import-from", "Import from…").build(app)?;
    let open_dagster_plus =
        MenuItemBuilder::with_id("project:open-dagster-plus", "Open Dagster+ Project…").build(app)?;
    let save_project = MenuItemBuilder::with_id("project:save", "Save")
        .accelerator("CmdOrCtrl+S")
        .build(app)?;

    let open_recent = recent_submenu(app)?;
    let project_menu = SubmenuBuilder::new(app, "Project")
        .item(&new_project)
        .item(&open_project)
        .item(&open_recent)
        .separator()
        .item(&import_project)
        .item(&import_dbt_cloud)
        .item(&import_from_tool)
        .item(&open_dagster_plus)
        .separator()
        .item(&save_project)
        .build()?;

    // Mirrors the in-page "Actions" dropdown. The one thing left out is its
    // "Launch Job" submenu of the project's specific jobs -- that list is
    // dynamic (fetched per-project) and rebuilding a native submenu on every
    // project switch is more machinery than this is worth right now, so
    // "Launch Job…" here just opens the same Launchpad in job mode and lets
    // the user pick from there.
    let materialize_all = MenuItemBuilder::with_id("actions:materialize-all", "Materialize All Assets").build(app)?;
    let open_launchpad = MenuItemBuilder::with_id("actions:open-launchpad", "Open Launchpad").build(app)?;
    let launch_job = MenuItemBuilder::with_id("actions:launch-job", "Launch Job…").build(app)?;
    let regenerate_lineage = MenuItemBuilder::with_id("actions:regenerate-lineage", "Regenerate Lineage").build(app)?;
    let discover_components = MenuItemBuilder::with_id("actions:discover-components", "Discover Components").build(app)?;
    let validate_project = MenuItemBuilder::with_id("actions:validate", "Validate Project").build(app)?;
    let generate_dockerfile = MenuItemBuilder::with_id("actions:dockerfile", "Generate Dockerfile").build(app)?;
    let generate_github_actions = MenuItemBuilder::with_id("actions:github-actions", "Generate GitHub Actions").build(app)?;
    let preview_code = MenuItemBuilder::with_id("actions:preview-code", "Preview Code").build(app)?;
    let export_project = MenuItemBuilder::with_id("actions:export", "Export Project…").build(app)?;

    let actions_menu = SubmenuBuilder::new(app, "Actions")
        .item(&materialize_all)
        .item(&open_launchpad)
        .item(&launch_job)
        .separator()
        .item(&regenerate_lineage)
        .item(&discover_components)
        .item(&validate_project)
        .separator()
        .item(&generate_dockerfile)
        .item(&generate_github_actions)
        .separator()
        .item(&preview_code)
        .item(&export_project)
        .build()?;

    let window_menu = SubmenuBuilder::new(app, "Window")
        .item(&PredefinedMenuItem::minimize(app, None)?)
        .item(&PredefinedMenuItem::maximize(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::close_window(app, None)?)
        .build()?;

    let help_menu = SubmenuBuilder::new(app, "Help")
        .item(&shortcuts_item)
        .item(&whats_new_item)
        .item(&release_notes_item)
        .item(&docs_item)
        .separator()
        .item(&feedback_item)
        .item(&reveal_logs_item)
        .build()?;

    let mut builder = MenuBuilder::new(app)
        .item(&app_menu)
        .item(&edit_menu)
        .item(&view_menu)
        .item(&project_menu)
        .item(&actions_menu);

    // The currently-active page's own header actions (Monitors' "Refresh" /
    // "Generate with AI" / "New Monitor", and similar per page), published
    // via the set_page_menu command below. Sits between the project-wide
    // Actions menu and Window so it reads as "this page's actions".
    if let Some((title, actions)) = page {
        if !actions.is_empty() {
            let mut submenu_builder = SubmenuBuilder::new(app, title);
            for action in actions {
                let id = format!("page:{title}:{}", action.id);
                let mut item_builder = MenuItemBuilder::with_id(id, &action.label);
                if let Some(accel) = &action.accelerator {
                    item_builder = item_builder.accelerator(accel);
                }
                submenu_builder = submenu_builder.item(&item_builder.build(app)?);
            }
            let page_menu = submenu_builder.build()?;
            builder = builder.item(&page_menu);
        }
    }

    builder.item(&window_menu).item(&help_menu).build()
}

/// Menu ids for the recent projects: "recent:<index>" into the list, and "recent:clear".
const RECENT_CLEAR_ID: &str = "recent:clear";

fn recent_item_id(index: usize) -> String {
    format!("recent:{index}")
}

fn recent_index_from_id(id: &str) -> Option<usize> {
    id.strip_prefix("recent:")?.parse().ok()
}

fn recent_snapshot(app: &AppHandle) -> Vec<recent::RecentProject> {
    app.state::<RecentState>().0.lock().unwrap().projects.clone()
}

/// File ▸ Open Recent (in the Project menu, this app's File menu): the projects, then Clear Recent.
#[cfg(target_os = "macos")]
fn recent_submenu(app: &AppHandle) -> tauri::Result<tauri::menu::Submenu<tauri::Wry>> {
    let projects = recent_snapshot(app);
    let mut builder = SubmenuBuilder::new(app, "Open Recent");
    if projects.is_empty() {
        builder = builder.item(&MenuItemBuilder::with_id("recent:none", "No Recent Projects").enabled(false).build(app)?);
    } else {
        for (i, label) in recent::menu_labels(OS, &projects).into_iter().enumerate() {
            builder = builder.item(&MenuItemBuilder::with_id(recent_item_id(i), label).build(app)?);
        }
        builder = builder.separator().item(&MenuItemBuilder::with_id(RECENT_CLEAR_ID, "Clear Recent").build(app)?);
    }
    builder.build()
}

/// The tray icon's menu: open the window, the recent projects, quit.
fn tray_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    let projects = recent_snapshot(app);
    let mut builder = MenuBuilder::new(app)
        .item(&MenuItemBuilder::with_id("tray-open", "Open Dagster Designer").build(app)?)
        .separator();
    if !projects.is_empty() {
        for (i, label) in recent::menu_labels(OS, &projects).into_iter().enumerate() {
            builder = builder.item(&MenuItemBuilder::with_id(recent_item_id(i), label).build(app)?);
        }
        builder = builder
            .item(&MenuItemBuilder::with_id(RECENT_CLEAR_ID, "Clear Recent").build(app)?)
            .separator();
    }
    builder.item(&MenuItemBuilder::with_id("tray-quit", "Quit").build(app)?).build()
}

/// Brings every place that shows the recent list up to date: the menu bar and Dock menu (macOS), the jump list (Windows), and
/// the tray menu.
fn refresh_recent_menus(app: &AppHandle) {
    let projects = recent_snapshot(app);
    #[cfg(target_os = "macos")]
    {
        let labels = recent::menu_labels(OS, &projects);
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let page = PAGE_MENU.lock().unwrap().clone();
            let page_ref = page.as_ref().map(|(t, a)| (t.as_str(), a.as_slice()));
            match build_menu(&handle, page_ref) {
                Ok(menu) => {
                    let _ = handle.set_menu(menu);
                }
                Err(e) => eprintln!("menu rebuild failed: {e}"),
            }
            dock::set_items(&labels);
        });
    }
    #[cfg(windows)]
    jumplist::update(projects.clone());
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = &projects;
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        match tray_menu(app) {
            Ok(menu) => {
                let _ = tray.set_menu(Some(menu));
            }
            Err(e) => eprintln!("tray menu rebuild failed: {e}"),
        }
    }
}

fn recent_file(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().expect("could not resolve app data dir").join("recent-projects.json")
}

fn change_recent(app: &AppHandle, change: impl FnOnce(&mut RecentList)) {
    {
        let state = app.state::<RecentState>();
        let mut list = state.0.lock().unwrap();
        change(&mut list);
        if let Err(e) = list.save(&recent_file(app)) {
            eprintln!("couldn't save the recent projects list: {e}");
        }
    }
    refresh_recent_menus(app);
}

/// Opens a project folder the OS handed us: brings the window forward and gives the folder to the page, which finds (or offers
/// to import) the project. A folder that no longer exists is dropped from the recent list with a note instead.
fn request_open(app: &AppHandle, folder: PathBuf) {
    show_main_window(app);
    let path = folder.to_string_lossy().into_owned();
    if !folder.is_dir() {
        change_recent(app, |list| list.remove(OS, &path));
        let app = app.clone();
        std::thread::spawn(move || {
            app.dialog()
                .message(format!("{path} doesn't exist anymore (or isn't a folder), so there's nothing to open."))
                .title("Folder not found")
                .kind(MessageDialogKind::Warning)
                .blocking_show();
        });
        return;
    }
    let state = app.state::<PendingOpenState>();
    let mut pending = state.0.lock().unwrap();
    if pending.page_ready {
        let _ = app.emit("open-project-path", path);
    } else {
        pending.paths.push(path);
    }
}

fn open_folder_args(app: &AppHandle, args: &[String], cwd: &Path) {
    for folder in open_path::folder_args(args, cwd) {
        request_open(app, folder);
    }
}

/// Called by the page once it can open projects: hands over any folders that arrived before that, and from now on they come as
/// "open-project-path" events.
#[tauri::command]
fn take_pending_open_paths(state: State<PendingOpenState>) -> Vec<String> {
    let mut pending = state.0.lock().unwrap();
    pending.page_ready = true;
    std::mem::take(&mut pending.paths)
}

/// The page opened a project that lives in `path`: put it at the top of Open Recent.
#[tauri::command]
fn note_recent_project(app: AppHandle, path: String, name: String) {
    change_recent(&app, |list| list.add(OS, &path, &name));
}

#[tauri::command]
fn get_recent_projects(app: AppHandle) -> Vec<recent::RecentProject> {
    recent_snapshot(&app)
}

#[tauri::command]
fn clear_recent_projects(app: AppHandle) {
    change_recent(&app, RecentList::clear);
}

/// Open Recent from the page's own menu (Windows and Linux have no menu bar): same path as the native menu.
#[tauri::command]
fn open_recent_project(app: AppHandle, path: String) {
    request_open(&app, PathBuf::from(path));
}

fn on_recent_picked(app: &AppHandle, index: usize) {
    if let Some(p) = recent_snapshot(app).get(index) {
        request_open(app, PathBuf::from(&p.path));
    }
}

/// Install 'designer' Command in PATH: asks first, then installs (see cli_install.rs) and says how to use it. Blocking dialogs,
/// so it runs on its own thread.
#[tauri::command]
fn install_cli_command(app: AppHandle) {
    std::thread::spawn(move || {
        if let Err(e) = install_cli_blocking(&app) {
            app.dialog().message(e).title("Couldn't install the 'designer' command").kind(MessageDialogKind::Error).blocking_show();
        }
    });
}

fn ask(app: &AppHandle, title: &str, message: String, ok: &str) -> bool {
    app.dialog()
        .message(message)
        .title(title)
        .buttons(MessageDialogButtons::OkCancelCustom(ok.into(), "Cancel".into()))
        .blocking_show()
}

fn tell(app: &AppHandle, title: &str, message: String) {
    app.dialog().message(message).title(title).kind(MessageDialogKind::Info).blocking_show();
}

fn install_cli_blocking(app: &AppHandle) -> Result<(), String> {
    let bin_dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("bin");
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let title = "Install the 'designer' command";
    let done_title = "The 'designer' command is installed";

    #[cfg(target_os = "macos")]
    {
        let bundle = cli_install::mac_bundle_of(&exe)
            .ok_or("The command can only be installed from the installed app, not a development build.")?;
        let link = Path::new("/usr/local/bin").join(cli_install::COMMAND);
        if !ask(
            app,
            title,
            format!(
                "This lets you type `designer .` in Terminal to open the current folder in Dagster Designer.\n\n\
                 It saves a small script in {} and links it as {}. If that folder needs administrator rights, macOS asks for your password.",
                bin_dir.display(),
                link.display()
            ),
            "Install",
        ) {
            return Ok(());
        }
        let script = bin_dir.join(cli_install::COMMAND);
        cli_install::write_script(&script, &cli_install::mac_script(&bundle))?;
        match cli_install::symlink(&script, &link) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(e.to_string()),
            Err(_) => {
                let as_admin = Command::new("osascript")
                    .args(["-e", &cli_install::mac_admin_link_script(&script, &link)])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !as_admin {
                    // No password (or no admin account): fall back to a folder the user owns.
                    let home = app.path().home_dir().map_err(|e| e.to_string())?;
                    let local_bin = home.join(".local").join("bin");
                    std::fs::create_dir_all(&local_bin).map_err(|e| e.to_string())?;
                    let link = local_bin.join(cli_install::COMMAND);
                    cli_install::symlink(&script, &link).map_err(|e| e.to_string())?;
                    tell(
                        app,
                        done_title,
                        format!(
                            "Linked it as {} instead of /usr/local/bin.\n\nIf Terminal says `designer: command not found`, add this line to ~/.zshrc and open a new window:\n\nexport PATH=\"$HOME/.local/bin:$PATH\"",
                            link.display()
                        ),
                    );
                    return Ok(());
                }
            }
        }
        tell(app, done_title, "Open a new Terminal window and type `designer .` in a project folder to open it here.".into());
    }

    #[cfg(target_os = "linux")]
    {
        // An AppImage runs from a temporary mount; $APPIMAGE is the file itself, which is what the command must start.
        let program = std::env::var_os("APPIMAGE").map(PathBuf::from).unwrap_or(exe);
        let home = app.path().home_dir().map_err(|e| e.to_string())?;
        let local_bin = home.join(".local").join("bin");
        let link = local_bin.join(cli_install::COMMAND);
        if !ask(
            app,
            title,
            format!(
                "This lets you type `designer .` in a terminal to open the current folder in Dagster Designer.\n\n\
                 It saves a small script in {} and links it as {}.",
                bin_dir.display(),
                link.display()
            ),
            "Install",
        ) {
            return Ok(());
        }
        let script = bin_dir.join(cli_install::COMMAND);
        cli_install::write_script(&script, &cli_install::linux_script(&program))?;
        std::fs::create_dir_all(&local_bin).map_err(|e| e.to_string())?;
        cli_install::symlink(&script, &link).map_err(|e| e.to_string())?;
        let on_path = std::env::var("PATH").map(|p| cli_install::on_posix_path(&p, &local_bin)).unwrap_or(false);
        let hint = if on_path {
            String::new()
        } else {
            "\n\n~/.local/bin doesn't look like it's on your PATH. Add this line to ~/.bashrc (or your shell's startup file) and open a new terminal:\n\nexport PATH=\"$HOME/.local/bin:$PATH\"".into()
        };
        tell(app, done_title, format!("Open a new terminal and type `designer .` in a project folder to open it here.{hint}"));
    }

    #[cfg(windows)]
    {
        if !ask(
            app,
            title,
            format!(
                "This lets you type `designer .` in a terminal to open the current folder in Dagster Designer.\n\n\
                 It saves a small designer.cmd in {} and adds that folder to your user PATH.",
                bin_dir.display()
            ),
            "Install",
        ) {
            return Ok(());
        }
        cli_install::write_script(&bin_dir.join(format!("{}.cmd", cli_install::COMMAND)), &cli_install::windows_script(&exe))?;
        cli_install::add_to_user_path(&bin_dir)?;
        tell(app, done_title, "Open a new terminal window (ones already open keep the old PATH) and type `designer .` in a project folder to open it here.".into());
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (bin_dir, exe, title, done_title);
        return Err("Not supported on this platform.".into());
    }

    #[allow(unreachable_code)]
    Ok(())
}

/// Asks the frontend whether it's OK to quit, instead of exiting outright.
/// Shared by every quit path (red-button close, Cmd+Q, Dock > Quit) so none
/// of them can blow away unsaved Code Editor / Env Vars edits with no
/// warning -- see the `quit-requested` listener in App.tsx, which confirms
/// with the user when needed and then calls back into `confirm_quit`.
fn request_quit(app: &AppHandle) {
    // The confirm dialog lives in the window, so a window hidden in the tray has to come back first.
    show_main_window(app);
    let _ = app.emit("quit-requested", ());
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// What the window's close button does: hide to the tray while background mode is on, otherwise start the normal quit flow.
#[derive(Debug, PartialEq)]
enum CloseAction {
    HideToTray,
    AskToQuit,
}

fn close_action(background_mode: bool) -> CloseAction {
    if background_mode { CloseAction::HideToTray } else { CloseAction::AskToQuit }
}

/// Turns the tray icon (and with it close-to-tray) on or off. The frontend decides when: it is for people watching Dagster+
/// runs. Open-source projects only run while the window is open, so there is nothing to keep alive for them.
#[tauri::command]
fn set_background_mode(app: AppHandle, enabled: bool) -> Result<(), String> {
    BACKGROUND_MODE.store(enabled, Ordering::SeqCst);
    if !enabled {
        app.remove_tray_by_id(TRAY_ID);
        return Ok(());
    }
    if app.tray_by_id(TRAY_ID).is_some() {
        return Ok(());
    }
    let menu = tray_menu(&app).map_err(|e| e.to_string())?;
    let mut builder = tauri::tray::TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Dagster Designer: watching your Dagster+ runs")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray-open" => show_main_window(app),
            "tray-quit" => request_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Left,
                button_state: tauri::tray::MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(&app).map_err(|e| e.to_string())?;
    Ok(())
}

/// The frontend's go-ahead to actually quit (see `request_quit`), invoked
/// either immediately (nothing unsaved) or after the user confirms losing
/// unsaved edits.
#[tauri::command]
fn confirm_quit(app: AppHandle) {
    QUITTING.store(true, Ordering::SeqCst);
    kill_backend(&app);
    app.exit(0);
}

#[tauri::command]
fn set_page_menu(app: AppHandle, title: Option<String>, actions: Vec<PageAction>) -> Result<(), String> {
    // This whole native menu bar is a macOS-only convention (see build_menu)
    // -- every item mirrors an in-app button/dropdown, a native OS window
    // control already in the Windows title bar, or copy/paste (which
    // Chromium/WebView2 already handles natively without one, unlike
    // WKWebView). A traditional File/Edit/View dropdown menu bar is also
    // exactly the visual signature that reads as a dated Windows app in
    // 2026 rather than a modern one, so skip it there instead of forcing
    // a Mac-native UI pattern onto a platform it doesn't fit.
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, title, actions);
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        *PAGE_MENU.lock().unwrap() = title.clone().map(|t| (t, actions.clone()));
        let page = title.as_deref().map(|t| (t, actions.as_slice()));
        let menu = build_menu(&app, page).map_err(|e| e.to_string())?;
        app.set_menu(menu).map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Whether the OS keychain works on this machine (it may not, e.g. a Linux desktop without a secret service).
#[tauri::command]
fn secrets_available() -> bool {
    secrets::keychain_works(&secrets::KeychainStore)
}

/// Store an API key in the keychain. The webview can write and delete keys but never read one back, and only the names on
/// the allowlist are accepted.
#[tauri::command]
fn secret_set(name: String, value: String) -> Result<(), String> {
    if !secrets::is_secret_name(&name) {
        return Err(format!("{name} is not a secret Dagster Designer stores"));
    }
    secrets::KeychainStore.set_checked(&name, &value)
}

#[tauri::command]
fn secret_delete(name: String) -> Result<(), String> {
    if !secrets::is_secret_name(&name) {
        return Err(format!("{name} is not a secret Dagster Designer stores"));
    }
    secrets::KeychainStore.delete(&name)
}

/// Open a project folder in VS Code or Cursor ("code" / "cursor").
#[tauri::command]
fn open_in_editor(editor: String, path: String) -> Result<(), String> {
    editor::open_in_editor(&editor, &path)
}

/// Current projects folder, for the Settings dialog to display.
#[tauri::command]
fn get_projects_dir(app: AppHandle) -> String {
    resolve_projects_dir(&app).to_string_lossy().into_owned()
}

/// Changes where new projects are created and restarts the backend pointed
/// at the new folder, so it takes effect immediately without a full app
/// restart. Existing projects are NOT moved -- they simply stop showing up
/// (the files are untouched; moving the folder yourself would work, except
/// each project's own .venv embeds absolute paths and wouldn't survive the
/// move without being recreated, so we don't attempt that automatically).
#[tauri::command]
fn set_projects_dir(app: AppHandle, path: String) -> Result<(), String> {
    let new_dir = PathBuf::from(path);
    std::fs::create_dir_all(&new_dir).map_err(|e| format!("could not create {new_dir:?}: {e}"))?;

    save_preferences(&app, &Preferences { projects_dir: Some(new_dir) })?;

    kill_backend(&app);
    let child = spawn_backend(&app)?;
    let state: State<BackendProcess> = app.state();
    *state.0.lock().unwrap() = Some(child);
    wait_for_backend(BACKEND_PORT);
    Ok(())
}

/// Opens the folder holding backend.log in Finder / Explorer.
#[tauri::command]
fn reveal_logs(app: AppHandle) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let log = dir.join("backend.log");
    let target = if log.exists() { log } else { dir };
    tauri_plugin_opener::reveal_item_in_dir(target).map_err(|e| e.to_string())
}

/// Checks GitHub releases for a newer build and, if there is one, asks
/// before doing anything. `interactive` (menu click) also reports "up to
/// date" / errors; the silent startup check stays quiet unless an update
/// exists.
async fn run_update_check(app: AppHandle, interactive: bool) {
    let tell = |title: &str, msg: String, kind: MessageDialogKind| {
        if interactive {
            app.dialog().message(msg).title(title).kind(kind).blocking_show();
        }
    };
    let updater = match app.updater() {
        Ok(u) => u,
        Err(e) => return tell("Update check failed", e.to_string(), MessageDialogKind::Error),
    };
    let update = match updater.check().await {
        Ok(Some(u)) => u,
        Ok(None) => return tell("Dagster Designer", "You're on the latest version.".into(), MessageDialogKind::Info),
        Err(e) => return tell("Update check failed", e.to_string(), MessageDialogKind::Error),
    };
    let notes = update.body.clone().unwrap_or_default();
    let accepted = app
        .dialog()
        .message(format!(
            "Version {} is available (you have {}).\n\n{}",
            update.version, update.current_version, notes
        ))
        .title("Update available")
        .buttons(MessageDialogButtons::OkCancelCustom("Update & Restart".into(), "Later".into()))
        .blocking_show();
    if !accepted {
        return;
    }
    let bytes = match update.download(|_, _| {}, || {}).await {
        Ok(b) => b,
        Err(e) => return show_error(&app, "Update failed", e.to_string(), false),
    };
    QUITTING.store(true, Ordering::SeqCst);
    kill_backend(&app);
    if let Err(e) = update.install(bytes) {
        QUITTING.store(false, Ordering::SeqCst);
        watch_backend(app.clone());
        if let Ok(child) = spawn_backend(&app) {
            let state: State<BackendProcess> = app.state();
            *state.0.lock().unwrap() = Some(child);
        }
        return show_error(&app, "Update failed", e.to_string(), false);
    }
    app.restart();
}

#[tauri::command]
fn check_for_updates(app: AppHandle) {
    tauri::async_runtime::spawn(run_update_check(app, true));
}

/// `--print-version [file]`: print (or write to `file`) the version this build reports to the updater, then exit. The release
/// workflow runs it on the built binary and compares with the version being released, because the bundle's metadata can say one
/// thing while the program itself says another (that shipped once: the installer was named 0.1.47 and the app believed it was 0.1.0).
fn print_version_and_exit(version: &str) -> bool {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--print-version") {
        return false;
    }
    match args.next() {
        Some(path) => std::fs::write(path, version).expect("could not write the version file"),
        None => println!("{version}"),
    }
    true
}

fn main() {
    let context = tauri::generate_context!();
    if print_version_and_exit(&context.package_info().version.to_string()) {
        return;
    }
    tauri::Builder::default()
        // Must be the first plugin registered. If the app is already
        // running, this fires in that existing instance instead of
        // letting a second one fully launch -- prevents two backends
        // ever fighting over the same port in the first place (rather
        // than just cleaning up after the fact, like
        // kill_stale_backend_on_port does for the cases this can't
        // prevent, e.g. a previous crash).
        //
        // A second launch with a folder (`designer .`, a jump-list entry, `dagster-designer <folder>`) hands its command line
        // and working directory over here, and that folder opens in this window.
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            show_main_window(app);
            open_folder_args(app, &argv, Path::new(&cwd));
        }))
        .manage(BackendProcess(Mutex::new(None)))
        .manage(PendingOpenState(Mutex::new(PendingOpen::default())))
        .setup(|app| {
            let handle = app.handle().clone();

            app.manage(RecentState(Mutex::new(RecentList::load(OS, &recent_file(&handle)))));
            #[cfg(windows)]
            jumplist::update(recent_snapshot(&handle));
            // A folder on our own command line (first launch): queued until the page asks for it.
            if let Ok(cwd) = std::env::current_dir() {
                open_folder_args(&handle, &std::env::args().collect::<Vec<_>>(), &cwd);
            }

            // `dagster-designer://` links. The installers register the scheme on macOS and (MSI/NSIS) Windows; an AppImage on
            // Linux, and a dev build on Windows, have no installer, so they register it at runtime.
            #[cfg(any(target_os = "linux", all(debug_assertions, windows)))]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                if let Err(e) = app.deep_link().register_all() {
                    eprintln!("deep link registration failed: {e}");
                }
            }
            {
                // A link should bring the app forward, not just change what it shows behind other windows.
                use tauri_plugin_deep_link::DeepLinkExt;
                let h = handle.clone();
                app.deep_link().on_open_url(move |_| {
                    if let Some(window) = h.get_webview_window("main") {
                        let _ = window.unminimize();
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                });
            }
            match spawn_backend(&handle) {
                Ok(child) => {
                    let state: State<BackendProcess> = app.state();
                    *state.0.lock().unwrap() = Some(child);
                    watch_backend(handle.clone());
                }
                Err(e) => show_error(&handle, "Dagster Designer can't start", e, true),
            }

            // wait_for_backend polls for up to 5 minutes (uv sync + uvicorn
            // boot on a cold cache can genuinely take that long) -- calling
            // it inline here used to block .setup() itself, which holds the
            // window from appearing at all until the backend answers.
            // Poll on a background thread instead and emit "backend-ready"
            // once it is; App.tsx listens for that event and shows a
            // startup splash (BrandMark + spinner) in the meantime instead
            // of a blank/frozen window.
            //
            // Confirmed missing entirely before this fix: the frontend's
            // splash-dismiss listener existed (merged from the Windows
            // testing pass) but nothing on the Rust side ever emitted the
            // event it was waiting for, so the splash never went away on
            // any platform, not just Windows.
            let ready_handle = handle.clone();
            std::thread::spawn(move || {
                wait_for_backend(BACKEND_PORT);
                let _ = ready_handle.emit("backend-ready", ());
                // Quiet check once the app is up; only speaks if there's
                // an update, and the user can always pick "Later".
                if !cfg!(debug_assertions) {
                    tauri::async_runtime::block_on(run_update_check(ready_handle, false));
                }
            });

            // macOS-only menu bar -- see set_page_menu for why (every item
            // mirrors in-app UI or a native OS control, and a traditional
            // dropdown menu bar reads as a dated Windows app, not a modern
            // one, in 2026).
            #[cfg(target_os = "macos")]
            {
                let menu = build_menu(&handle, None)?;
                app.set_menu(menu)?;
            }

            // Frosted-glass background behind the window content. Only the
            // nav sidebar is actually translucent (see App.tsx / index.css)
            // -- the main content area stays opaque -- so this only shows
            // through there. `Sidebar` is macOS's own material for exactly
            // this pattern (Finder/Mail's sidebar): it renders light in
            // light mode and dark in dark mode, matching the nav rail's own
            // adaptive color classes below rather than fighting them.
            #[cfg(target_os = "macos")]
            {
                use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial};
                if let Some(window) = app.get_webview_window("main") {
                    if let Err(e) = apply_vibrancy(&window, NSVisualEffectMaterial::Sidebar, None, None) {
                        eprintln!("apply_vibrancy failed: {e}");
                    }
                }
            }

            // Windows equivalent of the above -- Mica is the Windows 11
            // "Fluent Design" material (Settings, File Explorer use it),
            // falling back to Acrylic on Windows 10 where Mica isn't
            // available. Applied to the window frame/background rather
            // than re-enabling window-level transparency: combining a
            // transparent native window with WebView2's own compositing
            // is what made the nav sidebar render fully invisible instead
            // of blurred (see tauri.windows.conf.json) -- this gets the
            // modern frame look without reintroducing that. Making the
            // sidebar's own translucency work on Windows too is a
            // separate follow-up, not attempted here blind.
            #[cfg(target_os = "windows")]
            {
                use window_vibrancy::{apply_acrylic, apply_mica};
                if let Some(window) = app.get_webview_window("main") {
                    if apply_mica(&window, None).is_err() {
                        if let Err(e) = apply_acrylic(&window, None) {
                            eprintln!("apply_acrylic failed: {e}");
                        }
                    }
                    // decorations:false (tauri.windows.conf.json) drops Windows'
                    // own drop shadow *and* Windows 11's automatic corner
                    // rounding -- both are tied to the native title bar we just
                    // removed. set_shadow(true) is the documented way to get
                    // both back on an undecorated window (see its doc comment
                    // in tauri's webview_window.rs) without reaching for raw
                    // DWM calls.
                    if let Err(e) = window.set_shadow(true) {
                        eprintln!("set_shadow failed: {e}");
                    }
                }
            }

            Ok(())
        })
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .invoke_handler(tauri::generate_handler![
            reveal_logs,
            check_for_updates,
            set_page_menu,
            get_projects_dir,
            set_projects_dir,
            confirm_quit,
            secrets_available,
            secret_set,
            secret_delete,
            open_in_editor,
            set_background_mode,
            take_pending_open_paths,
            note_recent_project,
            get_recent_projects,
            clear_recent_projects,
            open_recent_project,
            install_cli_command
        ])
        .on_menu_event(|app, event| {
            let id = event.id().as_ref();
            if id == "quit" {
                request_quit(app);
                return;
            }
            // From the menu bar's Open Recent, the tray menu, or (macOS) the Dock menu.
            if id == RECENT_CLEAR_ID {
                clear_recent_projects(app.clone());
                return;
            }
            if let Some(index) = recent_index_from_id(id) {
                on_recent_picked(app, index);
                return;
            }
            if id == "native:install-cli" {
                install_cli_command(app.clone());
                return;
            }
            if id == "native:update" {
                check_for_updates(app.clone());
                return;
            }
            if id == "native:logs" {
                let _ = reveal_logs(app.clone());
                return;
            }
            if id.starts_with("project:")
                || id.starts_with("actions:")
                || id.starts_with("app:")
                || id.starts_with("page:")
                || id.starts_with("view:")
                || id.starts_with("help:")
            {
                // The frontend owns what happens next (opening its existing
                // dialogs, calling its existing save function, ...); we just
                // forward which item was picked.
                let _ = app.emit("menu-action", id);
            }
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // Always intercept first and ask the frontend -- it decides
                // whether to actually quit (via `confirm_quit`) based on
                // whether there's unsaved work, prompting the user first if
                // so. Without `prevent_default()` the window (and the whole
                // single-window app with it) would already be gone by the
                // time that round trip comes back.
                api.prevent_close();
                match close_action(BACKGROUND_MODE.load(Ordering::SeqCst)) {
                    CloseAction::HideToTray => {
                        let _ = window.hide();
                    }
                    CloseAction::AskToQuit => request_quit(window.app_handle()),
                }
            }
        })
        .build(context)
        .expect("error while building the Dagster Designer app")
        .run(|_app, _event| {
            #[cfg(target_os = "macos")]
            match _event {
                // Clicking the Dock icon while the window is hidden in the tray brings it back.
                tauri::RunEvent::Reopen { has_visible_windows: false, .. } => show_main_window(_app),
                // A folder dropped on the Dock icon, or handed over by `designer .` (`open -a`). Deep links arrive here too;
                // the deep-link plugin handles those.
                tauri::RunEvent::Opened { urls } => {
                    for folder in urls.iter().filter_map(open_path::folder_from_url) {
                        request_open(_app, folder);
                    }
                }
                tauri::RunEvent::Ready => {
                    let handle = _app.clone();
                    dock::install(move |tag| {
                        if let Ok(index) = usize::try_from(tag) {
                            on_recent_picked(&handle, index);
                        }
                    });
                    dock::set_items(&recent::menu_labels(OS, &recent_snapshot(_app)));
                }
                _ => {}
            }
        });
}

#[cfg(test)]
mod offline_launch_tests {
    use super::*;

    fn bundle(python_exe: &str, files: &[&str]) -> tempfile::TempDir {
        let res = tempfile::tempdir().unwrap();
        let off = res.path().join("offline");
        std::fs::create_dir_all(off.join("python/bin")).unwrap();
        std::fs::write(off.join("bundle.json"), format!(r#"{{"python_exe": "{python_exe}", "library_version": "0.10.249"}}"#)).unwrap();
        for f in files {
            std::fs::write(off.join(f), "").unwrap();
        }
        res
    }

    #[test]
    fn a_complete_bundle_is_used() {
        let res = bundle("python/bin/python3.12", &["python/bin/python3.12", "launch_backend.py"]);
        let got = offline_launch(res.path()).expect("bundle should be found");
        assert_eq!(got.python, res.path().join("offline/python/bin/python3.12"));
        assert_eq!(got.launcher, res.path().join("offline/launch_backend.py"));
        assert_eq!(got.dir, res.path().join("offline"));
    }

    #[test]
    fn an_incomplete_or_missing_bundle_falls_back_to_uv_run() {
        assert_eq!(offline_launch(tempfile::tempdir().unwrap().path()), None); // no offline/ at all (a dev-style build)
        assert_eq!(offline_launch(bundle("python/bin/python3.12", &["launch_backend.py"]).path()), None); // no Python
        assert_eq!(offline_launch(bundle("python/bin/python3.12", &["python/bin/python3.12"]).path()), None); // no launcher
        let res = bundle("python/bin/python3.12", &["python/bin/python3.12", "launch_backend.py"]);
        std::fs::write(res.path().join("offline/bundle.json"), "not json").unwrap();
        assert_eq!(offline_launch(res.path()), None);
    }
}

#[cfg(test)]
mod tray_tests {
    use super::*;

    #[test]
    fn close_hides_only_in_background_mode() {
        assert_eq!(close_action(true), CloseAction::HideToTray);
        assert_eq!(close_action(false), CloseAction::AskToQuit);
    }

    #[test]
    fn recent_menu_ids_round_trip_and_reject_others() {
        assert_eq!(recent_index_from_id(&recent_item_id(3)), Some(3));
        assert_eq!(recent_index_from_id(RECENT_CLEAR_ID), None);
        assert_eq!(recent_index_from_id("recent:none"), None);
        assert_eq!(recent_index_from_id("view:assets"), None);
    }
}

#[cfg(test)]
mod version_tests {
    /// The app's version comes from tauri.conf.json at runtime and from Cargo.toml in places; if they differ, the updater and the
    /// About box disagree with the installer's name. The release stamps both, and this keeps them equal in the repo.
    #[test]
    fn cargo_and_tauri_conf_versions_agree() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(conf["version"].as_str().unwrap(), env!("CARGO_PKG_VERSION"));
    }
}
