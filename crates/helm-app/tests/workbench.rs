//! The right panel's file, terminal and Git tabs against a real core and
//! daemon, driven headless (`docs/specs/M3-tasks.md` §5). Needs git and a
//! shell; no agent.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{ClientKind, CoreEndpoint};
use helm_protocol::model::{NewProject, NewTask};
use helm_store::Store;
use nsh_core::element::Root;
use nsh_core::prelude::{Size, px};
use nsh_engine::EngineConfig;
use nsh_testing::Headless;

/// How long the shell may take to connect, load or answer.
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

/// The runtime serving the core and daemon; dropped without waiting for
/// blocking threads, since a shell left open (a failed step) would keep
/// its PTY reader blocked and the test from ending.
struct Served(Option<tokio::runtime::Runtime>);

impl Drop for Served {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// Serves a daemon and a core in a fresh home with project `shop` (a git
/// repository) and one pending task in it.
fn serve() -> (Served, HelmPaths, std::path::PathBuf) {
    let runtime = tokio::runtime::Runtime::new().expect("runtime starts");
    let home = std::env::temp_dir()
        .join(format!("helm-app-workbench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let repo = home.join("shop");
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "user.name", "Helm test"]);
    std::fs::write(repo.join("README.md"), "# shop\n\nHello from shop.\n")
        .expect("readme");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let paths = HelmPaths::new(home);
    let core_paths = paths.clone();
    let project_path = repo.clone();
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
        let project = client
            .call(NewProject {
                path: project_path,
                name: "shop".into(),
                color: None,
            })
            .await
            .expect("project created");
        client
            .call(
                NewTask::builder()
                    .project_id(project.id)
                    .title("Tidy")
                    .agent_id("codex-acp")
                    .build(),
            )
            .await
            .expect("task created");
    });
    (Served(Some(runtime)), paths, repo)
}

#[test]
fn workbench_tabs_act_in_the_project() {
    let (_runtime, paths, repo) = serve();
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
    app.wait_for_within("label:任务：Tidy", LOAD)
        .expect("task listed");
    app.press("label:任务：Tidy").expect("task opened");
    app.press("label:切换右侧面板").expect("panel opened");

    // Files: listed, filtered, opened, previewed, edited and saved.
    app.press("label:面板：文件").expect("files tab");
    app.wait_for_within("label:文件：README.md", LOAD)
        .expect("files listed");
    app.type_text("label:筛选文件", "read").expect("filtered");
    app.press("label:文件：README.md").expect("file opened");
    app.wait_for_within("label:文件编辑器", LOAD)
        .expect("editor shown");
    app.press("label:预览").expect("preview on");
    app.wait_for_within("text:Hello from shop.", LOAD)
        .expect("markdown rendered");
    app.press("label:编辑").expect("preview off");
    app.type_text("label:文件编辑器", "Edited. ")
        .expect("edited");
    app.press("label:保存文件").expect("saved");
    app.wait_for_within("text:已保存 README.md", LOAD)
        .expect("save confirmed");
    let saved =
        std::fs::read_to_string(repo.join("README.md")).expect("readme");
    assert!(saved.contains("Edited. "), "{saved:?}");

    // Git: the edit is uncommitted; committing it clears the list.
    app.press("label:面板：Git").expect("git tab");
    app.wait_for_within("text:main", LOAD)
        .expect("branch shown");
    app.wait_for("text:1 个改动 · ↑0 ↓0").expect("edit listed");
    app.type_text("label:提交信息", "Edit readme")
        .expect("message typed");
    app.press("label:提交全部改动").expect("committed");
    app.wait_for_within("text:干净 · ↑0 ↓0", LOAD)
        .expect("nothing left");
    app.wait_for("text:/^已提交 [0-9a-f]{7}$/")
        .expect("commit named");

    // Terminal: a shell in the folder answers, its output survives a tab
    // switch, and closing ends it.
    app.press("label:面板：终端").expect("terminal tab");
    app.press("label:打开终端").expect("terminal opened");
    app.wait_for_within("label:终端", LOAD)
        .expect("terminal shown");
    app.wait_for_within("text:/shop/", LOAD)
        .expect("folder shown");
    app.type_text("label:终端", "echo helm-$((40+2))\n")
        .expect("command typed");
    app.wait_for_within("text:/^helm-42$/", LOAD)
        .expect("shell answered");
    app.press("label:面板：文件").expect("away");
    app.press("label:面板：终端").expect("back");
    app.wait_for_within("text:/^helm-42$/", LOAD)
        .expect("output replayed");
    app.press("label:关闭终端").expect("terminal closed");
    app.wait_for_within("label:打开终端", LOAD)
        .expect("can open again");
    app.wait_for("text:终端已关闭").expect("close told");

    // A shell that exits on its own says how.
    app.press("label:打开终端").expect("terminal opened again");
    app.wait_for_within("label:关闭终端", LOAD)
        .expect("terminal shown");
    app.type_text("label:终端", "exit 3\n").expect("exit typed");
    app.wait_for_within("text:终端已退出（3）", LOAD)
        .expect("exit code told");
}
