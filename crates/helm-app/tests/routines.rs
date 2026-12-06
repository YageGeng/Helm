//! The schedules page, its editor, 预约发送 and the overview's schedule
//! cards against a real core, driven headless
//! (`docs/specs/M5-overview-schedules.md` §3, §5). No agent runs: a failed
//! run is written straight into the store.

mod common;

use std::time::Duration;

use helm_protocol::core::NewSchedule;
use helm_protocol::model::{ConversationKind, NewConversation};
use helm_protocol::schedule::{
    ClockTime, RunStatus, ScheduleRun, ScheduleSpec, ScheduleTarget,
};
use helm_store::Store;

/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);

/// A new chat of codex saying `text`.
fn new_chat(text: &str) -> ScheduleTarget {
    ScheduleTarget::NewChat {
        agent_id: "codex-acp".into(),
        project_id: None,
        text: text.into(),
        options: serde_json::json!({}),
    }
}

/// Serves a core holding a chat, a daily schedule (due within a day)
/// and a manual one whose last run failed unseen.
fn seeded_core() -> common::Served {
    common::serve("routines", async |client, home| {
        let store = Store::open(&home.join("helm.db")).await.expect("store");
        client
            .call(
                NewConversation::builder()
                    .kind(ConversationKind::Chat)
                    .agent_id("codex-acp")
                    .title("Plan 会话")
                    .build(),
            )
            .await
            .expect("chat created");
        client
            .call(NewSchedule {
                title: "早报".into(),
                spec: ScheduleSpec::Daily {
                    time: ClockTime::new(9, 0).expect("a time"),
                },
                target: new_chat("Write the morning report"),
            })
            .await
            .expect("daily schedule");
        let manual = client
            .call(NewSchedule {
                title: "清理".into(),
                spec: ScheduleSpec::Manual,
                target: new_chat("Clean up"),
            })
            .await
            .expect("manual schedule");
        let now = helm_store::now_ms();
        store
            .record_schedule_run(
                &ScheduleRun::builder()
                    .schedule_id(manual.id)
                    .due_at(now)
                    .started_at(now)
                    .status(RunStatus::Failed)
                    .error(Some("agent missing".into()))
                    .build(),
            )
            .await
            .expect("failed run");
    })
}

#[test]
fn schedules_are_listed_edited_and_shown_on_the_overview() {
    let served = seeded_core();
    let mut app = common::start_app(&served);
    app.wait_for_within("text:Plan 会话", LOAD).expect("loaded");

    // Overview: the failed schedule waits on the user, the daily one is
    // next.
    app.wait_for_within("label:打开定时：清理", LOAD)
        .expect("failed schedule under 等我处理");
    app.wait_for("label:打开定时：早报")
        .expect("daily under 接下来");
    app.wait_for("text:/^下一个 /").expect("next run told");
    app.wait_for("label:总览 >> text:1")
        .expect("badge counts it");

    // The page: both rows, the failure, then its history marks it seen.
    app.press("label:打开定时：清理")
        .expect("opened from overview");
    app.wait_for_gone("text:上次运行失败：agent missing", LOAD)
        .expect("opening it marks the failure seen");
    app.wait_for_within("text:失败：agent missing", LOAD)
        .expect("history shows the run");
    app.wait_for("text:/^每天 09:00 · Codex · 下次 /")
        .expect("daily row");
    app.wait_for("text:只手动 · Codex").expect("manual row");
    app.wait_for_gone("label:总览 >> text:1", LOAD)
        .expect("seen: nothing waits");

    // Pausing drops the next run.
    app.press("label:暂停：早报").expect("paused");
    app.wait_for_within("text:已暂停", LOAD)
        .expect("tagged paused");
    app.wait_for_gone("text:/^每天 09:00 · Codex · 下次 /", LOAD)
        .expect("no next run");

    // The editor: a weekly schedule needs a day, then saves.
    app.press("label:新建定时").expect("editor opened");
    app.type_text("label:指令", "Summarize the week")
        .expect("text typed");
    app.press("label:定时编辑对话框 >> label:Codex")
        .expect("codex picked");
    app.press("label:每周").expect("weekly");
    app.wait_for("text:/^下次运行：/")
        .expect("next run previewed");
    app.press("label:周一").expect("monday off");
    app.wait_for_within("text:每周至少选一天", LOAD)
        .expect("a day is needed");
    app.press("label:周五").expect("friday on");
    app.press("label:保存").expect("saved");
    app.wait_for_gone("label:定时编辑对话框", LOAD)
        .expect("editor closed once saved");
    app.wait_for_within("text:/^每周五 09:00 · Codex · 下次 /", LOAD)
        .expect("weekly row");
    app.wait_for("text:Summarize the week")
        .expect("titled by its text");

    // 预约发送 from a chat: the composer empties and the chat says so.
    app.press("text:Plan 会话").expect("chat opened");
    app.type_text("label:消息", "Remind me later")
        .expect("typed");
    app.press("label:发送方式").expect("send card");
    app.press("label:预约发送…").expect("send later");
    app.press("label:1 小时后").expect("preset");
    app.press("label:预约").expect("scheduled");
    app.wait_for_within("label:/^已预约 1 条 · /", LOAD)
        .expect("chat shows it");
    app.wait_for_gone("text:Remind me later", LOAD)
        .expect("composer cleared");
    app.press("label:/^已预约 1 条 · /").expect("to the page");
    app.wait_for_within("text:/^一次 .* · 发给「Plan 会话」 · 下次 /", LOAD)
        .expect("message schedule listed");
    app.wait_for("text:还没有运行过")
        .expect("its empty history");
}
