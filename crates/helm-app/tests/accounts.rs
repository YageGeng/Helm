//! Settings → 账号 against a real core, driven headless
//! (`docs/specs/M5-accounts.md` §3.7). Accounts are added through the
//! RPC without any login, so no agent configuration is read or linked.

mod common;

use std::time::Duration;

use helm_protocol::core::AddAccount;

/// How long the shell may take to connect and load.
const LOAD: Duration = Duration::from_secs(10);

#[test]
fn settings_lists_renames_and_deletes_accounts() {
    let served = common::serve("accounts", async |client, _| {
        client
            .call(AddAccount {
                agent_id: "codex-acp".into(),
                label: "工作号".into(),
            })
            .await
            .expect("account added");
    });
    let mut app = common::start_app(&served);

    app.wait_for_within("label:设置", LOAD)
        .expect("status bar shown");
    app.press("label:设置").expect("settings opened");
    app.press("label:设置分区：账号")
        .expect("accounts section opened");
    app.wait_for_within("text:工作号", LOAD)
        .expect("account listed");
    app.wait_for("text:未登录").expect("not signed in yet");
    // No credential file, so the core never asks for its quota.
    app.wait_for("text:额度未知")
        .expect("quota unknown without a reading");

    app.press("label:改名：工作号").expect("rename opened");
    app.wait_for("label:账号名称").expect("name field shown");
    app.clear("label:账号名称").expect("name cleared");
    app.type_text("label:账号名称", "个人号")
        .expect("name typed");
    app.press("label:保存").expect("name saved");
    app.wait_for_within("text:个人号", LOAD)
        .expect("renamed account listed");

    app.press("label:删除：个人号").expect("delete asked");
    app.press("label:确认删除").expect("delete confirmed");
    app.wait_for_gone("text:个人号", LOAD)
        .expect("account removed");
    assert!(
        std::fs::read_dir(served.paths.accounts_dir().join("codex-acp"))
            .expect("agent folder stays")
            .next()
            .is_none(),
        "the account's directory is removed"
    );
}
