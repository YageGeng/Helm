//! Tasks: their state machine, the worktree each runs in and the
//! conversation that does the work (`docs/specs/M3-tasks.md` §2).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use helm_protocol::HelmPaths;
use helm_protocol::core::{
    CancelTurn, CoreEvent, FileDiff, FileText, GitCommitted, GitStatus,
    RpcError, SendMessage, StartMode, TaskChanges, TaskRef, UpdateTask,
    WorkDir,
};
use helm_protocol::model::{
    ConversationKind, NewConversation, NewTask, Task, TaskId, TaskStatus,
};
use helm_store::Store;
use tokio::sync::broadcast;

use crate::files::ProjectFiles;
use crate::git::{Repo, WorktreePlan};
use crate::session::Sessions;
use crate::settings::SettingsFile;
use crate::teams::{Teams, led_by};

/// The closing line of a task's first prompt, by mode (Antumi's wording).
const PLAN_ENDING: &str = "请先阅读相关代码，有不清楚的地方先问我，然后给出实现计划；我确认之后再开始修改代码。";
const DIRECT_ENDING: &str = "请先阅读相关代码，按任务要求直接开始实现，不需要另行等待计划确认；操作权限按当前模式处理。做完后运行相关检查和测试，说明结果。";

/// Whether making `id` depend on `depends_on` closes a loop through the
/// dependencies the other tasks already have.
fn closes_cycle(
    id: &TaskId,
    depends_on: &[TaskId],
    existing: &HashMap<TaskId, Vec<TaskId>>,
) -> bool {
    let mut stack: Vec<&TaskId> = depends_on.iter().collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(next) = stack.pop() {
        if next == id {
            return true;
        }
        if seen.insert(next) {
            stack.extend(existing.get(next).into_iter().flatten());
        }
    }
    false
}

/// Runs blocking `work` (git, the disk) off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| {
            RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
        })?
        .map_err(|error| {
            tracing::warn!("a git step failed: {}", error);
            RpcError::new(RpcError::INTERNAL_ERROR, error)
        })
}

/// Every task operation, with what they share.
#[derive(typed_builder::TypedBuilder)]
pub(crate) struct Tasks {
    paths: HelmPaths,
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    /// Runs the tasks' agents.
    sessions: Arc<Sessions>,
    /// Runs the tasks a team carries out.
    teams: Arc<Teams>,
    /// Where worktrees go and whether finished ones are removed.
    settings: Arc<SettingsFile>,
}

impl Tasks {
    /// Tells clients `task` changed and returns it.
    fn changed(&self, task: Task) -> Task {
        let _ = self.events.send(CoreEvent::TaskChanged(task.clone()));
        task
    }

    /// Refuses dependencies that are unknown or would form a loop.
    async fn check_dependencies(
        &self,
        id: Option<&TaskId>,
        depends_on: &[TaskId],
    ) -> Result<(), RpcError> {
        let all = self.store.list_tasks(None).await?;
        let existing: HashMap<TaskId, Vec<TaskId>> = all
            .into_iter()
            .map(|task| (task.id, task.depends_on))
            .collect();
        if let Some(unknown) =
            depends_on.iter().find(|dep| !existing.contains_key(dep))
        {
            return Err(RpcError::refused(format!(
                "依赖的任务 {unknown} 不存在"
            )));
        }
        if let Some(id) = id
            && closes_cycle(id, depends_on, &existing)
        {
            tracing::info!("refused a dependency loop through task {}", id);
            return Err(RpcError::refused("任务依赖不能成环"));
        }
        Ok(())
    }

    /// `task.create`.
    pub(crate) async fn create(&self, new: NewTask) -> Result<Task, RpcError> {
        if new.title.trim().is_empty() {
            return Err(RpcError::refused("任务需要标题"));
        }
        self.check_dependencies(None, &new.depends_on).await?;
        let task = self.store.create_task(new).await?;
        Ok(self.changed(task))
    }

    /// `task.update`: the agent can change only before the task starts.
    pub(crate) async fn update(
        &self,
        update: UpdateTask,
    ) -> Result<Task, RpcError> {
        if update
            .title
            .as_deref()
            .is_some_and(|title| title.trim().is_empty())
        {
            return Err(RpcError::refused("任务需要标题"));
        }
        let task = self.store.existing_task(&update.id).await?;
        if update.agent_id.is_some() && task.status != TaskStatus::Pending {
            return Err(RpcError::refused("任务开始后不能更换 agent"));
        }
        if let Some(depends_on) = &update.depends_on {
            self.check_dependencies(Some(&task.id), depends_on).await?;
        }
        let task = self.store.update_task(&update).await?;
        Ok(self.changed(task))
    }

    /// `task.delete`: the worktree and conversation stay.
    pub(crate) async fn delete(&self, id: TaskId) -> Result<(), RpcError> {
        // A dependent could never start once its dependency is gone.
        if self.store.task_has_dependents(&id).await? {
            tracing::info!("refused deleting task {}: others depend on it", id);
            return Err(RpcError::refused("有其他任务依赖这个任务，不能删除"));
        }
        self.store.delete_task(&id).await?;
        let _ = self.events.send(CoreEvent::TaskDeleted(TaskRef { id }));
        Ok(())
    }

    /// `task.move`: by hand, a task can only be marked done.
    pub(crate) async fn move_to(
        &self,
        id: TaskId,
        status: TaskStatus,
    ) -> Result<Task, RpcError> {
        let task = self.store.existing_task(&id).await?;
        let allowed = status == TaskStatus::Done
            && matches!(
                task.status,
                TaskStatus::Pending | TaskStatus::Running | TaskStatus::Review
            );
        if !allowed {
            tracing::info!(
                "refused moving task {} from {:?} to {:?}",
                id,
                task.status,
                status
            );
            return Err(RpcError::refused("当前状态不能这样移动"));
        }
        let task = self.store.set_task_status(&id, status).await?;
        self.stop_agent(&task).await;
        self.teams.task_ended(&task).await;
        let task = self.changed(task);
        Ok(self.auto_clean(task).await)
    }

    /// With auto-cleaning on, removes the worktree of a task that just
    /// ended, under the rules of `worktree.clean`; a refusal keeps it.
    async fn auto_clean(&self, task: Task) -> Task {
        if !self.settings.current().await.worktree.auto_clean {
            return task;
        }
        match self.clean(task.id.clone()).await {
            Ok(cleaned) => {
                tracing::info!("auto-cleaned the worktree of task {}", task.id);
                cleaned
            }
            Err(error) => {
                tracing::info!(
                    "kept the worktree of task {} on auto-clean: {}",
                    task.id,
                    error
                );
                task
            }
        }
    }

    /// Stops the agent of a task that is over, if one runs.
    async fn stop_agent(&self, task: &Task) {
        if let Some(conversation_id) = &task.conversation_id {
            self.sessions.stop(conversation_id).await;
        }
    }

    /// Whether the task's conversation is in a turn.
    async fn busy(&self, task: &Task) -> Result<bool, RpcError> {
        let Some(conversation_id) = &task.conversation_id else {
            return Ok(false);
        };
        Ok(self
            .store
            .conversation(conversation_id)
            .await?
            .is_some_and(|conversation| conversation.status.is_busy()))
    }

    /// `task.submit`: running → review, between turns.
    pub(crate) async fn submit(&self, id: TaskId) -> Result<Task, RpcError> {
        let task = self.store.existing_task(&id).await?;
        if task.status != TaskStatus::Running {
            return Err(RpcError::refused("只有执行中的任务可以提交验收"));
        }
        if self.busy(&task).await? {
            return Err(RpcError::refused("agent 还在工作，回合结束后再提交"));
        }
        let task = self.store.set_task_status(&id, TaskStatus::Review).await?;
        Ok(self.changed(task))
    }

    /// `task.cancel`: stops the turn, keeps the conversation and worktree.
    pub(crate) async fn cancel(&self, id: TaskId) -> Result<Task, RpcError> {
        let task = self.store.existing_task(&id).await?;
        if matches!(task.status, TaskStatus::Done | TaskStatus::Abandoned) {
            return Err(RpcError::refused("已完成或已取消的任务不能取消"));
        }
        if let Some(conversation_id) = task.conversation_id.clone() {
            self.sessions.cancel(CancelTurn { conversation_id }).await?;
        }
        let task = self
            .store
            .set_task_status(&id, TaskStatus::Abandoned)
            .await?;
        self.stop_agent(&task).await;
        self.teams.task_ended(&task).await;
        let task = self.changed(task);
        Ok(self.auto_clean(task).await)
    }

    /// The worktree the task's conversation works in, if it still exists.
    async fn worktree(
        &self,
        task: &Task,
    ) -> Result<Option<(PathBuf, String)>, RpcError> {
        let Some(conversation_id) = &task.conversation_id else {
            return Ok(None);
        };
        let Some(conversation) =
            self.store.conversation(conversation_id).await?
        else {
            return Ok(None);
        };
        Ok(conversation
            .worktree
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .zip(conversation.branch))
    }

    /// `task.reopen`: back to review while its worktree exists, else to
    /// pending.
    pub(crate) async fn reopen(&self, id: TaskId) -> Result<Task, RpcError> {
        let task = self.store.existing_task(&id).await?;
        if !matches!(task.status, TaskStatus::Done | TaskStatus::Abandoned) {
            return Err(RpcError::refused("只有已完成或已取消的任务可以重开"));
        }
        let status = if self.worktree(&task).await?.is_some() {
            TaskStatus::Review
        } else {
            TaskStatus::Pending
        };
        let task = self.store.set_task_status(&id, status).await?;
        Ok(self.changed(task))
    }

    /// `task.start`: checks, worktree, conversation, `running`, prompt.
    pub(crate) async fn start(
        &self,
        id: TaskId,
        mode: StartMode,
    ) -> Result<Task, RpcError> {
        let task = self.store.existing_task(&id).await?;
        if task.status != TaskStatus::Pending {
            return Err(RpcError::refused("只有未执行的任务可以开始"));
        }
        let project =
            self.store.project(&task.project_id).await?.ok_or_else(|| {
                RpcError::new(
                    RpcError::NOT_FOUND,
                    format!("project {}", task.project_id),
                )
            })?;
        for dep in &task.depends_on {
            let done = self
                .store
                .task(dep)
                .await?
                .is_some_and(|dep| dep.status == TaskStatus::Done);
            if !done {
                return Err(RpcError::refused("依赖的任务还没完成"));
            }
        }
        let team = self.teams.of_task(&task).await?;

        let root = self
            .settings
            .current()
            .await
            .worktree
            .root
            .unwrap_or_else(|| self.paths.worktrees());
        let plan = WorktreePlan::for_task(&task, &root, &project.path);
        let repo_path = project.path.clone();
        if !blocking(move || Ok(Repo::new(&repo_path).is_repo())).await? {
            return Err(RpcError::refused("项目不是 git 仓库"));
        }
        let repo_path = project.path.clone();
        let (worktree, branch) = (plan.path.clone(), plan.branch.clone());
        let commit = blocking(move || {
            let repo = Repo::new(&repo_path);
            let commit = repo.base_commit()?;
            if let Some(parent) = plan.path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    format!("cannot create {}: {error}", parent.display())
                })?;
            }
            repo.add_worktree(&plan.path, &plan.branch, &commit)?;
            Ok(commit)
        })
        .await?;

        let conversation = NewConversation::builder()
            .kind(ConversationKind::Task)
            .project_id(task.project_id.clone())
            .agent_id(task.agent_id.clone())
            .title(task.title.clone())
            .build();
        // A team's task runs as its leader.
        let conversation = match &team {
            Some(team) => led_by(team, conversation),
            None => conversation,
        };
        let started = self
            .store
            .start_task(
                &id,
                conversation,
                &worktree.to_string_lossy(),
                &branch,
                &commit,
            )
            .await;
        let (task, conversation) = match started {
            Ok(started) => started,
            Err(error) => {
                // Undo the worktree so a retry can check the branch out.
                tracing::warn!(
                    "recording the start of task {} failed, removing {}",
                    id,
                    worktree.display()
                );
                let (repo_path, path) = (project.path.clone(), worktree);
                if let Err(undo) = blocking(move || {
                    Repo::new(&repo_path).remove_worktree(&path)
                })
                .await
                {
                    tracing::error!(
                        "removing the worktree of task {} failed: {}",
                        id,
                        undo.message
                    );
                }
                return Err(error.into());
            }
        };
        tracing::info!(
            "task {} started in {} on {}",
            id,
            worktree.display(),
            branch
        );
        // Recorded before the first prompt, which briefs the leader on
        // it, and before clients hear of the start and ask for it.
        if let Some(team) = &team {
            self.teams.begin(&task, team, &conversation.id).await?;
        }
        let task = self.changed(task);

        let ending = match mode {
            StartMode::Plan => PLAN_ENDING,
            StartMode::Direct => DIRECT_ENDING,
        };
        let prompt = if task.body.trim().is_empty() {
            format!("{}\n\n{ending}", task.title)
        } else {
            format!("{}\n\n{}\n\n{ending}", task.title, task.body)
        };
        // The task has started even if the agent cannot: the user sees the
        // failure in its conversation and can send again there.
        if let Err(error) = self
            .sessions
            .send(
                SendMessage::builder()
                    .conversation_id(conversation.id)
                    .text(prompt)
                    .build(),
            )
            .await
        {
            tracing::warn!(
                "the first prompt of task {} failed: {}",
                id,
                error.message
            );
        }
        Ok(task)
    }

    /// Where a task's changes are read: the folder, the commit they count
    /// from, and the branch they go to (`None` for the worktree's own
    /// files, uncommitted work included).
    async fn diff_ends(
        &self,
        task: &Task,
    ) -> Result<(PathBuf, String, Option<String>), RpcError> {
        let Some(start) = task.start_commit.clone() else {
            return Err(RpcError::refused("任务还没开始，没有改动"));
        };
        let (folder, to) = match self.worktree(task).await? {
            Some((worktree, _)) => (worktree, None),
            None => {
                // The worktree was cleaned: read the kept branch instead.
                let branch = match &task.conversation_id {
                    Some(id) => self
                        .store
                        .conversation(id)
                        .await?
                        .and_then(|c| c.branch),
                    None => None,
                };
                let Some(branch) = branch else {
                    return Err(RpcError::refused("任务的分支不存在"));
                };
                let project =
                    self.store.project(&task.project_id).await?.ok_or_else(
                        || {
                            RpcError::new(
                                RpcError::NOT_FOUND,
                                format!("project {}", task.project_id),
                            )
                        },
                    )?;
                (project.path, Some(branch))
            }
        };
        let (path, head) = (folder.clone(), to.clone());
        let base = blocking(move || {
            Repo::new(&path)
                .merge_base(&start, head.as_deref().unwrap_or("HEAD"))
        })
        .await?;
        Ok((folder, base, to))
    }

    /// `task.changes`: the files the task changed since it started.
    pub(crate) async fn changes(
        &self,
        id: TaskId,
    ) -> Result<TaskChanges, RpcError> {
        let task = self.store.existing_task(&id).await?;
        let (folder, base, to) = self.diff_ends(&task).await?;
        let since = base.clone();
        let files =
            blocking(move || Repo::new(&folder).changes(&since, to.as_deref()))
                .await?;
        tracing::info!("task {} changed {} files", id, files.len());
        Ok(TaskChanges { id, base, files })
    }

    /// `task.diff`: one changed file's patch, cut at
    /// [`FileDiff::MAX_BYTES`].
    pub(crate) async fn diff(
        &self,
        id: TaskId,
        path: String,
    ) -> Result<FileDiff, RpcError> {
        let task = self.store.existing_task(&id).await?;
        let (folder, base, to) = self.diff_ends(&task).await?;
        let wanted = path.clone();
        let patch = blocking(move || {
            let repo = Repo::new(&folder);
            let file = repo
                .changes(&base, to.as_deref())?
                .into_iter()
                .find(|file| file.path == wanted)
                .ok_or_else(|| format!("no change to {wanted}"))?;
            repo.file_diff(&base, to.as_deref(), &file)
        })
        .await?;
        let truncated = patch.len() > FileDiff::MAX_BYTES;
        let patch = if truncated {
            // Cut at the last character that ends within the limit.
            let end = patch
                .char_indices()
                .map(|(at, c)| at + c.len_utf8())
                .take_while(|&end| end <= FileDiff::MAX_BYTES)
                .last()
                .unwrap_or(0);
            patch.get(..end).unwrap_or_default().to_owned()
        } else {
            patch
        };
        Ok(FileDiff {
            path,
            patch,
            truncated,
        })
    }

    /// The folder `dir` names: a task's worktree while it exists, else its
    /// project's folder; or a project's folder.
    pub(crate) async fn work_dir(
        &self,
        dir: &WorkDir,
    ) -> Result<PathBuf, RpcError> {
        let project_id = match (&dir.task_id, &dir.project_id) {
            (Some(task_id), _) => {
                let task = self.store.existing_task(task_id).await?;
                if let Some((worktree, _)) = self.worktree(&task).await? {
                    return Ok(worktree);
                }
                task.project_id
            }
            (None, Some(project_id)) => project_id.clone(),
            (None, None) => return Err(RpcError::refused("没有工作目录")),
        };
        let project =
            self.store.project(&project_id).await?.ok_or_else(|| {
                RpcError::new(
                    RpcError::NOT_FOUND,
                    format!("project {project_id}"),
                )
            })?;
        Ok(project.path)
    }

    /// `fs.list`: the folder's files.
    pub(crate) async fn list_files(
        &self,
        dir: &WorkDir,
    ) -> Result<Vec<String>, RpcError> {
        let root = self.work_dir(dir).await?;
        blocking(move || {
            let mut files = ProjectFiles::new(&root).list();
            files.sort();
            files.dedup();
            Ok(files)
        })
        .await
    }

    /// `fs.read`: a text file of the folder; refusals are the user's to
    /// read.
    pub(crate) async fn read_file(
        &self,
        dir: &WorkDir,
        path: String,
    ) -> Result<FileText, RpcError> {
        let root = self.work_dir(dir).await?;
        let wanted = path.clone();
        let text = tokio::task::spawn_blocking(move || {
            ProjectFiles::new(&root).read(&wanted, FileText::MAX_BYTES)
        })
        .await
        .map_err(|error| {
            RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
        })?
        .map_err(RpcError::refused)?;
        Ok(FileText { path, text })
    }

    /// `fs.write`: replaces a text file of the folder.
    pub(crate) async fn write_file(
        &self,
        dir: &WorkDir,
        path: String,
        text: String,
    ) -> Result<(), RpcError> {
        let root = self.work_dir(dir).await?;
        tokio::task::spawn_blocking(move || {
            ProjectFiles::new(&root).write(&path, &text)
        })
        .await
        .map_err(|error| {
            RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
        })?
        .map_err(RpcError::refused)
    }

    /// `git.status`.
    pub(crate) async fn git_status(
        &self,
        dir: &WorkDir,
    ) -> Result<GitStatus, RpcError> {
        let root = self.work_dir(dir).await?;
        blocking(move || Repo::new(&root).status()).await
    }

    /// `git.commit`: everything, with `message`.
    pub(crate) async fn git_commit(
        &self,
        dir: &WorkDir,
        message: String,
    ) -> Result<GitCommitted, RpcError> {
        if message.trim().is_empty() {
            return Err(RpcError::refused("提交信息不能为空"));
        }
        let root = self.work_dir(dir).await?;
        let commit =
            blocking(move || Repo::new(&root).commit_all(message.trim()))
                .await?;
        Ok(GitCommitted { commit })
    }

    /// `worktree.clean`: removes a finished task's worktree only when
    /// nothing in it can be lost; never forced, the branch stays.
    pub(crate) async fn clean(&self, id: TaskId) -> Result<Task, RpcError> {
        let task = self.store.existing_task(&id).await?;
        if !matches!(task.status, TaskStatus::Done | TaskStatus::Abandoned) {
            return Err(RpcError::refused(
                "只有已完成或已取消的任务可以清理 worktree",
            ));
        }
        if self.busy(&task).await? {
            return Err(RpcError::refused("agent 还在工作，不能清理"));
        }
        self.stop_agent(&task).await;
        let Some((worktree, branch)) = self.worktree(&task).await? else {
            return Err(RpcError::refused("这个任务没有 worktree"));
        };
        let project =
            self.store.project(&task.project_id).await?.ok_or_else(|| {
                RpcError::new(
                    RpcError::NOT_FOUND,
                    format!("project {}", task.project_id),
                )
            })?;
        let (path, own_branch) = (worktree.clone(), branch.clone());
        let risk = blocking(move || Repo::new(&path).removal_risk(&own_branch))
            .await?;
        if let Some(risk) = risk {
            tracing::info!("kept the worktree of task {}: {}", id, risk);
            return Err(RpcError::refused(risk));
        }
        let path = worktree.clone();
        blocking(move || {
            Repo::new(&project.path).remove_worktree(&path)?;
            // Drop the per-task folder once nothing else is in it.
            if let Some(parent) = path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
            Ok(())
        })
        .await?;
        if let Some(conversation_id) = &task.conversation_id {
            self.store
                .set_conversation_worktree(conversation_id, None, &branch)
                .await?;
        }
        Ok(self.changed(task))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use helm_protocol::model::TaskId;

    use super::closes_cycle;

    /// A task id.
    fn id(name: &str) -> TaskId {
        TaskId(name.to_owned())
    }

    #[test]
    fn dependency_loops_are_found_through_other_tasks() {
        let existing = HashMap::from([
            (id("a"), vec![]),
            (id("b"), vec![id("a")]),
            (id("c"), vec![id("b")]),
        ]);
        assert!(closes_cycle(&id("a"), &[id("c")], &existing));
        assert!(closes_cycle(&id("a"), &[id("a")], &existing));
        assert!(!closes_cycle(&id("c"), &[id("a")], &existing));
    }
}
