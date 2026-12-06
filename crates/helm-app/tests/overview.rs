//! The overview's two tabs against a real core, driven headless
//! (`docs/specs/M5-overview-schedules.md` §2–3). No agent runs: the
//! conversations' states and the turns' usage are written straight into
//! the store.

mod common;

use std::time::Duration;

use helm_protocol::model::{
    ConversationKind, ConversationStatus, NewConversation, TurnUsage,
};
use helm_store::Store;

/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);

/// Serves a core whose store holds a waiting, a failed, a running and
/// an unread chat, and three turns of today: two of codex without a cost
/// and one of claude with one.
fn seeded_core() -> common::Served {
    common::serve("overview", async |client, home| {
        let store = Store::open(&home.join("helm.db")).await.expect("store");
        for (title, status, unread) in [
            ("Wait 会话", ConversationStatus::Waiting, false),
            ("Fail 会话", ConversationStatus::Failed, false),
            ("Run 会话", ConversationStatus::Running, false),
            ("News 会话", ConversationStatus::Idle, true),
        ] {
            let chat = client
                .call(
                    NewConversation::builder()
                        .kind(ConversationKind::Chat)
                        .agent_id("codex-acp")
                        .title(title)
                        .build(),
                )
                .await
                .expect("conversation created");
            store
                .set_conversation_status(&chat.id, status)
                .await
                .expect("status set");
            store
                .set_conversation_unread(&chat.id, unread)
                .await
                .expect("unread set");
        }
        for (agent, model, cost) in [
            ("codex-acp", "gpt-5", None),
            ("codex-acp", "gpt-5", None),
            ("claude-acp", "sonnet", Some(1_250_000)),
        ] {
            let chat = client
                .call(
                    NewConversation::builder()
                        .kind(ConversationKind::Chat)
                        .agent_id(agent)
                        .build(),
                )
                .await
                .expect("conversation created");
            store
                .record_usage(
                    &TurnUsage::builder()
                        .conversation_id(chat.id)
                        .model(Some(model.to_owned()))
                        .input_tokens(1_500)
                        .output_tokens(500)
                        .cached_tokens(750)
                        .cost_micros(cost)
                        .at(helm_store::now_ms())
                        .build(),
                )
                .await
                .expect("usage recorded");
        }
    })
}

#[test]
fn the_overview_shows_what_waits_and_sums_usage() {
    let served = seeded_core();
    let mut app = common::start_app(&served);
    app.wait_for_within("text:News 会话", LOAD)
        .expect("conversations loaded");

    // Now: the figures, the cards and the sidebar's badge.
    app.wait_for("text:1 个等确认 · 1 个失败")
        .expect("waiting and failed counted");
    app.wait_for("label:总览 >> text:2").expect("badge on 总览");
    app.wait_for("text:/^最新 /").expect("unread figure");
    app.press("label:等我处理").expect("only what waits");
    app.wait_for_gone("label:打开：News 会话", LOAD)
        .expect("unread card hidden");
    app.wait_for("label:打开：Fail 会话")
        .expect("failed listed");
    app.press("label:等我处理").expect("every card again");
    app.wait_for("label:打开：News 会话")
        .expect("unread card back");
    app.wait_for("label:打开：Run 会话")
        .expect("running listed");
    app.press("label:全部标为已读").expect("all read");
    app.wait_for_within("text:全部已读", LOAD)
        .expect("nothing unread");

    // Statistics.
    app.press("label:统计").expect("statistics tab");
    app.wait_for_within("text:6.0K", LOAD)
        .expect("three turns of 2,000 tokens");
    app.wait_for("text:3 个回合").expect("turns counted");
    app.wait_for("text:$1.25").expect("claude's cost");
    app.wait_for("text:1/3 个回合有费用数据")
        .expect("codex reports no cost");
    app.wait_for("text:50%").expect("cache hits");
    app.wait_for("text:gpt-5 · Codex").expect("model row");
    app.wait_for("text:/^默认登录 · /").expect("account row");
    assert_eq!(
        app.screen()
            .count("label:/^\\d{4}-\\d{2}-\\d{2}：/")
            .unwrap_or(0),
        7,
        "a bar per day of the week"
    );

    app.press("label:30 天").expect("range switched");
    app.wait_until("a bar per day of the month", LOAD, |screen| {
        screen.count("label:/^\\d{4}-\\d{2}-\\d{2}：/").unwrap_or(0) == 30
    })
    .expect("30 bars");
    app.press("label:Codex").expect("codex only");
    app.wait_for_within("text:4.0K", LOAD)
        .expect("codex's two turns");
    app.wait_for("text:—").expect("no cost reported");
    app.press("label:全部").expect("every agent again");
    app.wait_for_within("text:6.0K", LOAD)
        .expect("all turns again");
}
