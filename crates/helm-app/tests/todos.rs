//! The right panel's to-do tab against a real core, driven headless
//! (`docs/specs/M5-agents.md` §2.4). No agent runs: the to-dos are
//! written straight into the store.

mod common;

use std::time::Duration;

use helm_protocol::model::{ConversationKind, NewConversation};
use helm_protocol::todo::{TodoGroup, TodoItem, TodoOwner};
use helm_store::Store;

/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);

/// An open item of `owner`.
fn item(id: &str, text: &str, owner: TodoOwner) -> TodoItem {
    TodoItem {
        id: id.into(),
        text: text.into(),
        owner,
        done: false,
        created_at: 1,
        done_at: None,
    }
}

/// Serves a core holding a chat with one group of two items.
fn seeded_core() -> common::Served {
    common::serve("todos", async |client, home| {
        let store = Store::open(&home.join("helm.db")).await.expect("store");
        let chat = client
            .call(
                NewConversation::builder()
                    .kind(ConversationKind::Chat)
                    .agent_id("codex-acp")
                    .title("Release 会话")
                    .build(),
            )
            .await
            .expect("chat created");
        store
            .set_todos(
                &chat.id,
                &[TodoGroup {
                    id: "g1".into(),
                    title: "Release".into(),
                    items: vec![
                        item("i1", "Review the changelog", TodoOwner::User),
                        item("i2", "Tag v1", TodoOwner::Agent),
                    ],
                    created_at: 1,
                    updated_at: 1,
                }],
            )
            .await
            .expect("to-dos kept");
    })
}

#[test]
fn todos_are_shown_ticked_and_removed() {
    let served = seeded_core();
    let mut app = common::start_app(&served);
    app.wait_for_within("text:Release 会话", LOAD)
        .expect("loaded");
    app.press("text:Release 会话").expect("chat opened");
    app.press("label:切换右侧面板").expect("panel opened");
    app.press("label:面板：待办").expect("to-do tab");

    // The group, its items and whose they are; two open.
    app.wait_for_within("text:Review the changelog", LOAD)
        .expect("item shown");
    app.wait_for("text:Tag v1").expect("agent's item shown");
    app.wait_for("text:0/2").expect("none done");
    app.wait_for("label:面板：待办 >> text:2")
        .expect("tab counts open items");

    // Ticking marks it done; ticking again opens it.
    app.press("label:完成：Review the changelog")
        .expect("ticked");
    app.wait_for_within("text:1/2", LOAD).expect("one done");
    app.wait_for("label:重新打开：Review the changelog")
        .expect("can reopen");
    app.wait_for("label:面板：待办 >> text:1")
        .expect("count drops");

    // Removing the last open item, then the group.
    app.press("label:删除：Tag v1").expect("removed");
    app.wait_for_gone("text:Tag v1", LOAD).expect("item gone");
    app.press("label:删除分组：Release").expect("group removed");
    app.wait_for_within(
        "text:还没有待办。agent 用 Helm 的待办工具记下的事会出现在这里。",
        LOAD,
    )
    .expect("empty note");
}
