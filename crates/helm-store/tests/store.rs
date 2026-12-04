//! Store behavior against a real SQLite file.

use std::path::PathBuf;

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
    store
        .set_project_settings(&project.id, &json!({ "worktrees": true }))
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
    store.pin_conversation(&second.id, true).await.unwrap();

    // Reopening reads what was written, so migrations are idempotent too.
    store.close().await;
    let store = Store::open(&path).await.unwrap();
    let project = store.project(&project.id).await.unwrap().unwrap();
    assert_eq!(project.settings, json!({ "worktrees": true }));
    assert_eq!(project.color.as_deref(), Some("terracotta"));

    let listed = store.list_conversations(Some(&project.id)).await.unwrap();
    let ids: Vec<_> = listed.iter().map(|c| c.id.clone()).collect();
    assert_eq!(
        ids,
        vec![second.id.clone(), first.id.clone()],
        "pinned first"
    );
    let first = &listed[1];
    assert_eq!(first.status, ConversationStatus::Running);
    assert_eq!(first.acp_session_id.as_deref(), Some("sess-1"));
    assert_eq!(listed[0].parent_id.as_ref(), Some(&first.id));

    store.archive_conversation(&second.id, true).await.unwrap();
    assert_eq!(
        store
            .list_conversations(Some(&project.id))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(store.list_conversations(None).await.unwrap().is_empty());

    let missing = store
        .rename_conversation(&helm_store::ConversationId::random(), "x")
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
async fn deleting_a_project_removes_its_conversations_and_items() {
    let (store, _) = open("cascade").await;
    let project = store
        .create_project(NewProject {
            path: "/work/gone".into(),
            name: "gone".into(),
            color: None,
        })
        .await
        .unwrap();
    let conversation = store
        .create_conversation(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    store
        .append_chat_item(&conversation.id, message("hi"))
        .await
        .unwrap();

    store.delete_project(&project.id).await.unwrap();
    assert!(
        store
            .conversation(&conversation.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .chat_items_after(&conversation.id, 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.list_projects().await.unwrap().is_empty());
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
