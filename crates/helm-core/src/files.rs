//! A project's files for `@` references: listed with git when the folder
//! is a repository, else by a bounded walk, and matched against what the
//! user typed (`docs/specs/M2-session.md` §2.9, 2.4c).

use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Most matches one query returns.
pub(crate) const MAX_MATCHES: usize = 50;
/// Most entries a walk visits outside git.
const MAX_WALK: usize = 5000;

/// The files of the project folder it borrows.
pub(crate) struct ProjectFiles<'a> {
    root: &'a Path,
}

impl<'a> ProjectFiles<'a> {
    /// The files under `root`.
    pub(crate) fn new(root: &'a Path) -> Self {
        Self { root }
    }

    /// Every file, as paths relative to the root with `/` separators.
    /// `shortcut:` listed afresh on each query; cache it when large
    /// repositories make typing slow.
    pub(crate) fn list(&self) -> Vec<String> {
        match self.git() {
            Some(files) => files,
            None => self.walk(),
        }
    }

    /// Where relative `path` is, refusing anything that leaves the root:
    /// absolute paths, `..`, and symlinks pointing out. `existing` says
    /// whether the file itself must exist (a read) or only its folder (a
    /// write). A write to an existing path, a symlink included, is checked
    /// where it resolves, since writing follows a symlink.
    pub(crate) fn inside(
        &self,
        path: &str,
        existing: bool,
    ) -> Result<PathBuf, String> {
        let relative = Path::new(path);
        let plain = relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
        if path.is_empty() || !plain {
            return Err(format!("路径不在工作目录内：{path}"));
        }
        let root = self.root.canonicalize().map_err(|error| {
            format!("cannot open {}: {error}", self.root.display())
        })?;
        let full = root.join(relative);
        let checked = if existing || full.symlink_metadata().is_ok() {
            full.canonicalize()
        } else {
            full.parent()
                .unwrap_or(&root)
                .canonicalize()
                .map(|folder| folder.join(full.file_name().unwrap_or_default()))
        }
        .map_err(|error| format!("cannot open {path}: {error}"))?;
        if !checked.starts_with(&root) {
            return Err(format!("路径不在工作目录内：{path}"));
        }
        Ok(checked)
    }

    /// The text of file `path`, at most `max_bytes` long and UTF-8.
    pub(crate) fn read(
        &self,
        path: &str,
        max_bytes: u64,
    ) -> Result<String, String> {
        let full = self.inside(path, true)?;
        let size = std::fs::metadata(&full)
            .map_err(|error| format!("cannot read {path}: {error}"))?
            .len();
        if size > max_bytes {
            return Err(format!("文件太大（{size} 字节），不能打开"));
        }
        let bytes = std::fs::read(&full)
            .map_err(|error| format!("cannot read {path}: {error}"))?;
        String::from_utf8(bytes)
            .map_err(|_not_text| format!("{path} 不是文本文件"))
    }

    /// Replaces the text of file `path` (its folder must exist).
    pub(crate) fn write(&self, path: &str, text: &str) -> Result<(), String> {
        let full = self.inside(path, false)?;
        std::fs::write(&full, text)
            .map_err(|error| format!("cannot write {path}: {error}"))?;
        tracing::info!("wrote {} bytes to {}", text.len(), full.display());
        Ok(())
    }

    /// `git ls-files`, tracked and untracked but not ignored; `None` when
    /// the folder is not a repository or git is missing.
    fn git(&self) -> Option<Vec<String>> {
        let output = Command::new("git")
            .arg("-C")
            .arg(self.root)
            .args([
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        // `-z` keeps non-ASCII names unquoted.
        Some(
            String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .collect(),
        )
    }

    /// A breadth-first walk of at most [`MAX_WALK`] entries, skipping
    /// hidden folders and `node_modules`.
    fn walk(&self) -> Vec<String> {
        let mut files = Vec::new();
        let mut folders = VecDeque::from([self.root.to_path_buf()]);
        let mut visited = 0;
        while let Some(folder) = folders.pop_front() {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                visited += 1;
                if visited > MAX_WALK {
                    tracing::info!(
                        "listing {} stopped after {} entries",
                        self.root.display(),
                        MAX_WALK
                    );
                    return files;
                }
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if path.is_dir() {
                    if !name.starts_with('.') && name != "node_modules" {
                        folders.push_back(path);
                    }
                } else if let Ok(relative) = path.strip_prefix(self.root) {
                    files.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        files
    }
}

/// How well `path` matches the lowercase `query`: lower is better, `None`
/// for no match. Tiers: name prefix, name contains, path contains, the
/// query's letters in order within the name.
fn tier(path: &str, query: &str) -> Option<u8> {
    let lower = path.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if name.starts_with(query) {
        Some(0)
    } else if name.contains(query) {
        Some(1)
    } else if lower.contains(query) {
        Some(2)
    } else {
        let mut letters = name.chars();
        query
            .chars()
            .all(|wanted| letters.any(|letter| letter == wanted))
            .then_some(3)
    }
}

/// The best [`MAX_MATCHES`] of `files` for `query`, best first; shorter
/// paths first within a tier.
pub(crate) fn best_matches(files: Vec<String>, query: &str) -> Vec<String> {
    let query = query.to_lowercase();
    let mut ranked: Vec<(u8, String)> = files
        .into_iter()
        .filter_map(|path| tier(&path, &query).map(|tier| (tier, path)))
        .collect();
    ranked.sort_by(|(a_tier, a), (b_tier, b)| {
        a_tier
            .cmp(b_tier)
            .then(a.len().cmp(&b.len()))
            .then(a.cmp(b))
    });
    ranked
        .into_iter()
        .take(MAX_MATCHES)
        .map(|(_, path)| path)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{ProjectFiles, best_matches};

    #[test]
    fn matches_rank_by_tier_then_length() {
        let files = [
            "docs/lighthouse-notes.md",
            "src/light.rs",
            "src/flight/plan.rs",
            "assets/twilight.png",
            "src/lgt_helper.rs",
            "README.md",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            best_matches(files, "Light"),
            [
                "src/light.rs",
                "docs/lighthouse-notes.md",
                "assets/twilight.png",
                "src/flight/plan.rs",
            ]
        );
    }

    #[test]
    fn subsequence_is_the_last_resort() {
        let files = ["src/lgt_helper.rs", "src/other.rs"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(best_matches(files, "lgh"), ["src/lgt_helper.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn reads_and_writes_stay_inside_the_root() {
        let base = std::env::temp_dir()
            .join(format!("helm-inside-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(root.join("src")).expect("root");
        std::fs::write(base.join("secret.txt"), "secret")
            .expect("outside file");
        std::os::unix::fs::symlink(
            base.join("secret.txt"),
            root.join("link.txt"),
        )
        .expect("symlink out");
        let files = ProjectFiles::new(&root);
        files.write("src/a.txt", "hello").expect("write inside");
        assert_eq!(files.read("src/a.txt", 100).expect("read inside"), "hello");
        for outside in [
            "../secret.txt",
            "/etc/passwd",
            "src/../../secret.txt",
            "link.txt",
            "",
        ] {
            assert!(files.read(outside, 100).is_err(), "{outside} was read");
        }
        assert!(files.write("../escape.txt", "x").is_err());
        assert!(files.write("link.txt", "x").is_err(), "wrote through link");
        assert_eq!(
            std::fs::read_to_string(base.join("secret.txt")).expect("secret"),
            "secret"
        );
        assert!(files.read("src/a.txt", 2).is_err(), "size limit");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn git_lists_non_ascii_names_plainly() {
        let root = std::env::temp_dir()
            .join(format!("helm-files-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["init", "-q"])
            .status()
            .expect("git runs");
        assert!(status.success());
        std::fs::write(root.join("文档.md"), "").expect("file");
        let files = ProjectFiles::new(&root).git().expect("a repository");
        assert_eq!(files, ["文档.md"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_skips_hidden_folders_and_node_modules() {
        let root = std::env::temp_dir()
            .join(format!("helm-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["src", ".hidden", "node_modules/pkg"] {
            std::fs::create_dir_all(root.join(dir)).expect("dir");
        }
        for file in [
            "src/a.rs",
            ".hidden/b.rs",
            "node_modules/pkg/c.js",
            "top.md",
        ] {
            std::fs::write(root.join(file), "").expect("file");
        }
        let mut files = ProjectFiles::new(&root).walk();
        files.sort();
        assert_eq!(files, ["src/a.rs", "top.md"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
