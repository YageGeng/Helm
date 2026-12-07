//! Store behavior against a real SQLite file.

use std::path::PathBuf;

use helm_protocol::core::UpdateTask;
use helm_protocol::model::{NewTask, TaskId, TaskStatus};
use helm_store::{
    ConversationKind, ConversationStatus, NewChatItem, NewConversation,
    NewProject, Store, StoreError,
};
use serde_json::json;

/// Opens a fresh store in a directory named after the test.
async fn open(name: &str) -> (Store, PathBuf) {
    let dir = std::env::temp_dir()
        .join(format!("helm-store-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test setup failed");
    let path = dir.join("helm.db");
    (Store::open(&path).await.expect("test setup failed"), path)
}

/// A user message item.
fn message(text: &str) -> NewChatItem {
    NewChatItem {
        turn_id: Some("t1".into()),
        kind: "user_message".into(),
        payload: json!({ "text": text }),
    }
}

#[tokio::test]
async fn projects_and_conversations_round_trip() {
    let (store, path) = open("round-trip").await;
    let project = store
        .create_project(NewProject {
            path: "/work/helm".into(),
            name: "helm".into(),
            color: Some("terracotta".into()),
        })
        .await
        .unwrap();

    let first = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .title("修复分页")
                .build(),
        )
        .await
        .unwrap();
    let second = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Task)
                .project_id(project.id.clone())
                .agent_id("claude-acp")
                .parent_id(first.id.clone())
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(first.status, ConversationStatus::Idle);
    assert_eq!(first.options, json!({}));

    store
        .set_conversation_status(&first.id, ConversationStatus::Running)
        .await
        .unwrap();
    store.set_acp_session(&first.id, "sess-1").await.unwrap();

    // Reopening reads what was written, so migrations are idempotent too.
    store.close().await;
    let store = Store::open(&path).await.unwrap();
    let project = store.project(&project.id).await.unwrap().unwrap();
    assert_eq!(project.color.as_deref(), Some("terracotta"));

    let listed = store.list_conversations(Some(&project.id)).await.unwrap();
    assert_eq!(listed.len(), 2);
    let find = |id| listed.iter().find(|c| &c.id == id).unwrap();
    let (first, second) = (find(&first.id), find(&second.id));
    assert_eq!(first.status, ConversationStatus::Running);
    assert_eq!(first.acp_session_id.as_deref(), Some("sess-1"));
    assert_eq!(second.parent_id.as_ref(), Some(&first.id));
    assert!(store.list_conversations(None).await.unwrap().is_empty());

    let missing = store
        .set_acp_session(&helm_store::ConversationId::random(), "x")
        .await;
    assert!(matches!(missing, Err(StoreError::NotFound(_))));
}

#[tokio::test]
async fn chat_items_are_numbered_and_paged() {
    let (store, _) = open("chat-items").await;
    let conversation = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();

    for index in 1..=5 {
        let item = store
            .append_chat_item(&conversation.id, message(&format!("m{index}")))
            .await
            .unwrap();
        assert_eq!(item.seq, index);
    }

    let after = store
        .chat_items_after(&conversation.id, 3, 10)
        .await
        .unwrap();
    let seqs: Vec<_> = after.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, vec![4, 5]);
    assert_eq!(after[0].payload, json!({ "text": "m4" }));

    let latest = store
        .chat_items_before(&conversation.id, i64::MAX, 2)
        .await
        .unwrap();
    let seqs: Vec<_> = latest.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, vec![4, 5], "latest page, oldest first");
    let above = store
        .chat_items_before(&conversation.id, 4, 2)
        .await
        .unwrap();
    let seqs: Vec<_> = above.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, vec![2, 3]);
}

#[tokio::test]
async fn concurrent_appends_get_distinct_seqs() {
    let (store, _) = open("concurrent").await;
    let conversation = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();

    let appends = (0..20).map(|index| {
        let store = store.clone();
        let id = conversation.id.clone();
        tokio::spawn(async move {
            store
                .append_chat_item(&id, message(&index.to_string()))
                .await
        })
    });
    let mut seqs = Vec::new();
    for append in appends {
        seqs.push(append.await.unwrap().unwrap().seq);
    }
    seqs.sort_unstable();
    assert_eq!(seqs, (1..=20).collect::<Vec<_>>());
}

#[tokio::test]
async fn items_update_in_place_and_active_turns_are_interrupted() {
    let (store, _) = open("update-interrupt").await;
    let conversation = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    let item = store
        .append_chat_item(&conversation.id, message("hel"))
        .await
        .unwrap();
    let updated = store
        .update_chat_item(
            &conversation.id,
            item.seq,
            &json!({ "text": "hello" }),
        )
        .await
        .unwrap();
    assert_eq!(
        (updated.seq, updated.payload),
        (item.seq, json!({ "text": "hello" }))
    );
    assert!(matches!(
        store
            .update_chat_item(&conversation.id, 99, &json!({}))
            .await,
        Err(StoreError::NotFound(_))
    ));

    store
        .set_conversation_status(&conversation.id, ConversationStatus::Waiting)
        .await
        .unwrap();
    let interrupted = store.interrupt_active_conversations().await.unwrap();
    assert_eq!(interrupted, vec![conversation.id.clone()]);
    let status = store
        .conversation(&conversation.id)
        .await
        .unwrap()
        .unwrap()
        .status;
    assert_eq!(status, ConversationStatus::Idle);
    assert!(
        store
            .interrupt_active_conversations()
            .await
            .unwrap()
            .is_empty()
    );
}

/// A project to hold tasks.
async fn project(store: &Store) -> helm_store::Project {
    store
        .create_project(NewProject {
            path: "/work/tasks".into(),
            name: "tasks".into(),
            color: None,
        })
        .await
        .expect("project")
}

/// A pending task titled `title` in `project`, depending on `depends_on`.
fn new_task(
    project: &helm_store::Project,
    title: &str,
    depends_on: Vec<TaskId>,
) -> NewTask {
    NewTask::builder()
        .project_id(project.id.clone())
        .title(title)
        .agent_id("codex-acp")
        .depends_on(depends_on)
        .build()
}

#[tokio::test]
async fn tasks_update_only_what_is_given_and_know_their_dependents() {
    let (store, _) = open("tasks").await;
    let project = project(&store).await;
    let first = store
        .create_task(new_task(&project, "first", Vec::new()))
        .await
        .unwrap();
    assert_eq!(first.status, TaskStatus::Pending);
    let second = store
        .create_task(new_task(&project, "second", vec![first.id.clone()]))
        .await
        .unwrap();

    let updated = store
        .update_task(
            &UpdateTask::builder()
                .id(first.id.clone())
                .body("details".to_owned())
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(
        (updated.title.as_str(), updated.body.as_str()),
        ("first", "details"),
        "an absent field stays"
    );
    assert_eq!(updated.agent_id, "codex-acp");

    assert!(store.task_has_dependents(&first.id).await.unwrap());
    assert!(!store.task_has_dependents(&second.id).await.unwrap());
    let cleared = store
        .update_task(
            &UpdateTask::builder()
                .id(second.id.clone())
                .depends_on(Vec::new())
                .build(),
        )
        .await
        .unwrap();
    assert!(cleared.depends_on.is_empty());
    assert!(!store.task_has_dependents(&first.id).await.unwrap());

    store.delete_task(&first.id).await.unwrap();
    assert!(store.task(&first.id).await.unwrap().is_none());
    assert!(matches!(
        store.delete_task(&first.id).await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn only_a_pending_task_starts_and_a_refused_start_writes_nothing() {
    let (store, _) = open("task-start").await;
    let project = project(&store).await;
    let task = store
        .create_task(new_task(&project, "work", Vec::new()))
        .await
        .unwrap();
    let conversation = || {
        NewConversation::builder()
            .kind(ConversationKind::Task)
            .project_id(project.id.clone())
            .agent_id("codex-acp")
            .build()
    };
    let (started, run) = store
        .start_task(&task.id, conversation(), "/wt/work", "helm/work", "abc")
        .await
        .unwrap();
    assert_eq!(started.status, TaskStatus::Running);
    assert_eq!(started.conversation_id.as_ref(), Some(&run.id));
    assert_eq!(started.start_commit.as_deref(), Some("abc"));
    assert_eq!(run.worktree.as_deref(), Some("/wt/work"));
    assert_eq!(run.branch.as_deref(), Some("helm/work"));

    let again = store
        .start_task(&task.id, conversation(), "/wt/other", "helm/x", "def")
        .await;
    assert!(matches!(again, Err(StoreError::NotFound(_))));
    let conversations =
        store.list_conversations(Some(&project.id)).await.unwrap();
    assert_eq!(conversations.len(), 1, "the refused start was rolled back");
    let task = store.existing_task(&task.id).await.unwrap();
    assert_eq!(task.start_commit.as_deref(), Some("abc"));
}

#[tokio::test]
async fn accounts_round_trip_and_free_their_conversations() {
    use helm_store::{Account, AccountId};

    let (store, _) = open("accounts").await;
    let account = Account::builder()
        .id(AccountId::random())
        .agent_id("codex-acp")
        .label("工作号")
        .home_dir("/tmp/helm-accounts/codex-acp/a".into())
        .created_at(1)
        .build();
    store.create_account(&account).await.unwrap();
    assert_eq!(
        store.list_accounts().await.unwrap(),
        std::slice::from_ref(&account)
    );

    let renamed = store.rename_account(&account.id, "个人号").await.unwrap();
    assert_eq!(renamed.label, "个人号");
    store
        .set_account_email(&account.id, Some("me@example.invalid"))
        .await
        .unwrap();
    let read = store.account(&account.id).await.unwrap().unwrap();
    assert_eq!(read.email.as_deref(), Some("me@example.invalid"));

    let conversation = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    store
        .set_conversation_account(&conversation.id, Some(&account.id), true)
        .await
        .unwrap();
    assert_eq!(
        store.conversations_on_account(&account.id).await.unwrap(),
        std::slice::from_ref(&conversation.id)
    );
    let assigned = store.conversation(&conversation.id).await.unwrap().unwrap();
    assert!(assigned.account_pinned);
    // A turn's usage is the account's the conversation runs as.
    store
        .record_usage(
            &helm_protocol::model::TurnUsage::builder()
                .conversation_id(conversation.id.clone())
                .input_tokens(3)
                .output_tokens(2)
                .cached_tokens(0)
                .at(1)
                .build(),
        )
        .await
        .unwrap();
    let used = store.usage_of(&conversation.id).await.unwrap();
    assert_eq!(
        used.first().and_then(|turn| turn.account_id.as_ref()),
        Some(&account.id)
    );
    store.set_account_limited(&account.id, 42).await.unwrap();
    store.set_account_used(&account.id).await.unwrap();
    let read = store.account(&account.id).await.unwrap().unwrap();
    assert_eq!(read.limited_until, Some(42));
    assert!(read.last_used_at.is_some());

    store.delete_account(&account.id).await.unwrap();
    assert!(store.list_accounts().await.unwrap().is_empty());
    let freed = store.conversation(&conversation.id).await.unwrap().unwrap();
    assert_eq!(freed.account_id, None);
    assert!(matches!(
        store.delete_account(&account.id).await,
        Err(StoreError::NotFound(_))
    ));
    assert!(matches!(
        store.rename_account(&account.id, "x").await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn only_a_last_usage_limit_with_a_continue_time_is_pending() {
    use helm_protocol::model::{ChatContent, UsageLimitItem};

    let (store, _) = open("resumes").await;
    let limit = |continue_at| {
        ChatContent::UsageLimit(UsageLimitItem {
            resets_at: Some(1),
            switched_to: None,
            continue_at,
        })
        .into_new_item(None)
    };
    let mut ids = Vec::new();
    for _ in 0..3 {
        let conversation = store
            .create_conversation(
                NewConversation::builder()
                    .kind(ConversationKind::Chat)
                    .agent_id("codex-acp")
                    .build(),
            )
            .await
            .unwrap();
        ids.push(conversation.id);
    }
    let [waiting, settled, cancelled] = ids.as_slice() else {
        unreachable!("three conversations");
    };
    store
        .append_chat_item(waiting, limit(Some(5)))
        .await
        .unwrap();
    store
        .append_chat_item(settled, limit(Some(5)))
        .await
        .unwrap();
    store
        .append_chat_item(settled, message("go on"))
        .await
        .unwrap();
    store
        .append_chat_item(cancelled, limit(None))
        .await
        .unwrap();

    let pending = store.pending_resumes().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending.first().map(|item| &item.conversation_id),
        Some(waiting)
    );
}

#[tokio::test]
async fn a_fork_copies_only_the_items_before_its_point() {
    let (store, _) = open("fork").await;
    let from = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .title("chat")
                .build(),
        )
        .await
        .unwrap();
    for text in ["one", "two", "three"] {
        store
            .append_chat_item(&from.id, message(text))
            .await
            .unwrap();
    }
    let to = store
        .fork_conversation(&from, 3, Some("forked-session"))
        .await
        .unwrap();
    assert_ne!(to.id, from.id);
    assert_eq!(to.title, "chat");
    assert_eq!(to.acp_session_id.as_deref(), Some("forked-session"));
    let copied = store.chat_items_after(&to.id, 0, 10).await.unwrap();
    assert_eq!(
        copied.iter().map(|item| item.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
    // The fork goes on numbering after them.
    let next = store
        .append_chat_item(&to.id, message("again"))
        .await
        .unwrap();
    assert_eq!(next.seq, 3);
}

#[tokio::test]
async fn only_an_untitled_conversation_is_named() {
    let (store, _) = open("name").await;
    let untitled = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    assert!(
        store
            .name_conversation(&untitled.id, "first")
            .await
            .unwrap()
    );
    // Named once: a later message does not rename it.
    assert!(
        !store
            .name_conversation(&untitled.id, "second")
            .await
            .unwrap()
    );
    let named = store.conversation(&untitled.id).await.unwrap().unwrap();
    assert_eq!(named.title, "first");
}

#[tokio::test]
async fn unread_and_queue_are_kept_without_reordering() {
    let (store, _) = open("unread-queue").await;
    let chat = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    store.set_conversation_unread(&chat.id, true).await.unwrap();
    let marked = store.conversation(&chat.id).await.unwrap().unwrap();
    assert!(marked.unread);
    assert_eq!(
        marked.updated_at, chat.updated_at,
        "the list keeps its order"
    );

    assert_eq!(
        store
            .conversation_queue::<serde_json::Value>(&chat.id)
            .await
            .unwrap(),
        None
    );
    let entries = serde_json::json!({ "entries": [{ "text": "next" }] });
    store
        .set_conversation_queue(&chat.id, Some(&entries))
        .await
        .unwrap();
    store
        .set_conversation_queue(&chat.id, Some(&entries))
        .await
        .unwrap();
    assert_eq!(
        store
            .conversation_queue::<serde_json::Value>(&chat.id)
            .await
            .unwrap(),
        Some(entries)
    );
    store
        .set_conversation_queue(&chat.id, None::<&serde_json::Value>)
        .await
        .unwrap();
    assert_eq!(
        store
            .conversation_queue::<serde_json::Value>(&chat.id)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn usage_is_summed_per_local_day_model_and_account() {
    let (store, _) = open("usage-summary").await;
    let chat = |agent: &'static str| {
        let store = store.clone();
        async move {
            store
                .create_conversation(
                    NewConversation::builder()
                        .kind(ConversationKind::Chat)
                        .agent_id(agent)
                        .build(),
                )
                .await
                .unwrap()
        }
    };
    let (codex, claude) = (chat("codex-acp").await, chat("claude-acp").await);
    let day = 24 * 60 * 60 * 1000;
    let now = helm_store::now_ms();
    let turns = [
        (&codex, "gpt", 100, None, now),
        (&codex, "gpt", 100, None, now),
        (&claude, "sonnet", 10, Some(500), now),
        (&codex, "gpt", 100, None, now - 2 * day),
        // Out of a week's range.
        (&codex, "gpt", 100, None, now - 40 * day),
    ];
    for (chat, model, tokens, cost, at) in turns {
        store
            .record_usage(
                &helm_protocol::model::TurnUsage::builder()
                    .conversation_id(chat.id.clone())
                    .model(Some(model.to_owned()))
                    .input_tokens(tokens)
                    .output_tokens(1)
                    .cached_tokens(tokens / 2)
                    .cost_micros(cost)
                    .at(at)
                    .build(),
            )
            .await
            .unwrap();
    }

    let week = store.usage_summary(7, None).await.unwrap();
    assert_eq!(week.totals.turns, 4);
    assert_eq!(week.totals.input_tokens, 310);
    assert_eq!(week.totals.cost_micros, Some(500));
    assert_eq!(week.totals.priced_turns, 1, "codex reports no cost");
    let per_day: Vec<i64> = week.days.iter().map(|d| d.totals.turns).collect();
    assert_eq!(per_day, [0, 0, 0, 0, 1, 0, 3], "every day, empty ones too");
    let models: Vec<_> = week
        .models
        .iter()
        .map(|m| (m.agent_id.as_str(), m.model.as_deref(), m.totals.turns))
        .collect();
    assert_eq!(
        models,
        [
            ("codex-acp", Some("gpt"), 3),
            ("claude-acp", Some("sonnet"), 1)
        ]
    );
    assert_eq!(week.accounts.len(), 2);
    assert!(week.accounts.iter().all(|a| a.account_id.is_none()));

    let claude_only = store.usage_summary(7, Some("claude-acp")).await.unwrap();
    assert_eq!(claude_only.totals.turns, 1);
    let today = store.usage_summary(1, None).await.unwrap();
    assert_eq!(today.days.len(), 1);
    assert_eq!(today.totals.turns, 3);
    let empty = store.usage_summary(7, Some("gemini")).await.unwrap();
    assert_eq!(empty.totals.cost_micros, None);
    assert_eq!(empty.days.len(), 7);
}

#[tokio::test]
async fn schedules_are_claimed_once_and_keep_their_latest_run() {
    use helm_protocol::schedule::{
        RunStatus, Schedule, ScheduleRun, ScheduleSpec, ScheduleTarget,
    };

    let (store, _) = open("schedules").await;
    let schedule = |next: Option<i64>| {
        Schedule::builder()
            .title("morning".to_owned())
            .spec(ScheduleSpec::Hourly { every: 1 })
            .target(ScheduleTarget::NewChat {
                agent_id: "codex-acp".into(),
                project_id: None,
                text: "hi".into(),
                options: json!({}),
            })
            .next_run_at(next)
            .created_at(1)
            .updated_at(1)
            .build()
    };
    let due = store.insert_schedule(&schedule(Some(100))).await.unwrap();
    let later = store.insert_schedule(&schedule(Some(500))).await.unwrap();
    let mut paused = schedule(Some(50));
    paused.enabled = false;
    store.insert_schedule(&paused).await.unwrap();

    assert_eq!(store.next_schedule_run().await.unwrap(), Some(100));
    let ids = |list: Vec<Schedule>| {
        list.into_iter().map(|s| s.id).collect::<Vec<_>>()
    };
    assert_eq!(
        ids(store.due_schedules(200).await.unwrap()),
        std::slice::from_ref(&due.id)
    );

    // The first claim wins; a stale one finds the run moved.
    let claimed = store.claim_schedule(&due.id, Some(100), Some(3700)).await;
    assert_eq!(claimed.unwrap().unwrap().next_run_at, Some(3700));
    assert!(
        store
            .claim_schedule(&due.id, Some(100), Some(3700))
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.due_schedules(200).await.unwrap().is_empty());

    for (started_at, status) in [
        (10, RunStatus::Failed),
        (20, RunStatus::Started),
        (20, RunStatus::Skipped),
    ] {
        let run = ScheduleRun::builder()
            .schedule_id(due.id.clone())
            .due_at(started_at)
            .started_at(started_at)
            .status(status)
            .build();
        store.record_schedule_run(&run).await.unwrap();
    }
    let listed = store.list_schedules().await.unwrap();
    let last = |id| {
        listed
            .iter()
            .find(|s| &s.id == id)
            .unwrap()
            .last_run
            .clone()
    };
    assert_eq!(
        last(&due.id).unwrap().status,
        RunStatus::Skipped,
        "latest of a tie"
    );
    assert_eq!(last(&later.id), None);

    let page = store.schedule_runs(&due.id, i64::MAX, 2).await.unwrap();
    assert_eq!(
        page.iter().map(|r| r.status).collect::<Vec<_>>(),
        [RunStatus::Skipped, RunStatus::Started]
    );
    let rest = store.schedule_runs(&due.id, 20, 10).await.unwrap();
    assert_eq!(
        rest.iter().map(|r| r.status).collect::<Vec<_>>(),
        [RunStatus::Failed]
    );

    assert!(store.mark_schedule_runs_seen(&due.id).await.unwrap());
    assert!(
        !store.mark_schedule_runs_seen(&due.id).await.unwrap(),
        "nothing left unseen"
    );
    let seen = store.existing_schedule(&due.id).await.unwrap();
    assert!(seen.last_run.as_ref().unwrap().seen);

    // A save from a stale read does not undo the claim above.
    let mut stale = seen.clone();
    stale.title = "renamed".into();
    assert!(
        store
            .save_schedule(&stale, Some(100))
            .await
            .unwrap()
            .is_none()
    );
    let saved = store.save_schedule(&stale, Some(3700)).await.unwrap();
    assert_eq!(saved.unwrap().title, "renamed");

    assert!(store.delete_schedule(&due.id).await.unwrap());
    assert!(
        store
            .schedule_runs(&due.id, i64::MAX, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!store.delete_schedule(&due.id).await.unwrap());
}

#[tokio::test]
async fn only_quiet_idle_chats_are_archived_and_archived_ones_can_go() {
    let (store, _) = open("archive").await;
    let project = project(&store).await;
    let chat = || {
        NewConversation::builder()
            .kind(ConversationKind::Chat)
            .project_id(project.id.clone())
            .agent_id("codex-acp")
            .build()
    };
    let quiet = store.create_conversation(chat()).await.unwrap();
    store
        .append_chat_item(&quiet.id, message("old"))
        .await
        .unwrap();
    let running = store.create_conversation(chat()).await.unwrap();
    store
        .set_conversation_status(&running.id, ConversationStatus::Running)
        .await
        .unwrap();
    let task = store
        .create_task(new_task(&project, "work", Vec::new()))
        .await
        .unwrap();
    let (_, run) = store
        .start_task(
            &task.id,
            NewConversation::builder()
                .kind(ConversationKind::Task)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .build(),
            "/wt/work",
            "helm/work",
            "abc",
        )
        .await
        .unwrap();
    // Everything above is older than the cutoff; this one talks after it.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let cutoff = helm_store::now_ms();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let recent = store.create_conversation(chat()).await.unwrap();
    store
        .append_chat_item(&recent.id, message("new"))
        .await
        .unwrap();

    let archived = store.archive_stale_conversations(cutoff).await.unwrap();
    assert_eq!(
        archived,
        std::slice::from_ref(&quiet.id),
        "running {} task {}",
        running.id,
        run.id
    );
    let listed = store.list_conversations(Some(&project.id)).await.unwrap();
    assert!(listed.iter().all(|c| c.id != quiet.id), "out of the list");
    let held = store.list_archived_conversations().await.unwrap();
    assert_eq!(held.len(), 1);
    assert!(held[0].archived_at.is_some());

    let back = store
        .set_conversation_archived(&quiet.id, false)
        .await
        .unwrap();
    assert_eq!(back.archived_at, None);
    store
        .set_conversation_archived(&quiet.id, true)
        .await
        .unwrap();
    // A delegation it started goes with it, rather than surfacing alone.
    let child = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .parent_id(quiet.id.clone())
                .build(),
        )
        .await
        .unwrap();
    let deleted = store.delete_conversation(&quiet.id).await.unwrap();
    assert_eq!(deleted.len(), 2, "{deleted:?}");
    assert!(store.conversation(&quiet.id).await.unwrap().is_none());
    assert!(store.conversation(&child.id).await.unwrap().is_none());
    assert!(
        store
            .list_archived_conversations()
            .await
            .unwrap()
            .is_empty()
    );
}
