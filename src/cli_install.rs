//! The `designer` terminal command (`designer .` opens the current folder), installed on request the way VS Code installs `code`.
//!
//! The command is a tiny script kept in the app-data folder (never inside the app bundle: writing there would break its code
//! signature), made reachable from the terminal:
//! - macOS: symlinked as /usr/local/bin/designer, asking for an administrator password if that folder needs it, else ~/.local/bin.
//! - Linux: symlinked as ~/.local/bin/designer (no root needed, and on PATH in most desktop setups).
//! - Windows: `designer.cmd`, with its folder added to the user's PATH.
//!
//! What the scripts say, and how PATH is edited, are pure functions so each platform's form is testable anywhere.

// Each platform uses its own subset of these helpers; the tests use them all.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub const COMMAND: &str = "designer";

/// `s` as a single-quoted POSIX shell word.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The part of every POSIX script that turns `$1` (default `.`) into an absolute folder, or explains why it can't.
const POSIX_PRELUDE: &str = r#"#!/bin/sh
# Installed by Dagster Designer. `designer [folder]` opens the folder (default: the current one) in Dagster Designer.
target="${1:-.}"
if [ ! -d "$target" ]; then
  echo "designer: $target is not a folder" >&2
  exit 1
fi
target="$(cd "$target" && pwd)"
"#;

/// macOS: hand the folder to the app bundle with `open`, which starts the app or passes it to the running one (it arrives as a
/// folder dropped on the Dock icon would).
pub fn mac_script(app_bundle: &Path) -> String {
    format!("{POSIX_PRELUDE}exec open -a {} \"$target\"\n", shell_quote(&app_bundle.to_string_lossy()))
}

/// Linux: start the app with the folder; a second launch hands it to the running one (single-instance plugin). Detached so the
/// terminal is free straight away.
pub fn linux_script(executable: &Path) -> String {
    format!("{POSIX_PRELUDE}nohup {} \"$target\" >/dev/null 2>&1 &\n", shell_quote(&executable.to_string_lossy()))
}

/// Windows: a batch file. `%` in the program's path is doubled so cmd doesn't expand it. A drive root (`C:\`) gets a trailing `.`
/// because `"C:\"` would make the backslash escape the closing quote when the app splits its command line.
pub fn windows_script(executable: &Path) -> String {
    let exe = executable.to_string_lossy().replace('%', "%%");
    format!(
        "@echo off\r\n\
         rem Installed by Dagster Designer. `designer [folder]` opens the folder (default: the current one) in Dagster Designer.\r\n\
         setlocal\r\n\
         if \"%~1\"==\"\" (set \"DD_TARGET=%CD%\") else (set \"DD_TARGET=%~f1\")\r\n\
         if not exist \"%DD_TARGET%\\\" (\r\n  echo designer: \"%DD_TARGET%\" is not a folder 1>&2\r\n  exit /b 1\r\n)\r\n\
         if \"%DD_TARGET:~-1%\"==\"\\\" set \"DD_TARGET=%DD_TARGET%.\"\r\n\
         start \"\" \"{exe}\" \"%DD_TARGET%\"\r\n"
    )
}

/// The user PATH with `entry` appended, or None when it is already there (compared the way Windows does: case-insensitively,
/// ignoring a trailing backslash and empty segments).
pub fn path_with_entry(existing: &str, entry: &str) -> Option<String> {
    let key = |s: &str| s.trim().trim_end_matches('\\').to_lowercase();
    if existing.split(';').any(|seg| !seg.trim().is_empty() && key(seg) == key(entry)) {
        return None;
    }
    let base = existing.trim_end_matches(';');
    Some(if base.trim().is_empty() { entry.to_string() } else { format!("{base};{entry}") })
}

/// Whether `dir` is on a POSIX `PATH` value.
pub fn on_posix_path(path_var: &str, dir: &Path) -> bool {
    path_var.split(':').any(|seg| !seg.is_empty() && Path::new(seg.trim_end_matches('/')) == dir)
}

/// The app bundle (`/Applications/Dagster Designer.app`) a macOS executable lives in.
pub fn mac_bundle_of(executable: &Path) -> Option<PathBuf> {
    executable.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf)
}

/// Writes `content` as the command script at `path` (executable on Unix).
pub fn write_script(path: &Path, content: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
    }
    std::fs::write(path, content).map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// What happened to an existing file where the command's link should go.
#[derive(Debug, PartialEq)]
pub enum LinkSpot {
    Free,
    /// A symlink (ours from an earlier install, or a stale one): fine to replace.
    Symlink,
    /// A real file that isn't ours: leave it.
    Occupied,
}

pub fn link_spot(link: &Path) -> LinkSpot {
    match std::fs::symlink_metadata(link) {
        Err(_) => LinkSpot::Free,
        Ok(m) if m.file_type().is_symlink() => LinkSpot::Symlink,
        Ok(_) => LinkSpot::Occupied,
    }
}

/// Points `link` at `target`, replacing an earlier symlink. Errors carry the io::ErrorKind so the caller can tell "needs
/// administrator rights" from anything else.
#[cfg(unix)]
pub fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    match link_spot(link) {
        LinkSpot::Occupied => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} already exists and isn't Dagster Designer's; remove it first", link.display()),
            ))
        }
        LinkSpot::Symlink => std::fs::remove_file(link)?,
        LinkSpot::Free => {}
    }
    std::os::unix::fs::symlink(target, link)
}

/// AppleScript that links `target` as `link` with administrator rights (macOS shows its own password prompt).
pub fn mac_admin_link_script(target: &Path, link: &Path) -> String {
    let lit = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let dir = link.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_else(|| "/usr/local/bin".into());
    format!(
        "do shell script \"mkdir -p \" & quoted form of {} & \" && ln -sf \" & quoted form of {} & \" \" & quoted form of {} with administrator privileges",
        lit(&dir),
        lit(&target.to_string_lossy()),
        lit(&link.to_string_lossy()),
    )
}

/// Adds `dir` to the current user's PATH (HKCU\Environment), keeping the value's type (usually REG_EXPAND_SZ, so entries like
/// `%USERPROFILE%\bin` stay unexpanded), and tells running programs the environment changed. Returns whether PATH changed.
#[cfg(windows)]
pub fn add_to_user_path(dir: &Path) -> Result<bool, String> {
    use winreg::enums::{RegType, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::{RegKey, RegValue};

    let env = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
        .map_err(|e| format!("couldn't open your environment settings: {e}"))?;
    let (current, vtype) = match env.get_raw_value("Path") {
        Ok(v) => {
            let wide: Vec<u16> = v.bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            let text = String::from_utf16_lossy(&wide).trim_end_matches('\0').to_string();
            let vtype = if matches!(v.vtype, RegType::REG_SZ) { RegType::REG_SZ } else { RegType::REG_EXPAND_SZ };
            (text, vtype)
        }
        Err(_) => (String::new(), RegType::REG_EXPAND_SZ),
    };
    let Some(updated) = path_with_entry(&current, &dir.to_string_lossy()) else {
        return Ok(false);
    };
    let bytes: Vec<u8> = updated.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
    env.set_raw_value("Path", &RegValue { bytes, vtype })
        .map_err(|e| format!("couldn't update your PATH: {e}"))?;
    broadcast_environment_change();
    Ok(true)
}

/// WM_SETTINGCHANGE("Environment"), so terminals opened from Explorer from now on see the new PATH.
#[cfg(windows)]
fn broadcast_environment_change() {
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE};
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(w!("Environment").as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            5000,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quoting_survives_spaces_and_quotes() {
        assert_eq!(shell_quote("/Applications/Dagster Designer.app"), "'/Applications/Dagster Designer.app'");
        assert_eq!(shell_quote("/tmp/it's"), r"'/tmp/it'\''s'");
    }

    #[test]
    fn mac_script_opens_the_bundle_with_the_absolute_folder() {
        let s = mac_script(Path::new("/Applications/Dagster Designer.app"));
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(s.contains("target=\"${1:-.}\""), "defaults to the current folder");
        assert!(s.contains("target=\"$(cd \"$target\" && pwd)\""), "made absolute before it leaves the terminal");
        assert!(s.ends_with("exec open -a '/Applications/Dagster Designer.app' \"$target\"\n"));
    }

    #[test]
    fn linux_script_starts_the_program_detached() {
        let s = linux_script(Path::new("/home/me/Apps/Dagster Designer.AppImage"));
        assert!(s.ends_with("nohup '/home/me/Apps/Dagster Designer.AppImage' \"$target\" >/dev/null 2>&1 &\n"));
        assert!(s.contains("is not a folder"));
    }

    #[test]
    fn windows_script_resolves_the_folder_and_guards_drive_roots_and_percent_signs() {
        let s = windows_script(Path::new(r"C:\Users\me\AppData\Local\Dagster Designer\100%\dagster-designer.exe"));
        assert!(s.starts_with("@echo off\r\n"));
        assert!(s.contains(r#"if "%~1"=="" (set "DD_TARGET=%CD%") else (set "DD_TARGET=%~f1")"#));
        assert!(s.contains(r#"if "%DD_TARGET:~-1%"=="\" set "DD_TARGET=%DD_TARGET%.""#));
        assert!(s.contains(r#"start "" "C:\Users\me\AppData\Local\Dagster Designer\100%%\dagster-designer.exe" "%DD_TARGET%""#));
        assert!(!s.contains("\n\n") && s.lines().count() > 5);
    }

    #[test]
    fn user_path_gets_the_folder_once() {
        assert_eq!(path_with_entry("", r"C:\dd\bin"), Some(r"C:\dd\bin".into()));
        assert_eq!(path_with_entry(r"%USERPROFILE%\bin;C:\tools;", r"C:\dd\bin"), Some(r"%USERPROFILE%\bin;C:\tools;C:\dd\bin".into()));
        assert_eq!(path_with_entry(r"C:\tools;c:\DD\bin\", r"C:\dd\bin"), None, "already there, spelled differently");
        assert_eq!(path_with_entry(";;", r"C:\dd\bin"), Some(r"C:\dd\bin".into()));
    }

    #[test]
    fn posix_path_lookup() {
        assert!(on_posix_path("/usr/bin:/home/me/.local/bin/:/bin", Path::new("/home/me/.local/bin")));
        assert!(!on_posix_path("/usr/bin:/bin", Path::new("/home/me/.local/bin")));
    }

    #[test]
    fn finds_the_app_bundle_from_its_executable() {
        assert_eq!(
            mac_bundle_of(Path::new("/Applications/Dagster Designer.app/Contents/MacOS/dagster-designer")),
            Some(PathBuf::from("/Applications/Dagster Designer.app"))
        );
        assert_eq!(mac_bundle_of(Path::new("/usr/local/bin/dagster-designer")), None, "a dev build has no bundle");
    }

    #[test]
    fn admin_link_script_quotes_every_path() {
        let s = mac_admin_link_script(
            Path::new("/Users/me/Library/Application Support/com.dagsterlabs.designer/bin/designer"),
            Path::new("/usr/local/bin/designer"),
        );
        assert!(s.starts_with("do shell script \"mkdir -p \" & quoted form of \"/usr/local/bin\""));
        assert!(s.contains("quoted form of \"/Users/me/Library/Application Support/com.dagsterlabs.designer/bin/designer\""));
        assert!(s.ends_with("quoted form of \"/usr/local/bin/designer\" with administrator privileges"));
        assert!(mac_admin_link_script(Path::new("/a\"b"), Path::new("/usr/local/bin/designer")).contains(r#""/a\"b""#));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_replaces_our_old_link_but_not_someone_elses_file() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("designer-script");
        write_script(&script, "#!/bin/sh\n").unwrap();
        let link = dir.path().join("designer");
        assert_eq!(link_spot(&link), LinkSpot::Free);
        symlink(&script, &link).unwrap();
        assert_eq!(link_spot(&link), LinkSpot::Symlink);
        symlink(&script, &link).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), script);

        let other = dir.path().join("other");
        std::fs::write(&other, "not ours").unwrap();
        assert_eq!(symlink(&script, &other).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "not ours");
    }
}
