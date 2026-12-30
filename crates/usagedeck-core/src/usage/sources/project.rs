//! Which project a working folder belongs to, judged from its path alone.
//!
//! A git work tree counts as its repository, and the home folder is "Home". Only the folder's own
//! name and a hash of the path leave this file.

use crate::usage::{stable_hash, Project};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// A longer path is not a path.
const MAX_PATH_LEN: usize = 4096;

/// The project of a working folder as a tool wrote it: Windows, WSL and Unix paths. None for a
/// text that is not a full path.
pub fn project_of(path: &str) -> Option<Project> {
    project_in(path, user_home())
}

/// The project a log is in at the moment, as a reader remembers it between two scans.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Current {
    project: Option<(u64, String)>,
    /// The folder last looked at, so that a line in the same one costs nothing. Not saved.
    #[serde(skip)]
    path: String,
}

impl Current {
    pub fn enter(&mut self, path: &str) {
        if path != self.path {
            self.project = project_of(path).map(|p| (p.key, p.name));
            self.path = path.to_string();
        }
    }

    pub fn project(&self) -> Option<Project> {
        let (key, name) = self.project.clone()?;
        Some(Project { key, name })
    }
}

fn user_home() -> &'static str {
    static HOME: OnceLock<String> = OnceLock::new();
    HOME.get_or_init(|| super::log_files::home().to_string_lossy().into_owned())
}

fn project_in(path: &str, home: &str) -> Option<Project> {
    let mut folder = Folder::parse(path)?;
    folder.leave_work_tree(home);
    if folder.is_home(home) {
        return Some(Project {
            key: stable_hash(&["project", "~"]),
            name: "Home".to_string(),
        });
    }
    Some(Project {
        key: stable_hash(&["project", &folder.normalized()]),
        name: folder.name().to_string(),
    })
}

/// The folder the tool was started in, when `path` lies in it: a `cd` during the work does not
/// make another project. `mangled` is that folder as Claude Code names it, every character but
/// letters and digits replaced by `-`. Starting in the home folder or above it says nothing about
/// the project, so there `path` itself counts.
pub(super) fn started_in<'a>(path: &'a str, mangled: &str) -> &'a str {
    let mut chars = path.char_indices();
    for expected in mangled.chars() {
        let same = chars.next().is_some_and(|(_, c)| {
            let c = if c.is_ascii_alphanumeric() { c } else { '-' };
            c.eq_ignore_ascii_case(&expected)
        });
        if !same {
            return path;
        }
    }
    let (started, rest) = path.split_at(chars.offset());
    let whole = rest.is_empty() || rest.starts_with(['/', '\\']);
    match Folder::parse(started) {
        Some(folder) if whole && folder.parts.len() > 1 && !folder.is_home(user_home()) => started,
        _ => path,
    }
}

#[derive(Debug, PartialEq)]
struct Folder<'a> {
    /// "" for a Unix path, else the drive ("c:") or the network share ("//server/share").
    root: String,
    parts: Vec<&'a str>,
}

impl<'a> Folder<'a> {
    fn parse(path: &'a str) -> Option<Self> {
        if path.len() > MAX_PATH_LEN || path.contains(char::is_control) {
            return None;
        }
        let path = path.trim();
        // The long forms \\?\C:\x and \\?\UNC\server\share are the same folders.
        let (path, unc) = match path.strip_prefix(r"\\?\") {
            Some(rest) => match rest.strip_prefix(r"UNC\") {
                Some(rest) => (rest, true),
                None => (rest, false),
            },
            None => match path.strip_prefix(r"\\").or(path.strip_prefix("//")) {
                Some(rest) => (rest, true),
                None => (path, false),
            },
        };
        let split = |text: &'a str| text.split(['/', '\\']);
        let (root, rest): (String, Vec<&str>) = if unc {
            let mut parts = split(path);
            let (server, share) = (parts.next()?.to_lowercase(), parts.next()?.to_lowercase());
            if server.is_empty() || share.is_empty() {
                return None;
            }
            // A Linux folder seen from Windows.
            if server == "wsl$" || server == "wsl.localhost" {
                return Some(Self::unix(parts.collect()));
            }
            (format!("//{server}/{share}"), parts.collect())
        } else if let Some(rest) = path.strip_prefix('/') {
            return Some(Self::unix(rest.split('/').collect()));
        } else {
            let (drive, rest) = path.split_at_checked(2)?;
            let letter = drive.strip_suffix(':')?;
            if !letter.starts_with(|c: char| c.is_ascii_alphabetic())
                || !(rest.is_empty() || rest.starts_with(['/', '\\']))
            {
                return None;
            }
            (drive.to_ascii_lowercase(), split(rest).collect())
        };
        Some(Self {
            root,
            parts: clean(rest),
        })
    }

    /// `/mnt/c/x` is a Windows folder seen from Linux.
    fn unix(parts: Vec<&'a str>) -> Self {
        let mut parts = clean(parts);
        let drive = match parts.as_slice() {
            ["mnt", d, ..] if d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic() => {
                Some(format!("{}:", d.to_ascii_lowercase()))
            }
            _ => None,
        };
        if drive.is_some() {
            parts.drain(..2);
        }
        Self {
            root: drive.unwrap_or_default(),
            parts,
        }
    }

    /// Windows does not tell upper and lower case apart.
    fn normalized(&self) -> String {
        let path = format!("{}/{}", self.root, self.parts.join("/"));
        if self.root.is_empty() {
            path
        } else {
            path.to_lowercase()
        }
    }

    fn name(&self) -> &str {
        match (self.parts.last(), self.root.as_str()) {
            (Some(name), _) => name,
            (None, "") => "/",
            (None, root) => root,
        }
    }

    /// This user's home folder, or anybody's: a log can come from WSL or another machine.
    fn is_home(&self, home: &str) -> bool {
        let usual = match self.parts.as_slice() {
            ["root"] | ["home" | "Users", _] if self.root.is_empty() => true,
            [users, _] => self.root.ends_with(':') && users.eq_ignore_ascii_case("users"),
            _ => false,
        };
        usual || Folder::parse(home).is_some_and(|h| h.normalized() == self.normalized())
    }

    /// Turns a git work tree, or a folder in it, into its repository, for the places where tools
    /// put work trees.
    fn leave_work_tree(&mut self, home: &str) {
        for at in 0..self.parts.len().saturating_sub(1) {
            let here = self.parts[at];
            // <repo>.worktrees/<name>, next to the repository
            if let Some(repo) = here.strip_suffix(".worktrees").filter(|r| !r.is_empty()) {
                self.parts.truncate(at);
                self.parts.push(repo);
                return;
            }
            let above = Self {
                root: self.root.clone(),
                parts: self.parts[..at].to_vec(),
            };
            // <repo>/.worktrees/<name>
            if here == ".worktrees" && at > 0 {
                *self = above;
                return;
            }
            if self.parts[at + 1] != "worktrees" || !here.starts_with('.') {
                continue;
            }
            let below = &self.parts[at + 2..];
            // ~/.codex/worktrees/<id>/<repo>, and ~/.<tool>/worktrees/<repo>/<name>. Where the
            // repository itself is, the path does not say: its name has to do.
            let repo = match here {
                ".codex" => below.get(1),
                ".claude" | ".git" => None,
                _ if above.is_home(home) => below.first(),
                _ => None,
            };
            if let Some(repo) = repo {
                *self = Self {
                    root: "worktree:".to_string(),
                    parts: vec![repo],
                };
                return;
            }
            // <repo>/.claude/worktrees/<name>, <repo>/.git/worktrees/<name> and the like
            if here != ".codex" && at > 0 && !below.is_empty() {
                *self = above;
                return;
            }
        }
    }
}

fn clean(parts: Vec<&str>) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = r"C:\Users\someone";

    fn name(path: &str) -> String {
        project_in(path, HOME).unwrap().name
    }

    #[track_caller]
    fn same(paths: &[&str]) {
        let first = project_in(paths[0], HOME).unwrap();
        for path in paths {
            assert_eq!(project_in(path, HOME).unwrap().key, first.key, "{path}");
        }
    }

    #[test]
    fn a_folder_is_one_project_however_it_is_written() {
        same(&[
            r"C:\dev\Shop",
            r"c:\DEV\shop\",
            "C:/dev/Shop",
            r"\\?\C:\dev\Shop",
            r"C:\dev\other\..\.\Shop",
            "/mnt/c/dev/Shop",
            r"\\wsl.localhost\Linux\mnt\c\dev\shop",
        ]);
        same(&[
            "/srv/shop",
            "/srv/shop/",
            r"\\wsl$\Linux\srv\shop",
            "//wsl.localhost/Linux/srv/shop",
        ]);
        same(&[r"\\Server\Share\Shop", r"\\?\UNC\server\share\shop"]);
        assert_eq!(name(r"C:\dev\Shop"), "Shop");
        assert_eq!(name(r"C:\"), "c:");
        assert_eq!(name("/"), "/");
    }

    #[test]
    fn different_folders_are_different_projects() {
        let keys = [
            "/srv/shop",
            "/srv/Shop",
            r"C:\srv\shop",
            r"D:\srv\shop",
            r"\\srv\shop\shop",
            r"C:\srv\shop\site",
        ]
        .map(|p| project_in(p, HOME).unwrap().key);
        for (i, key) in keys.iter().enumerate() {
            assert!(!keys[..i].contains(key), "{i}");
        }
    }

    #[test]
    fn the_home_folder_is_called_home() {
        for path in [
            HOME,
            r"c:\users\SOMEONE\",
            "/home/someone",
            "/root",
            "/Users/someone",
            "/mnt/c/Users/someone",
            r"\\wsl$\Linux\home\someone",
        ] {
            assert_eq!(name(path), "Home", "{path}");
        }
        assert_eq!(
            project_in(r"D:\me", r"D:\me").unwrap().name,
            "Home",
            "a home folder in an unusual place"
        );
        assert_eq!(name(r"C:\Users\someone\shop"), "shop");
        assert_eq!(name("/home"), "home");
    }

    #[test]
    fn a_work_tree_counts_as_its_repository() {
        same(&[
            r"C:\dev\shop",
            r"C:\dev\shop\.claude\worktrees\blue-fox",
            r"C:\dev\shop\.claude\worktrees\blue-fox\site\pages",
            r"C:\dev\shop\.claude\worktrees\a\.claude\worktrees\b",
            r"C:\dev\shop\.git\worktrees\blue-fox",
            r"C:\dev\shop\.worktrees\blue-fox",
            r"C:\dev\shop.worktrees\blue-fox",
            r"C:\dev\shop\.tool\worktrees\blue-fox",
        ]);
        assert_eq!(name(r"C:\dev\shop.worktrees\blue-fox"), "shop");
        // only the repository's name is known here
        same(&[
            r"C:\Users\someone\.codex\worktrees\1a2b\shop",
            r"C:\Users\someone\.codex\worktrees\3c4d\shop\site",
            r"D:\codex-home\.codex\worktrees\3c4d\shop",
            r"C:\Users\someone\.tool\worktrees\shop\blue-fox",
        ]);
        assert_eq!(name("/home/someone/.codex/worktrees/1a2b/shop"), "shop");
        assert_eq!(name("/home/someone/.tool/worktrees/shop/fox"), "shop");
        assert_eq!(name("/home/someone/.claude/worktrees/fox"), "Home");
        // no work tree
        assert_eq!(name(r"C:\dev\shop\.claude"), ".claude");
        assert_eq!(name(r"C:\dev\worktrees\shop"), "shop");
        assert_eq!(name(r"C:\dev\.codex\worktrees\1a2b"), "1a2b");
    }

    #[test]
    fn what_is_no_full_path_has_no_project() {
        for path in [
            "",
            " ",
            "shop",
            "shop/site",
            "C:",
            "C:shop",
            "1:/shop",
            r"\\",
            r"\\server",
            "é",
            "a\nb",
            "/a\0b",
        ] {
            let project = project_in(path, HOME);
            assert!(project.is_none() || path == "C:", "{path:?}");
        }
        assert!(project_in(&format!("/{}", "x".repeat(MAX_PATH_LEN)), HOME).is_none());
    }

    #[test]
    fn a_cd_during_the_work_stays_in_the_project() {
        assert_eq!(
            started_in(r"C:\dev\my.shop\site", "C--dev-my-shop"),
            r"C:\dev\my.shop"
        );
        assert_eq!(started_in(r"c:\dev\shop", "C--dev-shop"), r"c:\dev\shop");
        assert_eq!(started_in("/srv/shop/site", "-srv-shop"), "/srv/shop");
        // another folder that only starts the same, and a folder elsewhere
        assert_eq!(started_in("/srv/shop-two", "-srv-shop"), "/srv/shop-two");
        assert_eq!(started_in("/tmp/x", "-srv-shop"), "/tmp/x");
        assert_eq!(started_in("/srv", "-srv-shop"), "/srv");
        // started in the home folder, a drive or nowhere
        assert_eq!(
            started_in("/home/someone/shop", "-home-someone"),
            "/home/someone/shop"
        );
        assert_eq!(started_in(r"C:\dev", "C--"), r"C:\dev");
        assert_eq!(started_in("/srv/shop", ""), "/srv/shop");
        // the ß is one character and two bytes
        assert_eq!(
            started_in("/srv/stra\u{df}e/x", "-srv-stra-e"),
            "/srv/stra\u{df}e"
        );
    }
}
