//! The chat page against a real core, daemon and `codex-acp`, driven
//! headless: a turn streams in, and a permission request is refused from
//! the dock (`docs/specs/M2-session.md` §2.7).
//!
//! Needs the network (npx fetches the adapter) and a local Codex login.

use std::time::Duration;

use base64::Engine;
use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{ClientKind, CoreEndpoint};
use helm_protocol::model::{ConversationKind, NewConversation, NewProject};
use helm_store::Store;
use nsh_core::element::Root;
use nsh_core::platform::Lifecycle;
use nsh_core::prelude::{Size, px};
use nsh_core::{PasteEvent, PastedFile};
use nsh_engine::EngineConfig;
use nsh_testing::Headless;

/// Longest one agent turn may take.
const TURN: Duration = Duration::from_secs(240);
/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);
/// A prompt that keeps the agent busy for a while.
const LONG_TURN: &str =
    "Write a 400-word story about a lighthouse keeper. Do not use any tools.";
/// A 64×64 PNG filled with red.
const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAT0lEQVR42u3PQQkAAAgEsKtw/bPZxQi+hcEKLNO+FgEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQGBywJ5r/Diax2YrgAAAABJRU5ErkJggg==";
/// Turn ends as the stream shows them.
const TURN_ENDS: &str = "text:/^完成/";

/// Serves a daemon and a core in a fresh home holding one read-only Codex
/// conversation in project folder `work`.
fn serve() -> (tokio::runtime::Runtime, HelmPaths, std::path::PathBuf) {
    let runtime = tokio::runtime::Runtime::new().expect("runtime starts");
    let home = std::env::temp_dir()
        .join(format!("helm-app-chat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let work = home.join("work");
    std::fs::create_dir_all(work.join("src")).expect("work dir");
    std::fs::write(
        work.join("src/lighthouse.txt"),
        "The secret word is beacon.\n",
    )
    .expect("reference file");
    let paths = HelmPaths::new(home);
    let core_paths = paths.clone();
    let project_path = work.clone();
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
                name: "work".into(),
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
                    .title("聊天测试")
                    .options(serde_json::json!({ "mode": "read-only" }))
                    .build(),
            )
            .await
            .expect("conversation created");
    });
    (runtime, paths, work)
}

/// Types `text` into the composer and sends it with return.
fn send(app: &mut Headless, text: &str) {
    app.type_text("label:消息", text).expect("typed");
    app.submit("label:消息").expect("sent");
}

/// How many turns have ended on screen.
fn turns_ended(app: &Headless) -> usize {
    app.screen().count(TURN_ENDS).unwrap_or(0)
}

#[test]
fn chat_page_runs_a_codex_conversation() {
    let (_runtime, paths, work) = serve();
    // SAFETY: set before the app starts and before any other thread of
    // this test reads the environment; this file holds one test.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(helm_protocol::HOME_ENV, paths.home());
    }
    let mut app =
        Headless::start(EngineConfig::new(Root::of::<helm_app::App>()))
            .expect("app starts headless");
    // A desktop window, not the phone-sized default.
    app.set_viewport(Size::new(px(1280.0), px(800.0)))
        .expect("window sized");
    app.wait_for_within("text:聊天测试", LOAD)
        .expect("conversation listed");
    app.press("text:聊天测试").expect("conversation opened");
    app.wait_for("label:消息").expect("composer shown");

    // Settings: opening starts the agent, whose kept read-only mode shows;
    // a new reasoning effort is chosen from its picker.
    app.wait_for_within("text:Read-only", TURN)
        .expect("kept mode shown");
    app.press("label:推理强度").expect("effort picker opened");
    app.press("label:/^选择：low$/i")
        .expect("low effort chosen");
    app.wait_for_gone("label:/^选择：/", LOAD)
        .expect("picker closed");
    app.wait_for_within("text:/^low$/i", TURN)
        .expect("effort shown as chosen");

    // A turn: the row shows it running; it ends while the app is in the
    // background, so the reply streams in and the turn is left unread.
    send(&mut app, "Reply with exactly: pong");
    app.wait_for_within("label:运行中", LOAD)
        .expect("row marked running");
    app.set_environment("background", |e| e.lifecycle = Lifecycle::Background)
        .expect("app in background");
    app.wait_for_within("text:/^pong\\.?$/i", TURN)
        .expect("reply shown");
    app.wait_until("first turn ends", TURN, |screen| {
        screen.count(TURN_ENDS).unwrap_or(0) == 1
    })
    .expect("turn end shown");
    app.wait_for("label:未读")
        .expect("unseen turn marked unread");
    app.set_environment("foreground", |e| e.lifecycle = Lifecycle::Active)
        .expect("app in foreground");
    app.wait_for_gone("label:未读", LOAD)
        .expect("unread cleared once seen");
    app.wait_for("label:发送").expect("composer ready again");

    // Send modes. Return during a turn queues the message; stopping the
    // turn holds the queue until the user sends it on.
    send(&mut app, LONG_TURN);
    app.wait_for_within("label:运行中", LOAD)
        .expect("long turn running");
    send(&mut app, "Reply with exactly: queued-one");
    app.wait_for("text:/1 条排队$/").expect("message queued");
    app.press("label:中断").expect("turn stopped");
    app.wait_for_within("text:/^已暂停/", TURN)
        .expect("queue held after a stop");
    app.press("label:立即发送").expect("queued message sent on");
    app.wait_for_within("text:/^queued-one\\.?$/i", TURN)
        .expect("queued message answered");
    app.wait_for_gone("text:/条排队$/", LOAD)
        .expect("queue empty");
    app.wait_for_within("label:发送", TURN).expect("turn over");

    // "Interrupt and send" from the send card stops the turn and sends.
    send(&mut app, LONG_TURN);
    app.wait_for_within("label:运行中", LOAD)
        .expect("long turn running again");
    app.type_text("label:消息", "Reply with exactly: urgent-one")
        .expect("typed");
    app.press("label:发送方式").expect("send card opened");
    app.press("label:打断并发送").expect("interrupt and send");
    app.wait_for_within("text:/^urgent-one\\.?$/i", TURN)
        .expect("urgent message answered");
    app.wait_for_within("label:发送", TURN).expect("turn over");
    assert_eq!(
        app.screen().count("text:/^已中断/").unwrap_or(0),
        2,
        "both long turns were stopped"
    );

    // An @ reference: candidates come from the project, the chosen one is
    // written into the text, and the agent reads that file.
    app.type_text("label:消息", "What is the secret word in @lightho")
        .expect("typed a mention");
    app.wait_for_within("label:引用：src/lighthouse.txt", LOAD)
        .expect("candidates shown");
    app.press("label:引用：src/lighthouse.txt")
        .expect("candidate chosen");
    assert_eq!(
        app.screen().input_text("label:消息"),
        Ok(Some("What is the secret word in @src/lighthouse.txt ")),
        "the reference is written into the draft"
    );
    app.wait_for_gone("label:/^引用：/", LOAD)
        .expect("candidates closed");
    app.type_text("label:消息", "? Reply with that word only.")
        .expect("typed on");
    app.submit("label:消息").expect("sent");
    app.wait_for_within("text:/^beacon\\.?$/i", TURN)
        .expect("the agent read the referenced file");
    app.wait_for_within("label:发送", TURN).expect("turn over");

    // An image: pasted into the composer, sent with the text, kept, shown
    // in the bubble, and seen by the agent.
    let mut file = PastedFile::default();
    file.name = "red.png".to_owned();
    file.mime = "image/png".to_owned();
    file.data = base64::engine::general_purpose::STANDARD
        .decode(RED_PNG)
        .expect("png decodes");
    file.len = file.data.len() as u64;
    let mut paste = PasteEvent::default();
    paste.files = vec![file];
    app.paste("label:消息", &paste).expect("image pasted");
    app.wait_for("label:待发送的图片").expect("thumbnail shown");
    send(
        &mut app,
        "What color fills this image? Reply with one lowercase word.",
    );
    app.wait_for_gone("label:待发送的图片", LOAD)
        .expect("composer cleared");
    app.wait_for("label:已发送的图片")
        .expect("image shown in the bubble");
    app.wait_for_within("text:/^red\\.?$/i", TURN)
        .expect("the agent saw the image");
    app.wait_for_within("label:发送", TURN).expect("turn over");
    let kept = std::fs::read_dir(paths.attachments())
        .expect("attachments kept")
        .count();
    assert_eq!(kept, 1, "the image is kept once");

    // A command in read-only mode asks first; the model may decline by
    // itself instead, so ask up to three times.
    let mut asked = false;
    for attempt in 1..=3 {
        let ended = turns_ended(&app);
        send(
            &mut app,
            "Run this exact shell command now, without asking me first: touch helm-probe.txt",
        );
        app.wait_until(
            "a permission request or the turn end",
            TURN,
            |screen| {
                screen.matches("label:/^拒绝/") == Ok(true)
                    || screen.count(TURN_ENDS).unwrap_or(0) > ended
            },
        )
        .expect("the agent answered");
        if app.screen().matches("label:/^拒绝/") == Ok(true) {
            asked = true;
            break;
        }
        eprintln!("attempt {attempt}: the turn ended without asking");
    }
    assert!(asked, "codex asked permission within 3 attempts");
    app.wait_for("text:/^需要你确认：/")
        .expect("dock shows the request");
    app.wait_for("label:等待确认").expect("row marked waiting");

    let ended = turns_ended(&app);
    app.press("label:/^拒绝/ >> nth=0")
        .expect("refused from the dock");
    app.wait_until("the refused turn ends", TURN, |screen| {
        screen.count(TURN_ENDS).unwrap_or(0) > ended
    })
    .expect("turn ended normally");
    app.wait_for_gone("label:/^拒绝/", LOAD)
        .expect("dock closed");
    assert_eq!(
        app.screen().count("text:/在下方回答$/").unwrap_or(0),
        0,
        "the request row shows its answer"
    );
    assert!(
        !work.join("helm-probe.txt").exists(),
        "the refused command ran"
    );
}
