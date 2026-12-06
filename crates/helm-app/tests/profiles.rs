//! The agents page (「智能体」): profile cards, the editor, pinning,
//! starting a chat as a profile and archiving, against a real core,
//! driven headless (`docs/specs/M5-agents.md` §3.4). No agent runs.

mod common;

use std::time::Duration;

use helm_protocol::core::SaveProfile;

/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);

/// Serves a core holding one profile without a description.
fn seeded_core() -> common::Served {
    common::serve("profiles", async |client, _home| {
        client
            .call(
                SaveProfile::builder()
                    .name("Reviewer")
                    .instructions("Review carefully.")
                    .agent_id("codex-acp")
                    .read_only(true)
                    .build(),
            )
            .await
            .expect("profile saved");
    })
}

#[test]
fn profiles_are_edited_pinned_started_and_archived() {
    let served = seeded_core();
    let mut app = common::start_app(&served);
    app.wait_for_within("text:智能体", LOAD).expect("loaded");
    app.press("text:智能体").expect("agents page");

    // The card: name, mode and no description yet.
    app.wait_for_within("text:Reviewer", LOAD)
        .expect("card shown");
    app.wait_for("text:只读").expect("read-only tag");
    app.wait_for("text:没有简介").expect("no description");

    // Editing writes the description through the core.
    app.press("label:编辑：Reviewer").expect("editor opened");
    app.wait_for("label:智能体编辑对话框")
        .expect("editor shown");
    app.type_text("label:简介（在哪里选它时显示）", "Reads diffs")
        .expect("typed");
    app.press("text:保存").expect("saved");
    app.wait_for_gone("label:智能体编辑对话框", LOAD)
        .expect("editor closed");
    app.wait_for("text:Reads diffs").expect("description shown");

    // Pinned, it shows in the sidebar.
    app.press("label:置顶：Reviewer").expect("pinned");
    app.wait_for_within("label:智能体：Reviewer", LOAD)
        .expect("pinned in the sidebar");
    app.wait_for("label:取消置顶：Reviewer")
        .expect("the button says it unpins now");

    // The new-conversation menu offers it; starting one opens the chat.
    app.press("label:新建会话").expect("menu opened");
    app.wait_for("text:我的智能体").expect("my agents group");
    app.press("label:以 Reviewer 新建会话").expect("started");
    app.wait_for_within("label:消息", LOAD)
        .expect("chat opened");

    // Archived, it leaves the page and the sidebar.
    app.press("text:智能体").expect("agents page again");
    app.press("label:归档：Reviewer").expect("archived");
    app.wait_for_within(
        "text:还没有智能体。新建一个，给它起名字、写好角色，以后用它开会话。",
        LOAD,
    )
    .expect("empty note");
    app.wait_for_gone("label:智能体：Reviewer", LOAD)
        .expect("unpinned");
}
