//! Folders handed to the app by the OS: `designer .` / `dagster-designer <folder>` on the command line (also forwarded from a
//! second launch by the single-instance plugin), and a folder dropped on the macOS Dock icon.
//!
//! Everything here is pure so it is testable; checking that a path really is a folder is left to the caller.

use std::path::{Component, Path, PathBuf};

/// The folder arguments in a command line (`args[0]` is the program). Flags, macOS's `-psn_…` process serial number and URLs
/// (`dagster-designer://…` deep links, which the deep-link plugin handles) are skipped. Relative paths are taken against `cwd`,
/// the directory the command was typed in, and `.` / `..` are resolved without touching the disk.
pub fn folder_args(args: &[String], cwd: &Path) -> Vec<PathBuf> {
    args.iter()
        .skip(1)
        .map(|a| a.trim())
        .filter(|a| !a.is_empty() && !a.starts_with('-') && !a.contains("://"))
        .map(|a| {
            let p = Path::new(a);
            normalize(&if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) })
        })
        .collect()
}

/// `.` dropped and `..` applied lexically (never above the root), so `/work/demo/./x/..` is `/work/demo`. Symlinks are left
/// alone on purpose: the user's spelling of the folder is the one to show in Open Recent.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                let at_root = matches!(out.components().next_back(), None | Some(Component::RootDir) | Some(Component::Prefix(_)));
                if !at_root {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
/// The folder a `file://` URL names (how macOS hands over a folder dropped on the Dock icon), or None for any other URL.
pub fn folder_from_url(url: &tauri::Url) -> Option<PathBuf> {
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok().map(|p| normalize(&p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(not(windows))]
    #[test]
    fn dot_means_the_directory_the_command_ran_in() {
        let cwd = Path::new("/home/me/work/demo");
        assert_eq!(folder_args(&args(&["designer", "."]), cwd), vec![PathBuf::from("/home/me/work/demo")]);
        assert_eq!(folder_args(&args(&["designer", "../other"]), cwd), vec![PathBuf::from("/home/me/work/other")]);
        assert_eq!(folder_args(&args(&["designer", "sub/./dir/"]), cwd), vec![PathBuf::from("/home/me/work/demo/sub/dir")]);
    }

    #[cfg(not(windows))]
    #[test]
    fn absolute_paths_are_kept_and_cleaned() {
        let cwd = Path::new("/tmp");
        assert_eq!(folder_args(&args(&["app", "/srv/x/../y/."]), cwd), vec![PathBuf::from("/srv/y")]);
        assert_eq!(normalize(Path::new("/../..")), PathBuf::from("/"), "never climbs above the root");
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_and_drive_roots() {
        let cwd = Path::new(r"C:\Users\me\demo");
        assert_eq!(folder_args(&args(&["designer.exe", "."]), cwd), vec![PathBuf::from(r"C:\Users\me\demo")]);
        assert_eq!(folder_args(&args(&["designer.exe", r"..\other"]), cwd), vec![PathBuf::from(r"C:\Users\me\other")]);
        assert_eq!(folder_args(&args(&["designer.exe", r"D:\work\x\."]), cwd), vec![PathBuf::from(r"D:\work\x")]);
        // designer.cmd turns a drive root into `C:\.` so its closing quote isn't escaped by the backslash.
        assert_eq!(folder_args(&args(&["designer.exe", r"C:\."]), cwd), vec![PathBuf::from(r"C:\")]);
        assert_eq!(normalize(Path::new(r"C:\..\..")), PathBuf::from(r"C:\"));
    }

    #[test]
    fn program_flags_and_deep_links_are_not_folders() {
        let cwd = Path::new("/tmp");
        let got = folder_args(
            &args(&["app", "--print-version", "-psn_0_12345", "dagster-designer://open?path=%2Ftmp", "", "  "]),
            cwd,
        );
        assert!(got.is_empty(), "{got:?}");
        assert!(folder_args(&args(&["app"]), cwd).is_empty(), "no arguments, nothing to open");
    }

    #[test]
    fn file_urls_become_folders_and_other_urls_do_not() {
        #[cfg(not(windows))]
        let (url, want) = ("file:///Users/me/My%20Project/", PathBuf::from("/Users/me/My Project"));
        #[cfg(windows)]
        let (url, want) = ("file:///C:/Users/me/My%20Project/", PathBuf::from(r"C:\Users\me\My Project"));
        assert_eq!(folder_from_url(&tauri::Url::parse(url).unwrap()), Some(want));
        assert_eq!(folder_from_url(&tauri::Url::parse("dagster-designer://open?path=/x").unwrap()), None);
        assert_eq!(folder_from_url(&tauri::Url::parse("https://example.com/x").unwrap()), None);
    }
}
