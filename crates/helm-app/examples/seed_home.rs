//! Fills a Helm home with realistic data for looking at the UI: a git
//! project, a conversation with one real Codex turn, and tasks in every
//! state, one in review with real changes. Development only.
//!
//! ```bash
//! cargo run -p helm-app --example seed_home -- /tmp/helm-ui-home
//! HELM_HOME=/tmp/helm-ui-home cargo run -p helm-app
//! ```
//!
//! Needs git, the network (npx fetches codex-acp) and a Codex login.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    ClientKind, CoreEndpoint, CoreEvent, MoveTask, RespondPermission,
    RpcNotification, SendMessage, StartMode, StartTask, SubmitTask,
};
use helm_protocol::model::{
    ChatContent, ConversationId, ConversationKind, NewConversation, NewProject,
    NewTask, TaskStatus,
};
use helm_store::Store;
use tokio::sync::mpsc;

/// Longest one agent turn may take.
const TURN: Duration = Duration::from_secs(300);

/// Runs `git` in `dir`, panicking on failure: a seed that half works is
/// worse than none.
fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?} failed");
}

/// A small shop repository with a few files and one commit.
fn make_repo(repo: &Path) {
    std::fs::create_dir_all(repo.join("src")).expect("repo dir");
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "seed@example.invalid"]);
    git(repo, &["config", "user.name", "Helm seed"]);
    std::fs::write(
        repo.join("README.md"),
        "# shop\n\nA tiny order service.\n\n## Run\n\n```sh\ncargo run\n```\n",
    )
    .expect("readme");
    std::fs::write(
        repo.join("src/order.rs"),
        "/// One order.\npub struct Order {\n    pub id: u64,\n    pub total_cents: i64,\n}\n\n\
         /// Orders of page `page`, `size` per page.\npub fn page(orders: &[Order], page: usize, size: usize) -> &[Order] {\n    \
         let start = page * size;\n    &orders[start..start + size]\n}\n",
    )
    .expect("order.rs");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "init"]);
}

/// Waits for the end of the current turn of `conversation_id`, allowing
/// whatever the agent asks for.
async fn finish_turn(
    client: &CoreClient,
    notifications: &mut mpsc::UnboundedReceiver<RpcNotification>,
    conversation_id: &ConversationId,
) {
    let turn = async {
        loop {
            let notification =
                notifications.recv().await.expect("core stays up");
            let Ok(CoreEvent::ChatItem(item)) =
                CoreEvent::try_from(notification)
            else {
                continue;
            };
            if &item.conversation_id != conversation_id {
                continue;
            }
            match ChatContent::try_from(&item) {
                Ok(ChatContent::Permission(request))
                    if request.outcome.is_none() =>
                {
                    let allow = request
                        .options
                        .iter()
                        .find(|choice| choice.kind.starts_with("allow"))
                        .map(|choice| choice.option_id.clone());
                    let _ = client
                        .call(RespondPermission {
                            conversation_id: conversation_id.clone(),
                            request_id: request.request_id.clone(),
                            option_id: allow,
                        })
                        .await;
                }
                Ok(ChatContent::TurnEnd(_)) => return,
                _ => {}
            }
        }
    };
    tokio::time::timeout(TURN, turn)
        .await
        .expect("the turn ended in time");
}

#[tokio::main]
async fn main() {
    let home = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: seed_home <helm home>"),
    );
    let _ = std::fs::remove_dir_all(&home);
    let repo = home.join("shop");
    make_repo(&repo);
    let paths = HelmPaths::new(home.clone());

    let daemon = Server::bind(&paths.daemon_socket(), "seed")
        .await
        .expect("daemon binds");
    tokio::spawn(daemon.run(std::future::pending()));
    let server = CoreServer::bind(&paths, "seed").await.expect("core binds");
    let store = Store::open(&paths.database()).await.expect("store opens");
    tokio::spawn(server.run(store, std::future::pending()));
    let bytes = std::fs::read(paths.core_file()).expect("core.json");
    let endpoint: CoreEndpoint =
        serde_json::from_slice(&bytes).expect("core.json parses");
    let (client, mut notifications) =
        CoreClient::connect(&endpoint, ClientKind::Desktop)
            .await
            .expect("connects");

    let project = client
        .call(NewProject {
            path: repo.clone(),
            name: "shop".into(),
            color: None,
        })
        .await
        .expect("project");

    // A conversation with a real turn: a tool call and a Markdown reply.
    let chat = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .title("看看分页函数有什么问题")
                .options(serde_json::json!({ "mode": "read-only" }))
                .build(),
        )
        .await
        .expect("conversation");
    client
        .call(
            SendMessage::builder()
                .conversation_id(chat.id.clone())
                .text("读一下 src/order.rs，用中文列出 page 函数的问题，并给出修改后的代码。")
                .build(),
        )
        .await
        .expect("turn starts");
    finish_turn(&client, &mut notifications, &chat.id).await;
    println!("conversation done");

    // Tasks: one in review with real changes, one done, two pending (one
    // waiting on another), one cancelled.
    let task = |title: &str, body: &str| {
        NewTask::builder()
            .project_id(project.id.clone())
            .title(title)
            .body(body)
            .agent_id("codex-acp")
            .build()
    };
    let fix = client
        .call(task(
            "修复订单列表分页越界",
            "`page` 在最后一页会越界 panic，改成安全的切片，并补一个测试。",
        ))
        .await
        .expect("task");
    client
        .call(task(
            "给 README 补充接口说明",
            "说明 `Order` 和 `page` 的用法。",
        ))
        .await
        .expect("task");
    client
        .call(
            NewTask::builder()
                .project_id(project.id.clone())
                .title("分页参数改成游标")
                .body("等越界修复完成后再做。")
                .agent_id("codex-acp")
                .depends_on(vec![fix.id.clone()])
                .build(),
        )
        .await
        .expect("task");
    let done = client.call(task("初始化仓库", "")).await.expect("task");
    client
        .call(MoveTask {
            id: done.id,
            status: TaskStatus::Done,
        })
        .await
        .expect("done");
    let dropped = client
        .call(task("改用 PostgreSQL", "暂时不做。"))
        .await
        .expect("task");
    client
        .call(helm_protocol::core::CancelTask { id: dropped.id })
        .await
        .expect("cancelled");

    let started = client
        .call(StartTask {
            id: fix.id.clone(),
            mode: StartMode::Direct,
        })
        .await
        .expect("task starts");
    let conversation_id = started.conversation_id.expect("task conversation");
    finish_turn(&client, &mut notifications, &conversation_id).await;
    client
        .call(SubmitTask { id: fix.id })
        .await
        .expect("submitted");
    println!("seeded {}", home.display());
}
