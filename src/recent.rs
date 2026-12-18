//! The recent-projects list behind File ▸ Open Recent, the macOS Dock menu, the Windows jump list and the tray menu.
//!
//! Kept as a small JSON file in the app-data folder. Entries are project folders; the list logic is pure (and takes the target OS
//! as a value) so it is testable on any machine.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// How many projects the list keeps.
pub const MAX_RECENT: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentProject {
    /// The project's folder, absolute.
    pub path: String,
    /// What to call it in menus (the project's name in Designer).
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentList {
    pub projects: Vec<RecentProject>,
}

/// A path reduced to what identifies the folder on `os`: separators unified on Windows, no trailing separator (except a root),
/// and case folded where the usual file system ignores case (Windows, and macOS's default APFS).
pub fn path_key(os: &str, path: &str) -> String {
    let mut p = path.trim().to_string();
    if os == "windows" {
        p = p.replace('/', "\\");
    }
    let sep = if os == "windows" { '\\' } else { '/' };
    while p.len() > 1 && p.ends_with(sep) && !(os == "windows" && p.len() == 3 && p.as_bytes()[1] == b':') {
        p.pop();
    }
    if os == "windows" || os == "macos" {
        p = p.to_lowercase();
    }
    p
}

pub fn same_path(os: &str, a: &str, b: &str) -> bool {
    path_key(os, a) == path_key(os, b)
}

impl RecentList {
    /// Puts `path` at the top (moving it there if it was already listed) and drops the oldest beyond MAX_RECENT.
    pub fn add(&mut self, os: &str, path: &str, name: &str) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        self.projects.retain(|p| !same_path(os, &p.path, path));
        let name = if name.trim().is_empty() { folder_name(path) } else { name.trim().to_string() };
        self.projects.insert(0, RecentProject { path: path.to_string(), name });
        self.projects.truncate(MAX_RECENT);
    }

    pub fn remove(&mut self, os: &str, path: &str) {
        self.projects.retain(|p| !same_path(os, &p.path, path));
    }

    pub fn clear(&mut self) {
        self.projects.clear();
    }

    /// Reads the list; a missing or unreadable file is an empty list, and a hand-edited one is tidied (blank entries dropped,
    /// duplicates merged, capped).
    pub fn load(os: &str, file: &Path) -> RecentList {
        let parsed: RecentList = std::fs::read_to_string(file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut tidy = RecentList::default();
        for p in parsed.projects.iter().rev() {
            tidy.add(os, &p.path, &p.name);
        }
        tidy
    }

    pub fn save(&self, file: &Path) -> Result<(), String> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(file, json).map_err(|e| e.to_string())
    }
}

/// The last component of a path, for an entry saved without a name.
fn folder_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// Menu labels for the list, in order: the project's name, plus its folder when two entries share a name. On Windows `&` marks a
/// keyboard accelerator in menu text, so a literal one is doubled there.
pub fn menu_labels(os: &str, projects: &[RecentProject]) -> Vec<String> {
    projects
        .iter()
        .map(|p| {
            let shared = projects.iter().filter(|q| q.name.eq_ignore_ascii_case(&p.name)).count() > 1;
            let label = if shared { format!("{} — {}", p.name, p.path) } else { p.name.clone() };
            if os == "windows" { label.replace('&', "&&") } else { label }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &RecentList) -> Vec<&str> {
        list.projects.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn newest_first_and_reopening_moves_to_the_top() {
        let mut list = RecentList::default();
        list.add("linux", "/p/a", "A");
        list.add("linux", "/p/b", "B");
        list.add("linux", "/p/a", "A again");
        assert_eq!(names(&list), vec!["A again", "B"]);
    }

    #[test]
    fn capped_at_max_recent() {
        let mut list = RecentList::default();
        for i in 0..(MAX_RECENT + 5) {
            list.add("linux", &format!("/p/{i}"), &format!("P{i}"));
        }
        assert_eq!(list.projects.len(), MAX_RECENT);
        assert_eq!(list.projects[0].name, format!("P{}", MAX_RECENT + 4));
    }

    #[test]
    fn same_folder_spelled_differently_is_one_entry() {
        let mut list = RecentList::default();
        list.add("windows", r"C:\Work\Demo\", "Demo");
        list.add("windows", "c:/work/demo", "Demo");
        assert_eq!(list.projects.len(), 1);

        let mut list = RecentList::default();
        list.add("macos", "/Users/me/Demo/", "Demo");
        list.add("macos", "/users/me/demo", "Demo");
        assert_eq!(list.projects.len(), 1);

        // Linux file systems are case-sensitive: these are two folders.
        let mut list = RecentList::default();
        list.add("linux", "/home/me/Demo", "Demo");
        list.add("linux", "/home/me/demo", "demo");
        assert_eq!(list.projects.len(), 2);
    }

    #[test]
    fn roots_keep_their_separator() {
        assert_eq!(path_key("windows", r"C:\"), r"c:\");
        assert_eq!(path_key("linux", "/"), "/");
        assert_eq!(path_key("linux", "/srv/x///"), "/srv/x");
    }

    #[test]
    fn remove_and_clear() {
        let mut list = RecentList::default();
        list.add("linux", "/p/a", "A");
        list.add("linux", "/p/b", "B");
        list.remove("linux", "/p/a/");
        assert_eq!(names(&list), vec!["B"]);
        list.clear();
        assert!(list.projects.is_empty());
    }

    #[test]
    fn blank_paths_are_ignored_and_blank_names_fall_back_to_the_folder() {
        let mut list = RecentList::default();
        list.add("linux", "   ", "Nothing");
        assert!(list.projects.is_empty());
        list.add("windows", r"C:\work\my_project\", "");
        assert_eq!(list.projects[0].name, "my_project");
    }

    #[test]
    fn load_survives_missing_and_garbage_files_and_tidies_hand_edits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("recent-projects.json");
        assert_eq!(RecentList::load("linux", &file), RecentList::default());

        std::fs::write(&file, "not json").unwrap();
        assert_eq!(RecentList::load("linux", &file), RecentList::default());

        std::fs::write(
            &file,
            r#"{"projects":[{"path":"/p/a","name":"A"},{"path":"","name":"blank"},{"path":"/p/a/","name":"dup"},{"path":"/p/b","name":"B"}]}"#,
        )
        .unwrap();
        let list = RecentList::load("linux", &file);
        assert_eq!(names(&list), vec!["A", "B"], "order kept, the later duplicate and the blank dropped");
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested").join("recent-projects.json");
        let mut list = RecentList::default();
        list.add("linux", "/p/a", "A");
        list.add("linux", "/p/b", "B");
        list.save(&file).unwrap();
        assert_eq!(RecentList::load("linux", &file), list);
    }

    #[test]
    fn labels_add_the_folder_only_when_names_collide_and_escape_ampersands_on_windows() {
        let projects = vec![
            RecentProject { path: "/a/sales".into(), name: "Sales".into() },
            RecentProject { path: "/b/sales".into(), name: "sales".into() },
            RecentProject { path: "/c/rnd".into(), name: "R&D".into() },
        ];
        assert_eq!(menu_labels("linux", &projects), vec!["Sales — /a/sales", "sales — /b/sales", "R&D"]);
        assert_eq!(menu_labels("windows", &projects)[2], "R&&D");
    }
}
