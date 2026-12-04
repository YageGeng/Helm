//! The task board against a real core, daemon and `codex-acp`, driven
//! headless (`docs/specs/M3-tasks.md` §3.6).
//!
//! Needs git, the network (npx fetches the adapter) and a Codex login.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{ClientKind, CoreEndpoint};
use helm_protocol::model::NewProject;
use helm_store::Store;
use nsh_core::element::Root;
use nsh_core::prelude::{Size, px};
use nsh_engine::EngineConfig;
use nsh_testing::Headless;

/// Longest the agent's turn may take.
const TURN: Duration = Duration::from_secs(240);
/// How long the shell may take to connect, load or apply a change.
const LOAD: Duration = Duration::from_secs(10);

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

/// Serves a daemon and a core in a fresh home with one project, `shop`, a
/// git repository with one commit.
fn serve() -> (tokio::runtime::Runtime, HelmPaths) {
    let runtime = tokio::runtime::Runtime::new().expect("runtime starts");
    let home = std::env::temp_dir()
        .join(format!("helm-app-board-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let repo = home.join("shop");
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "user.name", "Helm test"]);
    std::fs::write(repo.join("README.md"), "# shop\n").expect("readme");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let paths = HelmPaths::new(home);
    let core_paths = paths.clone();
    runtime.block_on(async move {
        let daemon = Server::bind(&core_paths.daemon_socket(), "test")
            .await
            .expect("daemon binds");
        tokio::spawn(daemon.run(std::future::pending()));
        let server = CoreServer::bind(&core_paths, "test")
            .await
            .expect("core binds");
        let store = Store::open(&core_paths.database())
            .await
            .expect("store opens");
        tokio::spawn(server.run(store, std::future::pending()));

        let bytes = std::fs::read(core_paths.core_file()).expect("core.json");
        let endpoint: CoreEndpoint =
            serde_json::from_slice(&bytes).expect("core.json parses");
        let (client, _) = CoreClient::connect(&endpoint, ClientKind::Desktop)
            .await
            .expect("seed client connects");
        client
            .call(NewProject {
                path: repo,
                name: "shop".into(),
                color: None,
            })
            .await
            .expect("project created");
    });
    (runtime, paths)
}

/// Fills in and submits the new-task form.
fn create_task(
    app: &mut Headless,
    title: &str,
    body: &str,
    after: Option<&str>,
) {
    app.press("label:新建任务").expect("form opened");
    app.wait_for("label:任务标题").expect("form shown");
    app.type_text("label:任务标题", title).expect("title typed");
    app.type_text("label:任务详情", body)
        .expect("details typed");
    app.press("label:shop").expect("project chosen");
    app.wait_for_within("label:Codex", LOAD)
        .expect("agents listed");
    app.press("label:Codex").expect("agent chosen");
    if let Some(after) = after {
        app.press(&format!("label:依赖：{after}"))
            .expect("dependency chosen");
    }
    app.press("label:创建").expect("created");
    app.wait_for_within(&format!("label:任务：{title}"), LOAD)
        .expect("card shown");
}

#[test]
fn board_runs_a_task_through_its_states() {
    let (_runtime, paths) = serve();
    // SAFETY: set before the app starts and before any other thread of
    // this test reads the environment; this file holds one test.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(helm_protocol::HOME_ENV, paths.home());
    }
    let mut app =
        Headless::start(EngineConfig::new(Root::of::<helm_app::App>()))
            .expect("app starts headless");
    app.set_viewport(Size::new(px(1280.0), px(800.0)))
        .expect("window sized");
    app.wait_for_within("text:shop", LOAD)
        .expect("project loaded");
    app.press("text:/^任务$/ >> nth=0").expect("board opened");
    app.wait_for("label:未执行 · 0").expect("empty board");
    // Columns keep Antumi's 240–400 width (the cancelled one is hidden).
    for column in ["未执行", "执行中", "待验收", "已完成"] {
        let layout = app
            .screen()
            .layout(&format!("label:{column}列"))
            .expect("one column")
            .expect("column laid out");
        let width = layout.bounds.size.width;
        assert!(
            width >= px(240.0) && width <= px(400.0),
            "{column} is {width:?} wide"
        );
    }
    assert_eq!(app.screen().count("label:已取消列").unwrap_or(0), 0);

    // 1. The form refuses an empty title, then creates A and B after A.
    app.press("label:新建任务").expect("form opened");
    app.press("label:shop").expect("project chosen");
    app.wait_for_within("label:Codex", LOAD)
        .expect("agents listed");
    app.press("label:Codex").expect("agent chosen");
    app.press("label:创建").expect("create pressed");
    app.wait_for("text:任务需要标题")
        .expect("empty title refused");
    app.press("label:取消").expect("form closed");
    create_task(
        &mut app,
        "Add greeting",
        "Plan adding a greeting line to README.md, in two sentences.",
        None,
    );
    create_task(
        &mut app,
        "Use greeting",
        "Mention the greeting.",
        Some("Add greeting"),
    );
    app.wait_for("label:未执行 · 2").expect("both pending");

    // 2. B cannot start before A is done.
    app.press("label:任务：Use greeting").expect("B opened");
    app.press("label:/^开始$/").expect("start pressed");
    app.wait_for_within("text:依赖的任务还没完成", LOAD)
        .expect("refusal shown");
    app.press("label:返回任务看板").expect("back to the board");

    // 3. Starting A from its card moves it to the running column, and its
    //    conversation holds the task's prompt.
    app.press("label:开始 Add greeting").expect("A started");
    app.wait_for_within("label:执行中 · 1", LOAD)
        .expect("A running");
    app.press("label:任务：Add greeting").expect("A opened");

    // The right panel lists what changed in A's worktree, with a diff.
    let worktree = std::fs::read_dir(paths.worktrees())
        .expect("worktrees folder")
        .next()
        .expect("A's folder")
        .expect("readable")
        .path()
        .join("shop");
    std::fs::write(worktree.join("notes.txt"), "a note\n").expect("new file");
    std::fs::write(worktree.join("README.md"), "# shop\nhello\n")
        .expect("edit");
    app.press("label:切换右侧面板").expect("panel opened");
    app.wait_for_within("text:2 个文件", LOAD)
        .expect("changes listed");
    app.wait_for("label:改动：README.md").expect("edit listed");
    app.wait_for("label:改动：README.md >> text:+1")
        .expect("edit counted");
    app.press("label:改动：notes.txt").expect("diff requested");
    app.wait_for_within("label:文件 diff", LOAD)
        .expect("diff shown");

    app.press("label:打开对话").expect("conversation opened");
    app.wait_for_within("text:/请先阅读相关代码/", LOAD)
        .expect("task prompt shown");
    app.wait_for_within("label:面板：改动 >> text:2", LOAD)
        .expect("the conversation's task is inspected too");
    app.press("label:切换右侧面板").expect("panel closed");

    // 4. Once the turn ends: submit, then accept.
    app.wait_for_within("text:/^完成/", TURN)
        .expect("turn ended");
    app.press("text:/^任务$/ >> nth=0")
        .expect("board opened again");
    app.press("label:提交验收 Add greeting").expect("submitted");
    app.wait_for_within("label:待验收 · 1", LOAD)
        .expect("A in review");
    app.press("label:验收通过 Add greeting").expect("accepted");
    app.wait_for_within("label:已完成 · 1", LOAD)
        .expect("A done");

    // 5. A's worktree holds uncommitted work, so it is kept.
    app.press("label:任务：Add greeting").expect("A opened");
    app.press("label:清理 worktree").expect("clean pressed");
    app.wait_for_within("text:worktree 里有未提交的改动", LOAD)
        .expect("cleaning refused");
    app.press("label:返回任务看板").expect("back to the board");

    // 6. Deleting B returns to the board without it.
    app.press("label:任务：Use greeting").expect("B opened");
    app.press("label:/^删除$/").expect("delete pressed");
    app.wait_for_gone("label:任务：Use greeting", LOAD)
        .expect("B removed");
    app.wait_for("label:未执行 · 0").expect("back on the board");
}
