//! The right panel's file, terminal and Git tabs against a real core and
//! daemon, driven headless (`docs/specs/M3-tasks.md` §5). Needs git and a
//! shell; no agent.

mod common;

use std::time::Duration;

use helm_protocol::model::{NewProject, NewTask};

/// How long the shell may take to connect, load or answer.
const LOAD: Duration = Duration::from_secs(10);

/// Serves a daemon and a core in a fresh home with project `shop` (a git
/// repository) and two pending tasks in it, `Tidy` and `Polish`.
fn serve() -> common::Served {
    common::serve("workbench", async |client, home| {
        let repo = home.join("shop");
        common::git_repo(&repo, "# shop\n\nHello from shop.\n");
        let project = client
            .call(NewProject {
                path: repo,
                name: "shop".into(),
                color: None,
            })
            .await
            .expect("project created");
        for title in ["Tidy", "Polish"] {
            client
                .call(
                    NewTask::builder()
                        .project_id(project.id.clone())
                        .title(title)
                        .agent_id("codex-acp")
                        .build(),
                )
                .await
                .expect("task created");
        }
    })
}

#[test]
fn workbench_tabs_act_in_the_project() {
    let served = serve();
    let repo = served.paths.home().join("shop");
    let mut app = common::start_app(&served);
    app.wait_for_within("text:shop", LOAD)
        .expect("project loaded");
    app.press("text:/^任务$/ >> nth=0").expect("board opened");
    app.wait_for_within("label:任务：Tidy", LOAD)
        .expect("task listed");
    app.press("label:任务：Tidy").expect("task opened");
    app.press("label:切换右侧面板").expect("panel opened");

    // Files: listed, filtered, opened, previewed, edited and saved.
    app.press("label:面板：文件").expect("files tab");
    app.wait_for_within("label:文件：README.md", LOAD)
        .expect("files listed");
    app.type_text("label:筛选文件", "read").expect("filtered");
    app.press("label:文件：README.md").expect("file opened");
    app.wait_for_within("label:文件编辑器", LOAD)
        .expect("editor shown");
    app.press("label:预览").expect("preview on");
    app.wait_for_within("text:Hello from shop.", LOAD)
        .expect("markdown rendered");
    app.press("label:编辑").expect("preview off");
    app.type_text("label:文件编辑器", "Edited. ")
        .expect("edited");
    app.press("label:保存文件").expect("saved");
    app.wait_for_within("text:已保存 README.md", LOAD)
        .expect("save confirmed");
    let saved =
        std::fs::read_to_string(repo.join("README.md")).expect("readme");
    assert!(saved.contains("Edited. "), "{saved:?}");

    // Git: the edit is uncommitted; committing it clears the list.
    app.press("label:面板：Git").expect("git tab");
    app.wait_for_within("text:main", LOAD)
        .expect("branch shown");
    app.wait_for("text:1 个改动 · ↑0 ↓0").expect("edit listed");
    app.type_text("label:提交信息", "Edit readme")
        .expect("message typed");
    app.press("label:提交全部改动").expect("committed");
    app.wait_for_within("text:干净 · ↑0 ↓0", LOAD)
        .expect("nothing left");
    app.wait_for("text:/^已提交 [0-9a-f]{7}$/")
        .expect("commit named");

    // Terminal: a shell in the folder answers, its output survives a tab
    // switch, and closing ends it.
    app.press("label:面板：终端").expect("terminal tab");
    app.press("label:打开终端").expect("terminal opened");
    app.wait_for_within("label:终端", LOAD)
        .expect("terminal shown");
    app.wait_for_within("text:/shop/", LOAD)
        .expect("folder shown");
    app.type_text("label:终端", "echo helm-$((40+2))\n")
        .expect("command typed");
    app.wait_for_within("text:/^helm-42$/", LOAD)
        .expect("shell answered");
    app.press("label:面板：文件").expect("away");
    app.press("label:面板：终端").expect("back");
    app.wait_for_within("text:/^helm-42$/", LOAD)
        .expect("output replayed");
    app.press("label:关闭终端").expect("terminal closed");
    app.wait_for_within("label:打开终端", LOAD)
        .expect("can open again");
    app.wait_for("text:终端已关闭").expect("close told");

    // A shell that exits on its own says how.
    app.press("label:打开终端").expect("terminal opened again");
    app.wait_for_within("label:关闭终端", LOAD)
        .expect("terminal shown");
    app.type_text("label:终端", "exit 3\n").expect("exit typed");
    app.wait_for_within("text:终端已退出（3）", LOAD)
        .expect("exit code told");

    // Unsaved edits keep the editor open, and switching to another task
    // closes it: the edit never reaches that task's folder.
    app.press("label:面板：文件").expect("files again");
    app.wait_for_within("label:文件编辑器", LOAD)
        .expect("README still open");
    app.type_text("label:文件编辑器", "Unsaved. ")
        .expect("edited again");
    app.press("label:返回文件列表").expect("back pressed");
    app.wait_for_within("text:有未保存的修改，请先保存", LOAD)
        .expect("unsaved edits kept");
    app.press("label:返回任务看板").expect("board again");
    app.press("label:任务：Polish").expect("other task opened");
    app.wait_for_gone("label:文件编辑器", LOAD)
        .expect("editor closed");
    app.wait_for_within("label:文件：README.md", LOAD)
        .expect("other task's files listed");
    let kept = std::fs::read_to_string(repo.join("README.md")).expect("readme");
    assert!(!kept.contains("Unsaved. "), "{kept:?}");
}
