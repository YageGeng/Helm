//! The shell against a real core, driven headless by `nsh_testing`: it
//! connects, lists conversations by project and every control does what
//! it says.

use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_protocol::HelmPaths;
use helm_protocol::core::ClientKind;
use helm_protocol::model::{ConversationKind, NewConversation, NewProject};
use helm_store::Store;
use nsh_core::element::Root;
use nsh_core::prelude::{Size, px};
use nsh_engine::EngineConfig;
use nsh_testing::Headless;

/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);

/// Serves a core in a fresh home holding one project with one
/// conversation, and returns the runtime it runs on and the home.
fn seeded_core() -> (tokio::runtime::Runtime, HelmPaths) {
    let runtime = tokio::runtime::Runtime::new().expect("runtime starts");
    let home = std::env::temp_dir()
        .join(format!("helm-app-shell-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let paths = HelmPaths::new(home);
    let core_paths = paths.clone();
    runtime.block_on(async move {
        let server = CoreServer::bind(&core_paths, "test")
            .await
            .expect("core binds");
        let store = Store::open(&core_paths.database())
            .await
            .expect("store opens");
        tokio::spawn(server.run(store, std::future::pending()));

        let bytes = std::fs::read(core_paths.core_file()).expect("core.json");
        let endpoint =
            serde_json::from_slice(&bytes).expect("core.json parses");
        let (client, _) = CoreClient::connect(&endpoint, ClientKind::Desktop)
            .await
            .expect("seed client connects");
        let project = client
            .call(NewProject {
                path: "/work/helm".into(),
                name: "helm".into(),
                color: None,
            })
            .await
            .expect("project created");
        client
            .call(
                NewConversation::builder()
                    .kind(ConversationKind::Chat)
                    .project_id(project.id)
                    .agent_id("codex-acp")
                    .title("修复订单列表分页")
                    .build(),
            )
            .await
            .expect("conversation created");
    });
    (runtime, paths)
}

#[test]
fn shell_controls_work_against_a_real_core() {
    let (_runtime, paths) = seeded_core();
    // SAFETY: set before the app starts and before any other thread of
    // this test reads the environment; this file holds one test.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(helm_protocol::HOME_ENV, paths.home());
    }

    let mut app =
        Headless::start(EngineConfig::new(Root::of::<helm_app::App>()))
            .expect("app starts headless");
    // Wide enough for the sidebar, the page header and the right panel.
    app.set_viewport(Size::new(px(1280.0), px(800.0)))
        .expect("viewport set");
    app.wait_for_within("text:helm", LOAD)
        .expect("project group shown");
    app.wait_for("text:修复订单列表分页")
        .expect("conversation listed");

    app.press("text:Terracotta")
        .expect("palette switch pressed");
    app.wait_for("text:Indigo").expect("palette moved on");
    app.press("text:跟随系统")
        .expect("appearance switch pressed");
    app.wait_for("text:浅色").expect("appearance moved on");

    assert!(
        app.screen().count("text:刚刚").unwrap_or(0) > 0,
        "fresh conversations read as just now"
    );
    app.press("text:修复订单列表分页")
        .expect("conversation pressed");
    app.wait_for("label:消息").expect("conversation page shown");
    app.press("label:切换右侧面板")
        .expect("inspector toggle pressed");
    // A plain chat has no task, so the panel says where changes show.
    app.wait_for("text:打开任务或任务的对话后，这里显示改动")
        .expect("inspector shown");

    app.press("label:新建会话")
        .expect("new conversation pressed");
    app.wait_for_within("label:新建 Codex 会话", LOAD)
        .expect("agent menu shown");
    assert_eq!(
        app.screen()
            .count("label:/^(新建 Gemini 会话|Gemini 未安装)$/")
            .unwrap_or(0),
        1,
        "every known agent is listed, installed or not"
    );
    app.press("label:新建 Codex 会话").expect("codex chosen");
    app.wait_for_within("text:新会话", LOAD)
        .expect("new conversation listed");

    // The language switch rebuilds the UI in English and back.
    app.press("text:中文").expect("language switch pressed");
    app.wait_for("text:English").expect("language moved on");
    app.wait_for("text:Conversations")
        .expect("sidebar reads in English");
    app.wait_for("text:just now")
        .expect("formatted texts read in English");
    app.wait_for("text:Light")
        .expect("appearance name reads in English");
    app.press("text:English").expect("language switch pressed");
    app.wait_for("text:中文").expect("language back to Chinese");
    app.wait_for("text:会话").expect("sidebar reads in Chinese");

    app.press("label:切换侧栏").expect("sidebar toggle pressed");
    app.wait_for_gone("text:智能体", LOAD)
        .expect("sidebar collapsed");
    app.wait_for("label:智能体")
        .expect("rail shows the entries");
}
