//! Shortcuts, Ctrl+K search and split columns against a real core,
//! driven headless (`docs/specs/M3-tasks.md` §6.5). No agent runs: the
//! conversations are only opened, never sent to.

mod common;

use std::time::Duration;

use helm_protocol::model::{
    ConversationKind, NewConversation, NewProject, NewTask,
};

/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);

/// Serves a core in a fresh home holding one project with three chats
/// and one task.
fn seeded_core() -> common::Served {
    common::serve("navigation", async |client, _| {
        let project = client
            .call(NewProject {
                path: "/work/shop".into(),
                name: "shop".into(),
                color: None,
            })
            .await
            .expect("project created");
        for title in ["Alpha 会话", "Beta 会话", "Gamma 会话"] {
            client
                .call(
                    NewConversation::builder()
                        .kind(ConversationKind::Chat)
                        .project_id(project.id.clone())
                        .agent_id("codex-acp")
                        .title(title)
                        .build(),
                )
                .await
                .expect("conversation created");
        }
        client
            .call(
                NewTask::builder()
                    .project_id(project.id)
                    .title("Delta 任务")
                    .body("")
                    .agent_id("codex-acp")
                    .build(),
            )
            .await
            .expect("task created");
    })
}

#[test]
fn shortcuts_search_and_split_columns() {
    let served = seeded_core();
    let mut app = common::start_app(&served);
    app.wait_for_within("text:Gamma 会话", LOAD)
        .expect("conversations listed");

    // Shortcuts.
    app.press_key("mod+b").expect("sidebar key");
    app.wait_for_gone("text:Gamma 会话", LOAD)
        .expect("sidebar collapsed");
    app.press_key("mod+b").expect("sidebar key");
    app.wait_for("text:Gamma 会话").expect("sidebar back");
    app.press_key("mod+g").expect("git key");
    app.wait_for("label:面板：Git")
        .expect("panel opened on Git");
    app.press_key("mod+g").expect("git key");
    app.wait_for_gone("label:面板：Git", LOAD)
        .expect("panel closed");
    app.press_key("mod+n").expect("new task key");
    app.wait_for("label:任务标题")
        .expect("new-task form opened");
    app.press_key("mod+k").expect("search key under the form");
    assert_eq!(
        app.screen().count("label:搜索").unwrap_or(0),
        0,
        "no shortcut runs under a dialog"
    );
    app.press("label:取消").expect("form closed");

    // Search: a conversation by name, then a task.
    app.press_key("mod+k").expect("search key");
    app.wait_for("label:搜索").expect("search opened");
    app.type_text("label:搜索框", "beta").expect("query typed");
    app.press_key("enter").expect("first match chosen");
    app.wait_for_gone("label:搜索", LOAD)
        .expect("search closed");
    app.wait_for("label:消息").expect("conversation opened");
    app.press_key("mod+k").expect("search key");
    app.type_text("label:搜索框", "delta").expect("query typed");
    app.press_key("enter").expect("task chosen");
    app.wait_for_within("label:返回任务看板", LOAD)
        .expect("task page opened");

    // Split: open one conversation, then another beside it.
    app.press("text:Alpha 会话").expect("alpha opened");
    app.wait_for("label:消息").expect("alpha shown");
    app.press("label:在旁边打开：Beta 会话")
        .expect("beta opened beside");
    app.wait_until("two columns", LOAD, |screen| {
        screen.count("label:消息").unwrap_or(0) == 2
    })
    .expect("two columns shown");
    // Each column keeps its own draft.
    app.press_key("mod+2").expect("right column focused");
    app.type_text("label:消息 >> nth=1", "right only")
        .expect("typed on the right");
    assert_eq!(
        app.screen()
            .input_text("label:消息 >> nth=0")
            .unwrap_or_default(),
        Some(""),
        "the left draft stays empty"
    );
    app.press("label:关闭这一列 >> nth=1")
        .expect("right column closed");
    app.wait_until("one column", LOAD, |screen| {
        screen.count("label:消息").unwrap_or(0) == 1
    })
    .expect("one column left");
    app.press_key("mod+\\").expect("split key");
    app.wait_until("two columns again", LOAD, |screen| {
        screen.count("label:消息").unwrap_or(0) == 2
    })
    .expect("the last pair came back");
    app.press_key("mod+\\").expect("split key");
    app.wait_until("one column again", LOAD, |screen| {
        screen.count("label:消息").unwrap_or(0) == 1
    })
    .expect("split put away");
}
