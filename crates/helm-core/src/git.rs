//! The git a task needs: its worktree, created from a base and removed only
//! when nothing in it can be lost (`docs/specs/M3-tasks.md` §2.3–2.4).
//! Every call is blocking; callers run it off the async threads.

use std::path::{Path, PathBuf};
use std::process::Command;

use helm_protocol::core::{ChangeKind, ChangedFile, GitStatus};
use helm_protocol::model::Task;

/// A repository or worktree folder.
pub(crate) struct Repo<'a> {
    path: &'a Path,
}

impl<'a> Repo<'a> {
    /// The repository at `path`.
    pub(crate) fn new(path: &'a Path) -> Self {
        Self { path }
    }

    /// Runs `git -C <path> <args>`; its trimmed output, or why it failed.
    fn git(&self, args: &[&str]) -> Result<String, String> {
        self.git_exiting(args, &[0])
            .map(|output| output.trim().to_owned())
    }

    /// Runs `git -C <path> <args>`, taking any exit code in `ok` as
    /// success; its untrimmed output, or why it failed.
    fn git_exiting(&self, args: &[&str], ok: &[i32]) -> Result<String, String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(self.path)
            .args(args)
            .output()
            .map_err(|error| format!("cannot run git: {error}"))?;
        if !output.status.code().is_some_and(|code| ok.contains(&code)) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(
                "git {} in {} failed: {}",
                args.join(" "),
                self.path.display(),
                stderr.trim()
            );
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                stderr.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Whether the folder is in a git work tree.
    pub(crate) fn is_repo(&self) -> bool {
        self.git(&["rev-parse", "--is-inside-work-tree"])
            .is_ok_and(|answer| answer == "true")
    }

    /// The commit a task starts from: `origin/HEAD` when the repository
    /// has one, else its own `HEAD`.
    pub(crate) fn base_commit(&self) -> Result<String, String> {
        self.git(&["rev-parse", "--verify", "--quiet", "origin/HEAD^{commit}"])
            .or_else(|_| self.git(&["rev-parse", "--verify", "HEAD^{commit}"]))
    }

    /// Adds a worktree at `path` on `branch`: a new branch at `commit`, or
    /// the branch as it is when it already exists.
    pub(crate) fn add_worktree(
        &self,
        path: &Path,
        branch: &str,
        commit: &str,
    ) -> Result<(), String> {
        let path = path.to_string_lossy();
        let exists = self
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .is_ok();
        if exists {
            self.git(&["worktree", "add", &path, branch])?;
        } else {
            self.git(&[
                "worktree",
                "add",
                "--no-track",
                "-b",
                branch,
                &path,
                commit,
            ])?;
        }
        tracing::info!("added worktree {} on {}", path, branch);
        Ok(())
    }

    /// Why the worktree here may not be removed, if anything: uncommitted
    /// changes, or a `HEAD` no ref but `own_branch` holds.
    pub(crate) fn removal_risk(
        &self,
        own_branch: &str,
    ) -> Result<Option<&'static str>, String> {
        if !self.git(&["status", "--porcelain"])?.is_empty() {
            return Ok(Some("worktree 里有未提交的改动"));
        }
        let own = format!("refs/heads/{own_branch}");
        let holders = self.git(&[
            "for-each-ref",
            "--contains",
            "HEAD",
            "--format=%(refname)",
        ])?;
        if !holders.lines().any(|holder| holder != own) {
            return Ok(Some("worktree 里有还没合并到其他分支的提交"));
        }
        Ok(None)
    }

    /// The newest commit both `a` and `b` hold.
    pub(crate) fn merge_base(
        &self,
        a: &str,
        b: &str,
    ) -> Result<String, String> {
        self.git(&["merge-base", a, b])
    }

    /// The files changed between `base` and `to` (a branch), or between
    /// `base` and the working tree with untracked files when `to` is
    /// `None`; sorted by path.
    pub(crate) fn changes(
        &self,
        base: &str,
        to: Option<&str>,
    ) -> Result<Vec<ChangedFile>, String> {
        let range: Vec<&str> = std::iter::once(base).chain(to).collect();
        let diff = |format: &str| {
            let mut args = vec!["diff", format, "-z", "-M"];
            args.extend(&range);
            self.git_exiting(&args, &[0])
        };
        let mut files =
            parse_changes(&diff("--name-status")?, &diff("--numstat")?);
        if to.is_none() {
            let untracked = self.git_exiting(
                &["ls-files", "--others", "--exclude-standard", "-z"],
                &[0],
            )?;
            files.extend(
                untracked.split('\0').filter(|path| !path.is_empty()).map(
                    |path| {
                        ChangedFile::builder()
                            .path(path)
                            .kind(ChangeKind::Untracked)
                            .build()
                    },
                ),
            );
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// The unified diff of one changed file, between the same ends as
    /// [`Self::changes`].
    pub(crate) fn file_diff(
        &self,
        base: &str,
        to: Option<&str>,
        file: &ChangedFile,
    ) -> Result<String, String> {
        if file.kind == ChangeKind::Untracked {
            // `--no-index` exits 1 when the files differ, which they do.
            return self.git_exiting(
                &["diff", "--no-index", "--", "/dev/null", &file.path],
                &[0, 1],
            );
        }
        let mut args = vec!["diff", "-M", base];
        args.extend(to);
        args.push("--");
        args.extend(file.old_path.as_deref());
        args.push(&file.path);
        self.git_exiting(&args, &[0])
    }

    /// The branch, how far it is from its upstream, and the uncommitted
    /// changes.
    pub(crate) fn status(&self) -> Result<GitStatus, String> {
        // Exits 1 on a detached HEAD, leaving no branch.
        let branch = self
            .git_exiting(&["symbolic-ref", "--short", "-q", "HEAD"], &[0, 1])?
            .trim()
            .to_owned();
        // "<behind>\t<ahead>"; exits 128 without an upstream, which is 0
        // and 0 and no failure.
        let (behind, ahead) = self
            .git_exiting(
                &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
                &[0, 128],
            )
            .ok()
            .and_then(|counts| {
                let (behind, ahead) = counts.trim().split_once('\t')?;
                Some((behind.parse().ok()?, ahead.parse().ok()?))
            })
            .unwrap_or((0, 0));
        Ok(GitStatus::builder()
            .branch((!branch.is_empty()).then_some(branch))
            .ahead(ahead)
            .behind(behind)
            .files(self.changes("HEAD", None)?)
            .build())
    }

    /// Stages everything and commits it with `message`; the new commit.
    pub(crate) fn commit_all(&self, message: &str) -> Result<String, String> {
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-q", "-m", message])?;
        let commit = self.git(&["rev-parse", "HEAD"])?;
        tracing::info!("committed {} in {}", commit, self.path.display());
        Ok(commit)
    }

    /// Removes the worktree at `path` from this repository, never forced;
    /// the branch stays.
    pub(crate) fn remove_worktree(&self, path: &Path) -> Result<(), String> {
        self.git(&["worktree", "remove", &path.to_string_lossy()])?;
        tracing::info!("removed worktree {}", path.display());
        Ok(())
    }
}

/// Joins `git diff --name-status -z -M` and `--numstat -z -M` output into
/// changed files.
fn parse_changes(name_status: &str, numstat: &str) -> Vec<ChangedFile> {
    // Line counts by new path; `-` (binary) counts as unknown.
    let mut counts = std::collections::HashMap::new();
    let mut tokens = numstat.split('\0');
    while let Some(record) = tokens.next() {
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        // A rename leaves the path empty and gives old and new after it.
        let path = if path.is_empty() {
            tokens.next();
            tokens.next().unwrap_or_default()
        } else {
            path
        };
        counts.insert(
            path.to_owned(),
            (added.parse().ok(), removed.parse().ok()),
        );
    }

    let mut files = Vec::new();
    let mut tokens = name_status.split('\0').filter(|token| !token.is_empty());
    while let Some(status) = tokens.next() {
        let (kind, old_path) = match status.chars().next() {
            Some('A') => (ChangeKind::Added, None),
            Some('D') => (ChangeKind::Deleted, None),
            Some('R' | 'C') => (ChangeKind::Renamed, tokens.next()),
            _ => (ChangeKind::Modified, None),
        };
        let Some(path) = tokens.next() else {
            break;
        };
        let (additions, deletions) =
            counts.get(path).copied().unwrap_or_default();
        files.push(
            ChangedFile::builder()
                .path(path)
                .kind(kind)
                .additions(additions)
                .deletions(deletions)
                .build(),
        );
        if let (Some(old), Some(file)) = (old_path, files.last_mut()) {
            file.old_path = Some(old.to_owned());
        }
    }
    files
}

/// Where and on which branch a task's worktree goes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorktreePlan {
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
}

impl WorktreePlan {
    /// `<root>/<id8>/<repo name>` (with `-2`, `-3`... when taken) on
    /// `helm/<id8>[-<slug>]`.
    pub(crate) fn for_task(task: &Task, root: &Path, repo: &Path) -> Self {
        let short: String = task
            .id
            .0
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(8)
            .collect();
        let slug = Self::slug(&task.title);
        let branch = if slug.is_empty() {
            format!("helm/{short}")
        } else {
            format!("helm/{short}-{slug}")
        };
        let name = repo.file_name().map_or_else(
            || "repo".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        let folder = root.join(&short);
        let path = std::iter::once(folder.join(&name))
            .chain((2..).map(|n| folder.join(format!("{name}-{n}"))))
            .find(|candidate| !candidate.exists())
            .unwrap_or_else(|| folder.join(&name));
        Self { path, branch }
    }

    /// The title lowercased, runs of anything but `[a-z0-9]` as one `-`,
    /// cut to 40 characters.
    fn slug(title: &str) -> String {
        let mut slug = String::new();
        for c in title.to_lowercase().chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                slug.push(c);
            } else if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
        }
        let cut: String = slug.chars().take(40).collect();
        cut.trim_end_matches('-').to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use helm_protocol::model::{ProjectId, Task, TaskId, TaskStatus};

    use helm_protocol::core::ChangeKind;

    use super::{WorktreePlan, parse_changes};

    #[test]
    fn name_status_and_numstat_join_by_path() {
        let name_status =
            "M\0src/a.rs\0R087\0old.md\0new.md\0A\0logo.png\0D\0gone.txt\0";
        let numstat = "3\t1\tsrc/a.rs\0".to_owned()
            + "2\t2\t\0old.md\0new.md\0-\t-\tlogo.png\0"
            + "0\t4\tgone.txt\0";
        let files = parse_changes(name_status, &numstat);
        let summary: Vec<_> = files
            .iter()
            .map(|f| {
                (
                    f.path.as_str(),
                    f.kind,
                    f.additions,
                    f.deletions,
                    f.old_path.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("src/a.rs", ChangeKind::Modified, Some(3), Some(1), None),
                (
                    "new.md",
                    ChangeKind::Renamed,
                    Some(2),
                    Some(2),
                    Some("old.md")
                ),
                ("logo.png", ChangeKind::Added, None, None, None),
                ("gone.txt", ChangeKind::Deleted, Some(0), Some(4), None),
            ]
        );
    }

    /// A task titled `title` with a known id.
    fn task(title: &str) -> Task {
        Task::builder()
            .id(TaskId("0a1b2c3d-4e5f-6789-abcd-ef0123456789".to_owned()))
            .project_id(ProjectId("p".to_owned()))
            .title(title.to_owned())
            .body(String::new())
            .status(TaskStatus::Pending)
            .agent_id("codex-acp".to_owned())
            .depends_on(Vec::new())
            .created_at(0)
            .updated_at(0)
            .build()
    }

    #[test]
    fn branch_names_carry_a_short_id_and_an_ascii_slug() {
        let root = Path::new("/nonexistent/worktrees");
        let repo = Path::new("/src/shop");
        let plan = WorktreePlan::for_task(
            &task("Fix Order list: paging!"),
            root,
            repo,
        );
        assert_eq!(plan.branch, "helm/0a1b2c3d-fix-order-list-paging");
        assert_eq!(plan.path, root.join("0a1b2c3d/shop"));
        let chinese = WorktreePlan::for_task(&task("修复分页"), root, repo);
        assert_eq!(chinese.branch, "helm/0a1b2c3d");
        let long =
            WorktreePlan::for_task(&task(&"word ".repeat(20)), root, repo);
        assert!(long.branch.len() <= "helm/0a1b2c3d-".len() + 40);
        assert!(!long.branch.ends_with('-'));
    }

    #[test]
    fn taken_paths_get_a_number() {
        let root = std::env::temp_dir()
            .join(format!("helm-plan-{}", std::process::id()));
        std::fs::create_dir_all(root.join("0a1b2c3d/shop"))
            .expect("taken path");
        let plan =
            WorktreePlan::for_task(&task("x"), &root, Path::new("/src/shop"));
        assert_eq!(plan.path, root.join("0a1b2c3d/shop-2"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
