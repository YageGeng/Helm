//! Tasks through the core's WebSocket with the real `codex-acp`: the
//! state machine, a worktree per task and the rules for removing it
//! (`docs/specs/M3-tasks.md` §2.6).
//!
//! Needs git, the network (npx fetches the adapter) and a Codex login.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    ChangeKind, CleanWorktree, ClientKind, CoreEndpoint, CoreEvent, FileDiff,
    GetTaskChanges, GetTaskDiff, ListConversations, MoveTask,
    RespondPermission, StartMode, StartTask, SubmitTask, UpdateTask,
};
use helm_protocol::model::{
    ChatContent, ConversationId, NewProject, NewTask, TaskStatus, TurnEnd,
};
use helm_protocol::settings::{SetSettings, WorktreeSettings};
use helm_store::Store;
use tokio::sync::oneshot;

/// Longest the agent's turn may take.
const TURN: Duration = Duration::from_secs(240);

/// Runs `git` in `dir` and returns its output; the test fails if it fails.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Waits for the turn of `conversation_id` to end, allowing whatever the
/// agent asks for.
async fn finish_turn(
    client: &CoreClient,
    notifications: &mut tokio::sync::mpsc::UnboundedReceiver<
        helm_protocol::core::RpcNotification,
    >,
    conversation_id: &ConversationId,
) -> TurnEnd {
    let turn = async {
        loop {
            let notification =
                notifications.recv().await.expect("core stays connected");
            let Ok(CoreEvent::ChatItem(item)) =
                CoreEvent::try_from(notification)
            else {
                continue;
            };
            if &item.conversation_id != conversation_id {
                continue;
            }
            match ChatContent::try_from(&item) {
                Ok(ChatContent::Permission(request))
                    if request.outcome.is_none() =>
                {
                    let allow = request
                        .options
                        .iter()
                        .find(|choice| choice.kind.starts_with("allow"))
                        .map(|choice| choice.option_id.clone());
                    client
                        .call(RespondPermission {
                            conversation_id: conversation_id.clone(),
                            request_id: request.request_id.clone(),
                            option_id: allow,
                        })
                        .await
                        .expect("permission answered");
                }
                Ok(ChatContent::TurnEnd(end)) => return end,
                _ => {}
            }
        }
    };
    tokio::time::timeout(TURN, turn)
        .await
        .expect("the agent finished in time")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_runs_in_its_own_worktree() {
    // `RUST_LOG=helm_core=info` shows the task's lifecycle.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let home = std::env::temp_dir()
        .join(format!("helm-core-tasks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let repo = home.join("shop");
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "user.name", "Helm test"]);
    std::fs::write(repo.join("README.md"), "shop\n").expect("readme");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let paths = HelmPaths::new(home.clone());

    let daemon = Server::bind(&paths.daemon_socket(), "test")
        .await
        .expect("daemon binds");
    let (stop_daemon, daemon_stopped) = oneshot::channel::<()>();
    let daemon_served = tokio::spawn(daemon.run(async {
        let _ = daemon_stopped.await;
    }));
    let server = CoreServer::bind(&paths, "test").await.expect("core binds");
    let store = Store::open(&paths.database()).await.expect("store opens");
    let (stop_core, core_stopped) = oneshot::channel::<()>();
    let core_served = tokio::spawn(server.run(store, async {
        let _ = core_stopped.await;
    }));

    let bytes = std::fs::read(paths.core_file()).expect("core.json");
    let endpoint: CoreEndpoint =
        serde_json::from_slice(&bytes).expect("core.json parses");
    let (client, mut notifications) =
        CoreClient::connect(&endpoint, ClientKind::Desktop)
            .await
            .expect("client connects");
    let project = client
        .call(NewProject {
            path: repo.clone(),
            name: "shop".into(),
            color: None,
        })
        .await
        .expect("project");

    // 1. Dependencies: a loop is refused, and so is starting a task whose
    //    dependency is not done.
    let hello = client
        .call(
            NewTask::builder()
                .project_id(project.id.clone())
                .title("Create hello.txt")
                .body("Create a file named hello.txt containing the single word hello. Do not commit.")
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .expect("task");
    let after = client
        .call(
            NewTask::builder()
                .project_id(project.id.clone())
                .title("After hello")
                .agent_id("codex-acp")
                .depends_on(vec![hello.id.clone()])
                .build(),
        )
        .await
        .expect("dependent task");
    let looped = client
        .call(
            UpdateTask::builder()
                .id(hello.id.clone())
                .depends_on(vec![after.id.clone()])
                .build(),
        )
        .await
        .expect_err("a loop is refused");
    assert!(looped.to_string().contains("成环"), "{looped}");
    let blocked = client
        .call(StartTask {
            id: after.id.clone(),
            mode: StartMode::Direct,
        })
        .await
        .expect_err("an unfinished dependency blocks");
    assert!(blocked.to_string().contains("依赖"), "{blocked}");

    // 2. Start: running, a conversation in a worktree on a new branch, and
    //    the agent's file lands there and not in the main checkout.
    let started = client
        .call(StartTask {
            id: hello.id.clone(),
            mode: StartMode::Direct,
        })
        .await
        .expect("task starts");
    assert_eq!(started.status, TaskStatus::Running);
    let conversation_id: ConversationId =
        started.conversation_id.clone().expect("a conversation");
    let conversations = client
        .call(ListConversations {
            project_id: Some(project.id.clone()),
        })
        .await
        .expect("conversations");
    let conversation = conversations
        .into_iter()
        .find(|c| c.id == conversation_id)
        .expect("the task's conversation is listed");
    let worktree = std::path::PathBuf::from(
        conversation.worktree.clone().expect("a worktree"),
    );
    let branch = conversation.branch.clone().expect("a branch");
    assert!(branch.starts_with("helm/"), "{branch}");
    assert!(worktree.starts_with(paths.worktrees()), "{worktree:?}");
    assert_eq!(git(&worktree, &["branch", "--show-current"]), branch);

    let end = finish_turn(&client, &mut notifications, &conversation_id).await;
    assert!(
        worktree.join("hello.txt").exists(),
        "the agent wrote hello.txt in the worktree ({end:?})"
    );
    assert!(
        !repo.join("hello.txt").exists(),
        "the main checkout is untouched"
    );

    // Changes: the agent's untracked file and an edit, with their diffs.
    std::fs::write(worktree.join("README.md"), "shop\nby helm\n")
        .expect("edit");
    let changes = client
        .call(GetTaskChanges {
            id: hello.id.clone(),
        })
        .await
        .expect("changes");
    let kinds: Vec<_> = changes
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("README.md", ChangeKind::Modified),
            ("hello.txt", ChangeKind::Untracked)
        ]
    );
    let readme = changes.files.first().expect("readme changed");
    assert_eq!((readme.additions, readme.deletions), (Some(1), Some(0)));
    let diff = |path: &str| GetTaskDiff {
        id: hello.id.clone(),
        path: path.to_owned(),
    };
    let untracked = client
        .call(diff("hello.txt"))
        .await
        .expect("untracked diff");
    assert!(untracked.patch.contains("+hello"), "{}", untracked.patch);
    let edited = client.call(diff("README.md")).await.expect("edit diff");
    assert!(edited.patch.contains("+by helm"), "{}", edited.patch);
    assert!(!edited.truncated);
    // A huge diff is cut within the limit, on a character boundary.
    std::fs::write(worktree.join("big.txt"), "é\n".repeat(200_000))
        .expect("big");
    let big = client.call(diff("big.txt")).await.expect("big diff");
    assert!(big.truncated);
    assert!(big.patch.len() <= FileDiff::MAX_BYTES);
    assert!(big.patch.len() > FileDiff::MAX_BYTES - 4);
    std::fs::remove_file(worktree.join("big.txt")).expect("big removed");

    // 3. Only `done` is a manual move; submitting goes to review.
    let moved = client
        .call(MoveTask {
            id: hello.id.clone(),
            status: TaskStatus::Pending,
        })
        .await
        .expect_err("running → pending is refused");
    assert!(moved.to_string().contains("不能这样移动"), "{moved}");
    let review = client
        .call(SubmitTask {
            id: hello.id.clone(),
        })
        .await
        .expect("submitted");
    assert_eq!(review.status, TaskStatus::Review);

    // 4. Cleaning keeps anything that could be lost.
    let clean = || CleanWorktree {
        task_id: hello.id.clone(),
    };
    let unfinished = client.call(clean()).await.expect_err("not done yet");
    assert!(unfinished.to_string().contains("已完成"), "{unfinished}");
    client
        .call(MoveTask {
            id: hello.id.clone(),
            status: TaskStatus::Done,
        })
        .await
        .expect("done");
    let dirty = client.call(clean()).await.expect_err("uncommitted work");
    assert!(dirty.to_string().contains("未提交"), "{dirty}");
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "hello"]);
    let committed = client
        .call(GetTaskChanges {
            id: hello.id.clone(),
        })
        .await
        .expect("committed changes");
    assert!(
        committed
            .files
            .iter()
            .any(|f| f.path == "hello.txt" && f.kind == ChangeKind::Added),
        "{committed:?}"
    );
    let unmerged = client.call(clean()).await.expect_err("unmerged commits");
    assert!(unmerged.to_string().contains("没合并"), "{unmerged}");
    git(&repo, &["merge", "-q", "--ff-only", &branch]);
    client.call(clean()).await.expect("merged work is cleaned");
    assert!(!worktree.exists(), "the worktree folder is gone");
    let kept = client
        .call(GetTaskChanges {
            id: hello.id.clone(),
        })
        .await
        .expect("changes read from the kept branch");
    assert_eq!(kept.files.len(), 2, "{kept:?}");
    let from_branch =
        client.call(diff("hello.txt")).await.expect("branch diff");
    assert!(
        from_branch.patch.contains("+hello"),
        "{}",
        from_branch.patch
    );
    assert_eq!(
        git(&repo, &["branch", "--list", &branch])
            .trim_start_matches(['*', ' ']),
        branch,
        "the branch is kept"
    );

    // 5. With a worktree folder set and auto-cleaning on, a task that
    //    ends with nothing to lose takes its worktree away by itself.
    let trees = home.join("trees");
    client
        .call(SetSettings {
            worktree: Some(WorktreeSettings {
                root: Some(trees.clone()),
                auto_clean: true,
            }),
            ..SetSettings::default()
        })
        .await
        .expect("worktree settings");
    client
        .call(
            UpdateTask::builder()
                .id(after.id.clone())
                .body("Reply with the single word ok. Do not run any command and do not change any file.")
                .build(),
        )
        .await
        .expect("quiet task");
    let started = client
        .call(StartTask {
            id: after.id.clone(),
            mode: StartMode::Direct,
        })
        .await
        .expect("dependent task starts");
    let quiet_id = started.conversation_id.clone().expect("a conversation");
    let quiet = client
        .call(ListConversations {
            project_id: Some(project.id.clone()),
        })
        .await
        .expect("conversations")
        .into_iter()
        .find(|c| c.id == quiet_id)
        .expect("listed");
    let quiet_tree =
        std::path::PathBuf::from(quiet.worktree.expect("a worktree"));
    assert!(quiet_tree.starts_with(&trees), "{quiet_tree:?}");
    finish_turn(&client, &mut notifications, &quiet_id).await;
    assert!(quiet_tree.exists(), "kept while the task runs");
    client
        .call(MoveTask {
            id: after.id.clone(),
            status: TaskStatus::Done,
        })
        .await
        .expect("done");
    assert!(!quiet_tree.exists(), "auto-cleaned once done");

    drop(client);
    let _ = stop_core.send(());
    core_served.await.expect("core task ends");
    let _ = stop_daemon.send(());
    daemon_served.await.expect("daemon task ends");
    let _ = std::fs::remove_dir_all(&home);
}
