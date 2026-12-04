//! The workbench methods through the core's WebSocket with a real daemon:
//! files, git and a shell in a pseudo-terminal (`docs/specs/M3-tasks.md`
//! §5). Needs git and a shell; no agent.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    ChangeKind, ClientKind, CloseTerminal, CoreEndpoint, CoreEvent,
    GetGitStatus, GitCommit, ListDirFiles, OpenTerminal, ReadFile,
    ResizeTerminal, WorkDir, WriteFile, WriteTerminal,
};
use helm_protocol::model::{NewProject, NewTask};
use helm_store::Store;
use tokio::sync::oneshot;

/// How long the shell may take to answer.
const SHELL: Duration = Duration::from_secs(10);

/// Runs `git` in `dir`; the test fails if it fails.
fn git(dir: &Path, args: &[&str]) {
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
}

#[tokio::test(flavor = "multi_thread")]
async fn files_git_and_a_terminal_in_a_project() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let home = std::env::temp_dir()
        .join(format!("helm-core-workbench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let repo = home.join("shop");
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "user.name", "Helm test"]);
    std::fs::write(repo.join("README.md"), "shop\n").expect("readme");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    std::fs::write(home.join("secret.txt"), "secret").expect("outside");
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
    let dir = WorkDir {
        task_id: None,
        project_id: Some(project.id.clone()),
    };

    // Files: listed, read, written; nothing outside the folder.
    let files = client
        .call(ListDirFiles { dir: dir.clone() })
        .await
        .expect("files");
    assert_eq!(files, ["README.md"]);
    client
        .call(WriteFile {
            dir: dir.clone(),
            path: "README.md".into(),
            text: "shop\nedited\n".into(),
        })
        .await
        .expect("written");
    let read = client
        .call(ReadFile {
            dir: dir.clone(),
            path: "README.md".into(),
        })
        .await
        .expect("read");
    assert_eq!(read.text, "shop\nedited\n");
    for outside in ["../secret.txt", "/etc/passwd"] {
        let refused = client
            .call(ReadFile {
                dir: dir.clone(),
                path: outside.into(),
            })
            .await
            .expect_err("outside the folder");
        assert!(refused.to_string().contains("不在工作目录内"), "{refused}");
    }
    // A pending task works in its project's folder.
    let task = client
        .call(
            NewTask::builder()
                .project_id(project.id.clone())
                .title("t")
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .expect("task");
    let by_task = client
        .call(ListDirFiles {
            dir: WorkDir {
                task_id: Some(task.id),
                project_id: None,
            },
        })
        .await
        .expect("task files");
    assert_eq!(by_task, files);

    // Git: the edit shows; an empty message is refused; a commit clears it.
    let status = client
        .call(GetGitStatus { dir: dir.clone() })
        .await
        .expect("status");
    assert_eq!(status.branch.as_deref(), Some("main"));
    let kinds: Vec<_> = status
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.kind))
        .collect();
    assert_eq!(kinds, [("README.md", ChangeKind::Modified)]);
    let empty = client
        .call(GitCommit {
            dir: dir.clone(),
            message: "  ".into(),
        })
        .await
        .expect_err("empty message");
    assert!(empty.to_string().contains("提交信息"), "{empty}");
    client
        .call(GitCommit {
            dir: dir.clone(),
            message: "edit readme".into(),
        })
        .await
        .expect("committed");
    let clean = client
        .call(GetGitStatus { dir: dir.clone() })
        .await
        .expect("status after commit");
    assert!(clean.files.is_empty(), "{clean:?}");

    // Terminal: a shell in the folder runs what is typed; only terminals
    // the core opened take input; closing ends it.
    let opened = client
        .call(OpenTerminal {
            dir: dir.clone(),
            cols: 80,
            rows: 24,
        })
        .await
        .expect("terminal opened");
    client
        .call(ResizeTerminal {
            terminal_id: opened.terminal_id.clone(),
            cols: 100,
            rows: 30,
        })
        .await
        .expect("resized");
    client
        .call(WriteTerminal {
            terminal_id: opened.terminal_id.clone(),
            data: "echo helm-$((40+2)) $(basename \"$PWD\")\n".into(),
        })
        .await
        .expect("typed");
    let mut seen = String::new();
    let answered = tokio::time::timeout(SHELL, async {
        loop {
            let notification =
                notifications.recv().await.expect("core stays connected");
            if let Ok(CoreEvent::TerminalOutput(output)) =
                CoreEvent::try_from(notification)
                && output.terminal_id == opened.terminal_id
            {
                seen.push_str(&output.data);
                if seen.contains("helm-42 shop") {
                    return;
                }
            }
        }
    })
    .await;
    assert!(answered.is_ok(), "the shell answered: {seen:?}");
    let stranger = client
        .call(WriteTerminal {
            terminal_id: "not-a-terminal".into(),
            data: "x".into(),
        })
        .await
        .expect_err("unknown terminal");
    assert!(stranger.to_string().contains("-32004"), "{stranger}");
    client
        .call(CloseTerminal {
            terminal_id: opened.terminal_id.clone(),
        })
        .await
        .expect("closed");
    let exited = tokio::time::timeout(SHELL, async {
        loop {
            let notification =
                notifications.recv().await.expect("core stays connected");
            if let Ok(CoreEvent::TerminalExit(exit)) =
                CoreEvent::try_from(notification)
                && exit.terminal_id == opened.terminal_id
            {
                return;
            }
        }
    })
    .await;
    assert!(exited.is_ok(), "the shell's exit was told");
    let after = client
        .call(WriteTerminal {
            terminal_id: opened.terminal_id.clone(),
            data: "x".into(),
        })
        .await;
    assert!(after.is_err(), "a closed terminal takes no input");

    drop(client);
    let _ = stop_core.send(());
    core_served.await.expect("core task ends");
    let _ = stop_daemon.send(());
    daemon_served.await.expect("daemon task ends");
    let _ = std::fs::remove_dir_all(&home);
}
