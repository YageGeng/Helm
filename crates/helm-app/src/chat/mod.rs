//! The chat page: a conversation's items as they stream in, the
//! permission dock and the composer (`docs/specs/M2-session.md` §2.7).

mod delegation;
mod discussion;
mod markdown;

use std::collections::{HashMap, HashSet};

use helm_protocol::core::{
    CancelResume, CancelTurn, CoreEvent, Delivery, ForkConversation,
    ListChatItems, RespondPermission, RpcNotification, SendMessage,
};
use helm_protocol::model::{
    ChatContent, ChatItem, ConversationId, PermissionChoice, PermissionItem,
    PermissionOutcome, StopReason,
};
use nsh_base::{input, text_view, theme};
use nsh_core::LineHeight;
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;
use tokio::sync::mpsc;
use typed_builder::TypedBuilder;

pub(crate) use self::delegation::state_label;
pub(crate) use self::discussion::DiscussionDraft;

use crate::accounts::Wait;
use crate::images::PendingImage;
use crate::ui::Tone;
use crate::{
    BODY, Icon, Route, SMALL, TITLE_BAR, Titled, Workspace, token, ui,
};

/// Reading column width (`--page-reading`).
pub(crate) const PAGE_READING: f32 = 800.0;
/// Items loaded when a conversation opens, and per "load earlier" press.
const PAGE: u32 = 200;

/// Which of the two chat columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Left,
    Right,
}

/// One chat column: the conversation it shows and everything its page
/// holds, so two conversations can stand side by side (§6.1).
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct ChatPane {
    /// The shell around it.
    pub(crate) workspace: Workspace,
    /// Which column it is.
    side: Side,
    /// Its composer, for Ctrl+1 / Ctrl+2 to focus.
    #[builder(default = element_ref())]
    pub(crate) composer: ElementRef,
    /// The conversation it shows.
    #[builder(default = signal(None))]
    pub(crate) conversation: Signal<Option<ConversationId>>,
    /// The conversation's loaded chat items; `chat` says when they change.
    #[builder(default = stored(ChatLog::default()))]
    log: Stored<ChatLog>,
    /// The rows of the stream: each item's seq and stamp, so streaming into
    /// one item changes one row without cloning or comparing the others.
    #[builder(default = signal(Vec::new()))]
    chat: Signal<Vec<(i64, u64)>>,
    /// What the conversation's agent offers to set.
    #[builder(default = signal(Vec::new()))]
    pub(crate) config: Signal<Vec<helm_protocol::model::ConfigOption>>,
    /// How full the agent's context window is, once the agent says.
    #[builder(default = signal(None))]
    context: Signal<Option<helm_protocol::model::ContextUsage>>,
    /// The conversation's queued messages.
    #[builder(default = signal(None))]
    pub(crate) queue: Signal<Option<helm_protocol::core::QueueState>>,
    /// Images pasted into the composer, to send with the draft.
    #[builder(default = signal(Vec::new()))]
    pub(crate) images: Signal<Vec<PendingImage>>,
    /// The delegations the conversation made.
    #[builder(default = signal(Vec::new()))]
    calls: Signal<Vec<helm_protocol::delegation::AgentCall>>,
    /// The discussion the conversation holds, if it is one.
    #[builder(default = signal(None))]
    discussion: Signal<Option<helm_protocol::discussion::Discussion>>,
    /// Files matching the `@` word being typed.
    #[builder(default = signal(Vec::new()))]
    pub(crate) mentions: Signal<Vec<String>>,
    /// The send card is open.
    #[builder(default = signal(false))]
    pub(crate) send_card: Signal<bool>,
    /// The category whose picker is open.
    #[builder(default = signal(None))]
    pub(crate) picker: Signal<Option<String>>,
    /// What the user is writing.
    #[builder(default = signal(String::new()))]
    pub(crate) draft: Signal<String>,
    /// Why the last request failed, shown above the composer.
    #[builder(default = signal(None))]
    pub(crate) notice: Signal<Option<String>>,
    /// The scroll view of the stream.
    #[builder(default = element_ref())]
    log_scroll: ElementRef,
    /// The stream is scrolled to its end, so new items keep it there.
    #[builder(default = signal(true))]
    pinned: Signal<bool>,
    /// The heads of the tool-call runs the user opened; seqs restart in
    /// each conversation, so [`ChatPane::open`] clears them.
    #[builder(default = signal(HashSet::new()))]
    unfolded: Signal<HashSet<i64>>,
}

/// A column's loaded chat items by seq, each stamped by the write that
/// last changed it.
#[derive(Debug, Default)]
pub(crate) struct ChatLog {
    /// Stamp and item, sorted by seq.
    items: Vec<(u64, ChatItem)>,
    /// The last stamp given.
    stamp: u64,
}

/// A run of tool calls (and the thoughts between them) that the chat
/// folds into one line, as counted for that line.
#[derive(Debug, Clone, Default, PartialEq)]
struct ToolRun {
    /// Tool calls in the run.
    calls: usize,
    /// Of them, those still pending or running.
    running: usize,
    /// Of them, those that failed.
    failed: usize,
    /// The title of the newest call, shown beside the count.
    last: String,
}

/// Where an item stands in a folded run.
#[derive(Debug, Clone, PartialEq)]
enum Fold {
    /// The run's first item, which carries the fold line.
    Head(ToolRun),
    /// Any later item, with the seq of the run's head.
    Member(i64),
}

/// Fewest tool calls a run folds at; one call reads fine on its own.
const FOLD_AT: usize = 2;

impl ChatLog {
    /// Puts `item` in its place by seq; an item already held under its seq
    /// is replaced only with `replace` (a notification is newer than a
    /// page loaded meanwhile).
    fn merge(&mut self, item: ChatItem, replace: bool) {
        self.stamp += 1;
        let stamped = (self.stamp, item);
        match self
            .items
            .binary_search_by_key(&stamped.1.seq, |(_, held)| held.seq)
        {
            Ok(index) if replace => {
                if let Some(held) = self.items.get_mut(index) {
                    *held = stamped;
                }
            }
            Ok(_) => {}
            Err(index) => self.items.insert(index, stamped),
        }
    }

    /// Each item's seq and stamp, in order.
    fn rows(&self) -> Vec<(i64, u64)> {
        self.items
            .iter()
            .map(|(stamp, item)| (item.seq, *stamp))
            .collect()
    }

    /// The items in folded runs: consecutive tool calls and thoughts with
    /// at least [`FOLD_AT`] calls. Delegations break a run, since their
    /// cards must stay in sight. Reads only each item's kind and a few
    /// payload strings, so it is cheap to redo on every change.
    fn tool_runs(&self) -> HashMap<i64, Fold> {
        let mut folds = HashMap::new();
        let mut run: Vec<i64> = Vec::new();
        let mut counted = ToolRun::default();
        let close = |run: &mut Vec<i64>,
                     counted: &mut ToolRun,
                     folds: &mut HashMap<i64, Fold>| {
            if counted.calls >= FOLD_AT
                && let Some((&head, rest)) = run.split_first()
            {
                folds.insert(head, Fold::Head(std::mem::take(counted)));
                folds.extend(rest.iter().map(|&seq| (seq, Fold::Member(head))));
            }
            run.clear();
            *counted = ToolRun::default();
        };
        for (_, item) in &self.items {
            let field = |name: &str| {
                item.payload
                    .get(name)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
            };
            match item.kind.as_str() {
                "tool_call" if !field("title").contains("agent_dispatch") => {
                    counted.calls += 1;
                    match field("status") {
                        "pending" | "in_progress" => counted.running += 1,
                        "failed" => counted.failed += 1,
                        _ => {}
                    }
                    field("title").clone_into(&mut counted.last);
                    run.push(item.seq);
                }
                "thought" => run.push(item.seq),
                _ => close(&mut run, &mut counted, &mut folds),
            }
        }
        close(&mut run, &mut counted, &mut folds);
        folds
    }

    /// The item of `seq`.
    fn get(&self, seq: i64) -> Option<&ChatItem> {
        self.items
            .binary_search_by_key(&seq, |(_, held)| held.seq)
            .ok()
            .and_then(|index| self.items.get(index))
            .map(|(_, item)| item)
    }

    /// The oldest loaded item's seq.
    fn first_seq(&self) -> Option<i64> {
        self.items.first().map(|(_, item)| item.seq)
    }

    /// The newest permission request still waiting for an answer; only
    /// permission items are parsed.
    fn pending_permission(&self) -> Option<PermissionItem> {
        self.items
            .iter()
            .rev()
            .filter(|(_, item)| item.kind == "permission")
            .find_map(|(_, item)| match ChatContent::try_from(item) {
                Ok(ChatContent::Permission(request))
                    if request.outcome.is_none() =>
                {
                    Some(request)
                }
                _ => None,
            })
    }
}

/// How a chat item reads in the stream, apart from its styling.
trait Present {
    /// The item's text as shown.
    fn shown(&self) -> String;
}

impl Present for ChatContent {
    fn shown(&self) -> String {
        match self {
            Self::UserMessage { text, .. }
            | Self::AgentMessage { text }
            | Self::Thought { text } => text.clone(),
            Self::ToolCall(call) => {
                let status = match call.status.as_str() {
                    "pending" => t!("等待"),
                    "in_progress" => t!("进行中"),
                    "completed" => t!("完成"),
                    "failed" => t!("失败"),
                    other => other.to_owned(),
                };
                format!("{} · {}", call.title, status)
            }
            Self::Plan { entries } => entries
                .iter()
                .map(|entry| {
                    let mark = match entry.status.as_str() {
                        "completed" => "☑",
                        "in_progress" => "◐",
                        _ => "☐",
                    };
                    format!("{mark} {}", entry.content)
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Self::Permission(request) => {
                let answer = match &request.outcome {
                    None => t!("等待确认").to_owned(),
                    Some(PermissionOutcome::Cancelled) => {
                        t!("已取消").to_owned()
                    }
                    Some(PermissionOutcome::Selected { option_id }) => request
                        .options
                        .iter()
                        .find(|option| &option.option_id == option_id)
                        .map_or_else(
                            || option_id.clone(),
                            |option| option.name.clone(),
                        ),
                };
                match &request.outcome {
                    None => {
                        t!(
                            "需要你确认：%{title} · 在下方回答",
                            title = request.title
                        )
                    }
                    Some(_) => format!("{} · {}", request.title, answer),
                }
            }
            Self::TurnEnd(end) => {
                let reason = match end.stop_reason {
                    StopReason::EndTurn => t!("完成"),
                    StopReason::Cancelled => t!("已中断"),
                    StopReason::MaxTokens => t!("达到长度上限"),
                    StopReason::MaxTurnRequests => t!("达到请求上限"),
                    StopReason::Refusal => t!("模型拒绝"),
                    StopReason::Error => t!("失败"),
                    StopReason::Interrupted => t!("服务重启，回合中断"),
                };
                // Whole seconds, at least one, as Antumi says a turn's time.
                let seconds = end.duration_ms.div_ceil(1000).max(1);
                let took = match (seconds / 60, seconds % 60) {
                    (0, s) => t!("%{s} 秒", s = s),
                    (m, 0) => t!("%{m} 分钟", m = m),
                    (m, s) => t!("%{m} 分 %{s} 秒", m = m, s = s),
                };
                match &end.error {
                    Some(error) => t!(
                        "%{reason} · %{took}：%{error}",
                        reason = reason,
                        took = took,
                        error = error
                    ),
                    None if end.duration_ms > 0 => format!("{reason} · {took}"),
                    None => reason.to_owned(),
                }
            }
            Self::UsageLimit(_) => t!("额度已用完").to_owned(),
            Self::Speech(speech) => format!("{}：{}", speech.name, speech.text),
        }
    }
}

impl Present for PermissionChoice {
    /// What screen readers say of the option's button: whether it allows
    /// or refuses, then the agent's name for it.
    fn shown(&self) -> String {
        let verb = if self.kind.starts_with("allow") {
            t!("允许")
        } else {
            t!("拒绝")
        };
        t!("%{verb}：%{name}", verb = verb, name = self.name)
    }
}

impl Workspace {
    /// Applies the core's notifications until the connection closes.
    pub(crate) fn listen(
        self,
        mut notifications: mpsc::UnboundedReceiver<RpcNotification>,
    ) {
        self.task(async move {
            while let Some(notification) = notifications.recv().await {
                match CoreEvent::try_from(notification) {
                    Ok(event) => self.apply(event),
                    Err(error) => {
                        tracing::debug!("ignoring a notification: {}", error)
                    }
                }
            }
            // shortcut: no reconnect yet; the status bar says so.
            tracing::warn!("core notifications ended");
            self.core
                .set(crate::CoreState::Failed(t!("连接已断开").to_owned()));
        });
    }

    /// The columns showing conversation `id`.
    pub(crate) fn showing(self, id: &ConversationId) -> Vec<ChatPane> {
        self.panes.with(|panes| {
            panes
                .iter()
                .copied()
                .filter(|pane| {
                    pane.conversation
                        .with_untracked(|shown| shown.as_ref() == Some(id))
                })
                .collect()
        })
    }

    /// Applies one notification.
    fn apply(self, event: CoreEvent) {
        match event {
            CoreEvent::ChatItem(item) => {
                for pane in self.showing(&item.conversation_id) {
                    let item = item.clone();
                    pane.edit_log(|log| log.merge(item, true));
                }
            }
            CoreEvent::QueueChanged(queue) => {
                for pane in self.showing(&queue.conversation_id) {
                    pane.queue.set(Some(queue.clone()));
                }
            }
            CoreEvent::ConfigChanged(config) => {
                for pane in self.showing(&config.conversation_id) {
                    pane.config.set(config.options.clone());
                }
            }
            CoreEvent::ContextUsage(context) => {
                for pane in self.showing(&context.conversation_id) {
                    pane.context.set(Some(context.clone()));
                }
            }
            CoreEvent::ConversationChanged(conversation) => {
                self.shelve(&conversation);
                if conversation.archived_at.is_some() {
                    self.conversations.update(|all| {
                        all.retain(|held| held.id != conversation.id)
                    });
                    return;
                }
                let before = self.conversations.with_untracked(|all| {
                    all.iter()
                        .find(|held| held.id == conversation.id)
                        .map(|held| held.status)
                });
                if let Some(before) = before {
                    self.status_changed(before, &conversation);
                }
                self.conversations.update(|all| {
                    match all.iter_mut().find(|held| held.id == conversation.id)
                    {
                        Some(held) => *held = conversation,
                        // New to this window (a task started in the core):
                        // listed at once, newest first.
                        None => {
                            tracing::info!(
                                "conversation {} appeared",
                                conversation.id
                            );
                            all.insert(0, conversation);
                        }
                    }
                });
            }
            CoreEvent::TaskChanged(task) => self.task_changed(task),
            CoreEvent::TaskDeleted(deleted) => self.task_deleted(&deleted.id),
            CoreEvent::TerminalOutput(output) => self.terminal_output(output),
            CoreEvent::TerminalExit(exit) => self.terminal_exit(exit),
            CoreEvent::AccountsChanged(accounts) => {
                self.accounts.accounts.set(accounts)
            }
            CoreEvent::LoginEnded(ended) => self.login_ended(ended),
            CoreEvent::AccountQuota(quota) => self.quota_read(quota),
            CoreEvent::UsageChanged(_) => self.overview.usage.changed(),
            CoreEvent::ScheduleChanged(schedule) => {
                self.schedule_changed(schedule)
            }
            CoreEvent::ScheduleRemoved(id) => self.schedule_removed(&id),
            CoreEvent::TodosChanged(todos) => self.todos_changed(todos),
            CoreEvent::ProfileChanged(profile) => self.profile_changed(profile),
            CoreEvent::AgentCallChanged(call) => {
                self.team_work_changed(&call);
                for pane in self.showing(&call.parent_id) {
                    pane.call_changed(call.clone());
                }
            }
            CoreEvent::TeamChanged(team) => self.team_changed(team),
            CoreEvent::TeamRunChanged(run) => self.team_run_changed(run),
            CoreEvent::SettingsChanged(state) => self.settings_changed(state),
        }
    }
}

impl ChatPane {
    /// Shows `id` in this column and loads its latest items. The draft
    /// and pasted images belong to the column, so they are cleared too.
    pub(crate) fn open(self, id: ConversationId) {
        self.conversation.set(Some(id.clone()));
        self.pinned.set(true);
        self.unfolded.set(HashSet::new());
        self.edit_log(|log| *log = ChatLog::default());
        self.notice.set(None);
        self.context.set(None);
        self.draft.set(String::new());
        self.images.set(Vec::new());
        self.load_config(id.clone());
        self.load_queue(id.clone());
        self.load_calls(id.clone());
        self.load_discussion(id.clone());
        self.send_card.set(false);
        self.load_page(id, None);
    }

    /// Changes the loaded items with `edit`, then shows the result.
    fn edit_log(self, edit: impl FnOnce(&mut ChatLog)) {
        let rows = self.log.with(|log| {
            edit(log);
            log.rows()
        });
        self.chat.set(rows);
    }

    /// Loads a page of `id`'s items, the latest or those `before` a seq,
    /// into the column if it still shows `id`.
    fn load_page(self, id: ConversationId, before: Option<i64>) {
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            let page = ListChatItems {
                conversation_id: id.clone(),
                after: None,
                before,
                limit: PAGE,
            };
            let reply = client.call(page).await;
            if self.open_id_untracked().as_ref() != Some(&id) {
                tracing::info!("dropped a page of {}: the column moved on", id);
                return;
            }
            match reply {
                // Notifications may have arrived meanwhile; they are newer.
                Ok(loaded) => {
                    tracing::debug!("loaded {} items of {}", loaded.len(), id);
                    self.edit_log(|log| {
                        for item in loaded {
                            log.merge(item, false);
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!("loading {} failed: {}", id, error);
                    self.notice
                        .set(Some(t!("加载失败：%{error}", error = error)));
                }
            }
        });
    }

    /// Loads the page before the oldest loaded item.
    fn load_older(self) {
        let (Some(id), Some(first)) = (
            self.open_id_untracked(),
            self.log.with(|log| log.first_seq()),
        ) else {
            return;
        };
        tracing::info!("loading items of {} before {}", id, first);
        self.load_page(id, Some(first));
    }

    /// Whether items older than the loaded ones exist: seqs start at 1
    /// without gaps.
    fn has_older(self) -> bool {
        self.chat
            .with(|rows| rows.first().is_some_and(|(seq, _)| *seq > 1))
    }

    /// The open conversation's id, read without subscribing.
    pub(crate) fn open_id_untracked(self) -> Option<ConversationId> {
        self.conversation.get_untracked()
    }

    /// The open conversation's id.
    pub(crate) fn open_id(self) -> Option<ConversationId> {
        self.conversation.get()
    }

    /// Whether the open conversation is in a turn.
    pub(crate) fn running(self) -> bool {
        let Some(id) = self.open_id() else {
            return false;
        };
        self.workspace.conversations.with(|all| {
            all.iter().any(|conversation| {
                conversation.id == id && conversation.status.is_busy()
            })
        })
    }

    /// The permission request waiting for an answer, if any; it follows
    /// the stream.
    fn pending_permission(self) -> Option<PermissionItem> {
        self.chat.with(|_| ());
        self.log.with(|log| log.pending_permission())
    }

    /// Sends the draft as a new turn.
    pub(crate) fn send_draft(self, delivery: Delivery) {
        let Some(client) = self.workspace.client() else {
            tracing::warn!("sending before the core connected");
            return;
        };
        let text = self.draft.get_untracked().trim().to_owned();
        let images = self.images.get_untracked();
        let Some(conversation_id) = self.open_id() else {
            return;
        };
        if text.is_empty() && images.is_empty() {
            return;
        }
        self.draft.set(String::new());
        self.images.set(Vec::new());
        self.notice.set(None);
        self.workspace.task(async move {
            let sent = images.iter().map(|pending| pending.image.clone());
            if let Err(error) = client
                .call(
                    SendMessage::builder()
                        .conversation_id(conversation_id)
                        .text(text.clone())
                        .delivery(delivery)
                        .images(sent.collect())
                        .build(),
                )
                .await
            {
                tracing::warn!("sending failed: {}", error);
                // Give the text and images back so nothing is lost, without
                // overwriting what was written since.
                self.draft.update(|draft| {
                    *draft = if draft.trim().is_empty() {
                        text
                    } else {
                        format!("{text}\n{draft}")
                    };
                });
                self.images.update(|now| now.extend(images));
                self.notice
                    .set(Some(t!("发送失败：%{error}", error = error)));
            }
        });
    }

    /// Stops the open conversation's turn.
    pub(crate) fn cancel_turn(self) {
        let Some(conversation_id) = self.open_id() else {
            return;
        };
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            if let Err(error) =
                client.call(CancelTurn { conversation_id }).await
            {
                tracing::warn!("cancelling failed: {}", error);
                self.notice
                    .set(Some(t!("中断失败：%{error}", error = error)));
            }
        });
    }

    /// Answers the pending permission request with `option_id`.
    fn respond(self, request_id: String, option_id: String) {
        let Some(conversation_id) = self.open_id() else {
            return;
        };
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            let answer = RespondPermission {
                conversation_id,
                request_id,
                option_id: Some(option_id),
            };
            if let Err(error) = client.call(answer).await {
                tracing::warn!("answering a permission failed: {}", error);
                self.notice
                    .set(Some(t!("回答失败：%{error}", error = error)));
            }
        });
    }

    /// The open conversation, as a list of none or one for `each`.
    fn open_conversation_row(self) -> Vec<helm_protocol::model::Conversation> {
        let Some(id) = self.open_id() else {
            return Vec::new();
        };
        self.workspace
            .conversations
            .with(|all| all.iter().filter(|c| c.id == id).cloned().collect())
    }

    /// The chat page: its header, the stream, then the docks and the
    /// composer.
    pub(crate) fn chat_page(self) -> impl IntoElement {
        // Found once per change of the stream, shared by the dock and the
        // composer.
        let pending = computed(move || self.pending_permission());
        // Redone when any row changes; equal results do not redraw rows.
        // shortcut: a full O(n) pass per streamed chunk, microseconds at a
        // few hundred items; key it on tool rows only if long chats lag.
        let runs = computed(move || {
            self.chat.with(|_| ());
            self.log.with(|log| log.tool_runs())
        });
        view()
            .flex_1()
            .child(self.chat_header())
            .child(
                scroll()
                    .flex_1()
                    .element_ref(&self.log_scroll)
                    // Pinned while the end is in view: scrolling up to read
                    // stops new items from pulling the view down.
                    .on_scroll(move |event: &ScrollEvent| {
                        let end = event.offset.y.0 + event.size.height.0;
                        self.pinned.set(
                            end >= event.content_size.height.0 - PIN_SLACK,
                        );
                    })
                    .child(
                        view()
                            // Laid out anew once items arrive or stream: keep
                            // the end in view while pinned.
                            .on_layout(move |_: &Bounds<Points>| {
                                if self.pinned.get_untracked() {
                                    self.log_scroll.scroll_to_end(false);
                                }
                            })
                            .w_full()
                            .max_w(px(PAGE_READING))
                            .self_center()
                            .px(px(16.0))
                            .pt(px(16.0))
                            .pb(px(16.0))
                            .gap(px(12.0))
                            .child(self.speakers_line())
                            .child(when(
                                move || self.has_older(),
                                move || {
                                    ui::button(
                                        t!("加载更早的消息"),
                                        None,
                                        Tone::Ghost,
                                        move || self.load_older(),
                                    )
                                    .self_center()
                                },
                            ))
                            .child(each(
                                move || self.chat.get(),
                                |(seq, _)| *seq,
                                move |row, _| {
                                    let seq =
                                        row.with_untracked(|(seq, _)| *seq);
                                    let kind = self.log.with(|log| {
                                        log.get(seq)
                                            .map(|item| item.kind.clone())
                                            .unwrap_or_default()
                                    });
                                    // Parsed again only when this row's stamp
                                    // changes.
                                    let content = computed(move || {
                                        row.with(|_| ());
                                        self.log.with(|log| {
                                            log.get(seq).and_then(|item| {
                                                ChatContent::try_from(item).ok()
                                            })
                                        })
                                    });
                                    if matches!(
                                        kind.as_str(),
                                        "tool_call" | "thought"
                                    ) {
                                        return self.folded_row(
                                            seq, kind, content, runs,
                                        );
                                    }
                                    self.chat_row(seq, &kind, content)
                                },
                            )),
                    ),
            )
            .child(when(
                move || self.notice.get().is_some(),
                move || self.notice_line(),
            ))
            .child(when(
                move || pending.with(Option::is_some),
                move || self.permission_dock(pending),
            ))
            .child(when(
                move || self.mentions.with(|paths| !paths.is_empty()),
                move || self.mention_list(),
            ))
            .child(when(move || self.has_queue(), move || self.queue_list()))
            .child(when(
                move || self.has_scheduled(),
                move || self.scheduled_line(),
            ))
            .child(when(move || self.send_card.get(), move || self.send_card()))
            .child(when(
                move || {
                    self.picker.get().is_some_and(|open| {
                        open != crate::accounts::ACCOUNT_PICKER
                            && open != crate::handoff::HANDOFF_PICKER
                    })
                },
                move || self.picker_list(),
            ))
            .child(when(
                move || {
                    self.picker.get().as_deref()
                        == Some(crate::accounts::ACCOUNT_PICKER)
                },
                move || self.account_list(),
            ))
            .child(when(
                move || {
                    self.picker.get().as_deref()
                        == Some(crate::handoff::HANDOFF_PICKER)
                },
                move || self.handoff_list(),
            ))
            .child(self.composer(pending))
    }

    /// The chat page's header: status, title, who and where, and the
    /// right panel's toggle.
    fn chat_header(self) -> impl IntoElement {
        let split = move || self.workspace.shown_pair().is_some();
        view()
            .h(px(TITLE_BAR))
            .flex_shrink_0()
            .px(px(16.0))
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_b_color(move || theme().border)
            // Split, the column in front is marked with the brand color.
            .border_t(px(2.0))
            .border_t_color(move || {
                if split() && self.in_front() {
                    theme().primary
                } else {
                    AdaptiveColor::TRANSPARENT
                }
            })
            .on_press(move || self.bring_to_front())
            .child(each(
                move || self.open_conversation_row(),
                |conversation| conversation.id.clone(),
                move |conversation, _| self.workspace.status_mark(conversation),
            ))
            .child(
                text(move || {
                    self.open_conversation_row()
                        .first()
                        .map(|c| c.shown_title())
                        .unwrap_or_else(|| t!("会话"))
                })
                .text_size(px(BODY))
                .font_weight(FontWeight::SEMIBOLD)
                .truncate(),
            )
            .child(
                text(move || {
                    self.open_conversation_row()
                        .first()
                        .map(|c| {
                            let project = c
                                .project_id
                                .as_ref()
                                .map(|id| self.workspace.project_name(id))
                                .unwrap_or_default();
                            [
                                self.workspace.agent_called(&c.agent_id),
                                project,
                                t!(c.status.label()),
                            ]
                            .into_iter()
                            .filter(|part| !part.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · ")
                        })
                        .unwrap_or_default()
                })
                .text_size(px(SMALL))
                .text_color(token("text-muted"))
                .truncate()
                .flex_1(),
            )
            .child(self.back_to_parent())
            .child(self.context_meter())
            .child(self.handoff_button())
            .child(when(split, move || {
                ui::tool(Icon::Close, t!("关闭这一列"), 28.0, move || {
                    self.workspace.close_side(self.side)
                })
            }))
            .child(self.workspace.inspector_toggle())
    }

    /// How full the context window is and, when the agent reports it,
    /// what the session has cost (`docs/specs/M5-accounts.md` §3.7).
    fn context_meter(self) -> impl IntoElement {
        let shown = move || {
            self.context.with(|context| {
                let context = context.as_ref().filter(|c| c.size > 0)?;
                // Rounded up, so a nearly empty window does not read 0%.
                let percent = (context.used * 100).div_ceil(context.size);
                let mut shown = t!("上下文 %{percent}%", percent = percent);
                if let Some(cost) = &context.cost {
                    let amount = match cost.currency.as_str() {
                        "USD" => format!("${:.2}", cost.amount),
                        currency => format!("{:.2} {}", cost.amount, currency),
                    };
                    shown = format!("{shown} · {amount}");
                }
                Some(shown)
            })
        };
        text(move || shown().unwrap_or_default())
            .text_size(px(SMALL))
            .text_color(token("text-muted"))
            .flex_shrink_0()
    }

    /// Whether its conversation is the one in front.
    fn in_front(self) -> bool {
        let shown = self.conversation.get();
        matches!(self.workspace.route.get(), Route::Conversation(id) if Some(&id) == shown.as_ref())
    }

    /// Makes its conversation the one in front, as a press in it does
    /// when split: the right panel and the title follow.
    fn bring_to_front(self) {
        if self.workspace.shown_pair().is_none() {
            return;
        }
        if let Some(id) = self.conversation.get_untracked() {
            self.workspace.route.set(Route::Conversation(id));
        }
    }

    /// One item of the stream, styled by its kind.
    fn chat_row(
        self,
        seq: i64,
        kind: &str,
        content: Memo<Option<ChatContent>>,
    ) -> AnyElement {
        let shown = move || {
            content
                .with(|c| c.as_ref().map(|c| c.shown()))
                .unwrap_or_default()
        };
        let content = move || content.get();
        match kind {
            "user_message" => {
                // Results a delegation brought back read as a card.
                if let Some(results) =
                    helm_protocol::delegation::CallResult::read_all(&shown())
                {
                    return self.results_card(results).into_element();
                }
                let images = match content() {
                    Some(ChatContent::UserMessage { images, .. }) => images,
                    _ => Vec::new(),
                };
                view()
                    .self_end()
                    .items_end()
                    .gap(px(6.0))
                    .group()
                    .child(when(!images.is_empty(), move || {
                        self.sent_images(images.clone())
                    }))
                    .child(
                        view()
                            .max_w(px(640.0))
                            .px(px(12.0))
                            .py(px(8.0))
                            .rounded(px(12.0))
                            .bg(token("fill"))
                            .child(
                                text(shown)
                                    .text_size(px(BODY))
                                    .line_height(LineHeight::Multiple(1.6))
                                    .select_text(),
                            ),
                    )
                    // ACP cannot rewrite a session: editing forks before it.
                    .child(when(
                        move || !self.running(),
                        move || {
                            // Shown while the pointer is over the message,
                            // as Antumi's message actions are.
                            ui::button(
                                t!("重新编辑"),
                                None,
                                Tone::Ghost,
                                move || self.fork_at(seq),
                            )
                            .opacity(0.0)
                            .group_hover(|s| s.opacity(1.0))
                        },
                    ))
                    .into_element()
            }
            "speech" => self.speech_row(seq, content()).into_element(),
            "agent_message" => text_view()
                .markdown(move || {
                    Some(SharedString::from(markdown::hard_breaks(&shown())))
                })
                .selectable(true)
                .gap(px(8.0))
                .text_size(px(BODY))
                .line_height(LineHeight::Multiple(1.7))
                .into_element(),
            "thought" => self.thought_row(shown).into_element(),
            "turn_end" => {
                let failed = move || {
                    matches!(
                        content(),
                        Some(ChatContent::TurnEnd(end)) if end.error.is_some()
                    )
                };
                text(shown)
                    .text_size(px(SMALL))
                    .text_color(move || {
                        if failed() {
                            theme().destructive
                        } else {
                            token("text-muted")()
                        }
                    })
                    .into_element()
            }
            "tool_call" => self.tool_with_call(content, shown).into_element(),
            "usage_limit" => self.limit_row(content).into_element(),
            "plan" => self.plan_card(content).into_element(),
            "permission" => {
                let waiting = move || {
                    matches!(
                        content(),
                        Some(ChatContent::Permission(request)) if request.outcome.is_none()
                    )
                };
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(when(waiting, || {
                        view()
                            .w(px(6.0))
                            .h(px(6.0))
                            .rounded(px(3.0))
                            .bg(move || theme().primary)
                    }))
                    .child(text(shown).text_size(px(SMALL)).text_color(
                        move || {
                            if waiting() {
                                theme().foreground
                            } else {
                                token("text-muted")()
                            }
                        },
                    ))
                    .into_element()
            }
            other => {
                tracing::debug!("no view for chat item kind {}", other);
                view().into_element()
            }
        }
    }

    /// A usage limit: when the quota is back, the account the core moved
    /// to, and when it goes on by itself, with 取消 while that waits.
    fn limit_row(
        self,
        content: impl Fn() -> Option<ChatContent> + Copy + 'static,
    ) -> impl IntoElement {
        let limit = move || match content() {
            Some(ChatContent::UsageLimit(limit)) => Some(limit),
            _ => None,
        };
        let now = self.workspace.now;
        let waiting = move || {
            limit()
                .and_then(|limit| limit.continue_at)
                .is_some_and(|at| at > now.get())
        };
        let shown = move || {
            let Some(limit) = limit() else {
                return String::new();
            };
            let now = now.get();
            let back = match limit.resets_at {
                Some(at) if at > now => {
                    t!("额度已用完，%{wait}后恢复", wait = Wait(at - now))
                }
                _ => t!("额度已用完"),
            };
            let then = match (limit.switched_to, limit.continue_at) {
                (Some(name), _) => {
                    Some(t!("已切换到 %{name} 并继续", name = name))
                }
                (None, Some(at)) if at > now => {
                    Some(t!("将于 %{wait}后自动继续", wait = Wait(at - now)))
                }
                _ => None,
            };
            match then {
                Some(then) => format!("{back} · {then}"),
                None => back.to_owned(),
            }
        };
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                text(shown)
                    .text_size(px(SMALL))
                    .text_color(token("text-muted")),
            )
            .child(when(waiting, move || {
                ui::button(t!("取消"), None, Tone::Ghost, move || {
                    self.cancel_resume();
                })
            }))
    }

    /// Forks the open chat before user message `seq` (§5.2), opens the
    /// fork and puts the message's text in its composer to change.
    fn fork_at(self, seq: i64) {
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        let text = self.log.with(|log| {
            match log.get(seq).map(ChatContent::try_from) {
                Some(Ok(ChatContent::UserMessage { text, .. })) => text,
                _ => String::new(),
            }
        });
        tracing::info!("forking {} before item {}", conversation_id, seq);
        self.workspace.request(
            ForkConversation {
                conversation_id,
                seq,
            },
            self.notice,
            move |workspace, to| {
                workspace.task(async move {
                    workspace.refresh().await;
                    workspace.open_conversation(to.id.clone());
                    for pane in workspace.showing(&to.id) {
                        pane.draft.set(text.clone());
                    }
                });
            },
        );
    }

    /// Stops the open conversation from going on by itself after a limit.
    fn cancel_resume(self) {
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        tracing::info!("cancelling the go-on of {}", conversation_id);
        self.workspace.request(
            CancelResume { conversation_id },
            self.notice,
            |_, _| {},
        );
    }

    /// A tool call or thought that may sit in a folded run: the run's
    /// head carries the fold line, and every item of a closed run hides.
    fn folded_row(
        self,
        seq: i64,
        kind: String,
        content: Memo<Option<ChatContent>>,
        runs: Memo<HashMap<i64, Fold>>,
    ) -> AnyElement {
        let unfolded = self.unfolded;
        let fold = computed(move || runs.with(|runs| runs.get(&seq).cloned()));
        let visible = move || match fold.get() {
            None => true,
            Some(Fold::Head(_)) => unfolded.with(|open| open.contains(&seq)),
            Some(Fold::Member(head)) => {
                unfolded.with(|open| open.contains(&head))
            }
        };
        // A hidden member is an empty row; pulling it up by the list's gap
        // keeps a closed run from leaving a hole.
        let hidden =
            move || matches!(fold.get(), Some(Fold::Member(_))) && !visible();
        view()
            .gap(px(12.0))
            .mt(move || if hidden() { px(-12.0) } else { px(0.0) })
            .child(when(
                move || matches!(fold.get(), Some(Fold::Head(_))),
                move || {
                    let run = move || match fold.get() {
                        Some(Fold::Head(run)) => run,
                        _ => ToolRun::default(),
                    };
                    Self::run_line(
                        run,
                        move || unfolded.with(|open| open.contains(&seq)),
                        move || {
                            unfolded.update(|open| {
                                if !open.remove(&seq) {
                                    open.insert(seq);
                                }
                            })
                        },
                    )
                },
            ))
            .child(when(visible, move || self.chat_row(seq, &kind, content)))
            .into_element()
    }

    /// The line a folded run reads as: its count and newest call, a
    /// spinner while one runs and how many failed, and a chevron.
    fn run_line(
        run: impl Fn() -> ToolRun + Copy + 'static,
        open: impl Fn() -> bool + Copy + 'static,
        toggle: impl Fn() + 'static,
    ) -> impl IntoElement {
        view()
            .ml(px(-6.0))
            .min_h(px(30.0))
            .px(px(6.0))
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(move || theme().border)
            .bg(token("fill"))
            .hover(|s| s.bg(token("fill-2")))
            .label(move || {
                SharedString::from(t!("%{n} 个操作", n = run().calls))
            })
            .on_press(toggle)
            .child(
                view()
                    .text_color(token("text-muted"))
                    .rotate(move || {
                        Radians(if open() {
                            std::f32::consts::FRAC_PI_2
                        } else {
                            0.0
                        })
                    })
                    .child(Icon::ChevronRight.sized(14.0)),
            )
            .child(
                view()
                    .text_color(token("text-muted"))
                    .child(Icon::Terminal.sized(15.0)),
            )
            .child(
                text(move || t!("执行了 %{n} 个操作", n = run().calls))
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .flex_shrink_0(),
            )
            .child(
                text(move || run().last)
                    .text_size(px(SMALL))
                    .text_color(token("text-3"))
                    .truncate()
                    .flex_1(),
            )
            .child(when(
                move || run().failed > 0,
                move || {
                    text(move || t!("%{n} 个失败", n = run().failed))
                        .text_size(px(SMALL))
                        .text_color(move || theme().destructive)
                },
            ))
            .child(when(
                move || run().running > 0,
                || {
                    view()
                        .w(px(12.0))
                        .h(px(12.0))
                        .rounded(px(6.0))
                        .border_2()
                        .border_color(move || theme().border)
                        .border_t_color(token("status-running"))
                        .animate_spin()
                },
            ))
    }

    /// A thought (Antumi `.chat-thought`): a fold header over the text,
    /// which hangs from a line on its left.
    fn thought_row(
        self,
        shown: impl Fn() -> String + Copy + 'static,
    ) -> impl IntoElement {
        let open = signal(false);
        view()
            .items_start()
            .gap(px(4.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .pl(px(2.0))
                    .pr(px(6.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .text_color(token("text-muted"))
                    .hover(|s| {
                        s.bg(token("fill"))
                            .text_color(move || theme().foreground)
                    })
                    .label(t!("思考过程"))
                    .on_press(move || open.update(|open| *open = !*open))
                    .child(
                        view()
                            .rotate(move || {
                                Radians(if open.get() {
                                    std::f32::consts::FRAC_PI_2
                                } else {
                                    0.0
                                })
                            })
                            .child(Icon::ChevronRight.sized(14.0)),
                    )
                    .child(text(t!("思考过程")).text_size(px(SMALL))),
            )
            .child(when(
                move || open.get(),
                move || {
                    view()
                        .ml(px(8.0))
                        .pl(px(12.0))
                        .border_l_1()
                        .border_l_color(token("border-2"))
                        .child(
                            text(shown)
                                .text_size(px(SMALL))
                                .line_height(LineHeight::Multiple(1.6))
                                .text_color(token("text-3")),
                        )
                },
            ))
    }

    /// A tool call (Antumi `.chat-tool`): its kind's icon, name and
    /// title on one flat row, with a spinner while it runs.
    fn tool_row(
        self,
        content: impl Fn() -> Option<ChatContent> + Copy + 'static,
        shown: impl Fn() -> String + Copy + 'static,
    ) -> impl IntoElement {
        let call = move || match content() {
            Some(ChatContent::ToolCall(call)) => Some(call),
            _ => None,
        };
        let status = move || call().map(|call| call.status).unwrap_or_default();
        let running =
            move || matches!(status().as_str(), "pending" | "in_progress");
        let (icon, name) = match call().map(|call| call.kind).as_deref() {
            Some("read") => (Icon::Book, t!("读取")),
            Some("edit") | Some("delete") | Some("move") => {
                (Icon::Pencil, t!("编辑"))
            }
            Some("execute") => (Icon::Terminal, t!("执行")),
            Some("search") => (Icon::Search, t!("搜索")),
            Some("fetch") => (Icon::Globe, t!("获取")),
            _ => (Icon::Gear, t!("工具")),
        };
        view()
            .ml(px(-6.0))
            .min_h(px(28.0))
            .pl(px(4.0))
            .pr(px(6.0))
            .py(px(2.0))
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .rounded(px(4.0))
            .hover(|s| s.bg(token("fill")))
            .label(move || SharedString::from(shown()))
            .child(
                view()
                    .text_color(move || match status().as_str() {
                        "failed" => theme().destructive,
                        "pending" | "in_progress" => theme().primary,
                        _ => token("text-muted")(),
                    })
                    .child(icon.sized(16.0)),
            )
            .child(
                text(t!("%{name}：", name = name))
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .flex_shrink_0(),
            )
            .child(
                text(move || call().map(|call| call.title).unwrap_or_default())
                    .text_size(px(13.0))
                    .text_color(token("text-muted"))
                    .truncate()
                    .flex_1(),
            )
            .child(when(running, || {
                view()
                    .w(px(12.0))
                    .h(px(12.0))
                    .rounded(px(6.0))
                    .border_2()
                    .border_color(move || theme().border)
                    .border_t_color(token("status-running"))
                    .animate_spin()
            }))
            .child(when(
                move || status() == "failed",
                || {
                    text(t!("失败"))
                        .text_size(px(SMALL))
                        .text_color(move || theme().destructive)
                },
            ))
    }

    /// The agent's plan (Antumi `.chat-todos`): a head with its progress
    /// over one row per step, each with its status mark.
    fn plan_card(
        self,
        content: impl Fn() -> Option<ChatContent> + Copy + 'static,
    ) -> impl IntoElement {
        let entries = move || match content() {
            Some(ChatContent::Plan { entries }) => entries,
            _ => Vec::new(),
        };
        let done = move || {
            entries().iter().filter(|e| e.status == "completed").count()
        };
        view()
            .rounded(px(12.0))
            .border_1()
            .border_color(move || theme().border)
            .overflow_hidden()
            .child(
                view()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .bg(token("fill"))
                    .child(
                        text(move || {
                            if done() == entries().len() {
                                t!("全部步骤已完成")
                            } else {
                                t!("当前步骤")
                            }
                        })
                        .text_size(px(SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .flex_1(),
                    )
                    .child(ui::count_pill(move || {
                        format!("{}/{}", done(), entries().len())
                    })),
            )
            .child(each(
                move || entries().into_iter().enumerate().collect::<Vec<_>>(),
                // The status is in the key: a step that moves on is drawn
                // anew with its new mark.
                |(index, entry)| {
                    format!("{index}/{}/{}", entry.status, entry.content)
                },
                move |entry, _| {
                    let (index, step) = entry.get_untracked();
                    let status = step.status.clone();
                    let finished = status == "completed";
                    let (ring, fill) = match status.as_str() {
                        "completed" => ("status-done", true),
                        "in_progress" => ("info", false),
                        _ => ("border-2", false),
                    };
                    view()
                        .px(px(12.0))
                        .py(px(8.0))
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .border_t_1()
                        .border_t_color(move || {
                            if index == 0 {
                                theme().border
                            } else {
                                token("border-2")()
                            }
                        })
                        .child(
                            view()
                                .w(px(14.0))
                                .h(px(14.0))
                                .rounded(px(7.0))
                                .border_2()
                                .border_color(token(ring))
                                .bg(move || {
                                    if fill {
                                        token(ring)()
                                    } else {
                                        AdaptiveColor::TRANSPARENT
                                    }
                                }),
                        )
                        .child({
                            let line = text(step.content)
                                .text_size(px(13.0))
                                .flex_1()
                                .text_color(move || {
                                    if finished {
                                        token("text-3")()
                                    } else {
                                        theme().foreground
                                    }
                                });
                            if finished { line.line_through() } else { line }
                        })
                },
            ))
    }

    /// The last request's error.
    fn notice_line(self) -> impl IntoElement {
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(8.0))
            .child(
                view()
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(token("fill"))
                    .child(
                        text(move || self.notice.get().unwrap_or_default())
                            .text_size(px(SMALL))
                            .text_color(move || theme().destructive),
                    ),
            )
    }

    /// The pending permission request (Antumi `.request-card`): its
    /// question over a numbered list of answers.
    fn permission_dock(
        self,
        pending: Memo<Option<PermissionItem>>,
    ) -> impl IntoElement {
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(8.0))
            .child(
                view()
                    .p(px(12.0))
                    .gap(px(4.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(token("border-2"))
                    .bg(token("surface"))
                    .shadow_sm()
                    .child(
                        text(move || {
                            pending
                                .get()
                                .map(|request| match request.plan {
                                    // A plan to approve (codex plan mode).
                                    Some(_) => t!("计划已就绪，是否开始执行？"),
                                    None => t!(
                                        "需要你确认：%{title}",
                                        title = request.title
                                    ),
                                })
                                .unwrap_or_default()
                        })
                        .pb(px(4.0))
                        .text_size(px(BODY))
                        .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(when(
                        move || {
                            pending.with(|p| {
                                p.as_ref().is_some_and(|p| p.plan.is_some())
                            })
                        },
                        move || {
                            scroll()
                                .max_h(px(320.0))
                                .mb(px(4.0))
                                .rounded(px(8.0))
                                .bg(token("fill"))
                                .child(
                                    view()
                                        .px(px(12.0))
                                        .py(px(8.0))
                                        .label(t!("计划"))
                                        .child(
                                            text_view()
                                                .markdown(move || {
                                                    pending
                                                        .get()
                                                        .and_then(|p| p.plan)
                                                        .map(SharedString::from)
                                                })
                                                .selectable(true)
                                                .text_size(px(BODY)),
                                        ),
                                )
                        },
                    ))
                    .child(each(
                        move || {
                            pending
                                .get()
                                .map(|request| {
                                    request
                                        .options
                                        .into_iter()
                                        .map(|option| {
                                            (request.request_id.clone(), option)
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default()
                        },
                        |(request_id, option): &(String, PermissionChoice)| {
                            format!("{request_id}/{}", option.option_id)
                        },
                        move |entry, index| {
                            self.permission_option(entry, index)
                        },
                    )),
            )
    }

    /// One numbered answer of the dock.
    fn permission_option(
        self,
        entry: ReadSignal<(String, PermissionChoice)>,
        index: ReadSignal<usize>,
    ) -> impl IntoElement {
        let (request_id, option) = entry.get_untracked();
        let spoken = option.shown();
        view()
            .min_h(px(40.0))
            .px(px(16.0))
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .rounded(px(10.0))
            .text_color(token("text-muted"))
            .hover(|s| {
                s.bg(token("fill")).text_color(move || theme().foreground)
            })
            .label(spoken)
            .on_press(move || {
                self.respond(request_id.clone(), option.option_id.clone())
            })
            .child(
                text(move || format!("{}.", index.get() + 1))
                    .w(px(18.0))
                    .text_size(px(13.0))
                    .text_color(token("text-3")),
            )
            .child(
                text(move || entry.with(|(_, option)| option.name.clone()))
                    .text_size(px(13.0)),
            )
    }

    /// The composer (Antumi `.composer`): the input over the pickers and
    /// the send or stop button, in one bordered card.
    fn composer(
        self,
        pending: Memo<Option<PermissionItem>>,
    ) -> impl IntoElement {
        let has_draft = move || {
            self.draft.with(|d| !d.trim().is_empty())
                || self.images.with(|i| !i.is_empty())
        };
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pt(px(4.0))
            .pb(px(12.0))
            .child(
                view()
                    .rounded(px(12.0))
                    .bg(token("surface"))
                    .border_1()
                    .border_color(move || {
                        if pending.with(Option::is_some) {
                            token("warning")()
                        } else if self.running() {
                            token("status-running")().opacity(0.4)
                        } else {
                            token("border-2")()
                        }
                    })
                    .child(when(
                        move || self.images.with(|images| !images.is_empty()),
                        move || self.image_strip(),
                    ))
                    .child(
                        input()
                            .multiline(true)
                            .placeholder(move || {
                                if self.running() {
                                    t!("Agent 正在处理，可以先写下一条，Enter 排到回合结束后发送")
                                } else {
                                    t!("给 Agent 发消息，Enter 发送，@ 引用文件")
                                }
                            })
                            .value(move || self.draft.get())
                            .on_change(move |text: &str| self.draft.set(text.to_owned()))
                            // shortcut: return always sends; a line
                            // break needs paste until 2.4's composer.
                            .submit_behavior(SubmitBehavior::Submit)
                            // Return while a turn runs queues the message.
                            .on_submit(move |_: &str| {
                                self.send_draft(if self.running() {
                                    Delivery::AfterTurn
                                } else {
                                    Delivery::Now
                                })
                            })
                            .label(t!("消息"))
                            .element_ref(&self.composer)
                            .on_focus(move || self.bring_to_front())
                            .on_paste(move |paste: &PasteEvent| self.paste_images(paste))
                            .w_full()
                            .px(px(12.0))
                            .pt(px(8.0))
                            .pb(px(4.0))
                            .text_size(px(BODY))
                            .min_h(px(48.0)),
                    )
                    .child(
                        view()
                            .min_h(px(28.0))
                            .px(px(6.0))
                            .pb(px(6.0))
                            .flex_row()
                            .items_center()
                            .gap(px(2.0))
                            .child(self.setting_buttons())
                            .child(self.account_button())
                            .child(view().flex_1())
                            // Always offered: 预约发送 needs no running turn.
                            .child(ui::tool(Icon::ChevronDown, t!("发送方式"), 28.0, move || {
                                self.send_card.update(|open| *open = !*open);
                            }))
                            .child(
                                when(
                                    move || self.running(),
                                    move || {
                                        view()
                                            .w(px(28.0))
                                            .h(px(28.0))
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(8.0))
                                            .bg(token("fill-2"))
                                            .hover(|s| s.opacity(0.8))
                                            .label(t!("中断"))
                                            .on_press(move || self.cancel_turn())
                                            .child(
                                                view()
                                                    .w(px(10.0))
                                                    .h(px(10.0))
                                                    .rounded(px(2.0))
                                                    .bg(move || theme().foreground),
                                            )
                                    },
                                )
                                .otherwise(move || {
                                    view()
                                        .w(px(28.0))
                                        .h(px(28.0))
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(8.0))
                                        .bg(move || {
                                            if has_draft() {
                                                theme().primary
                                            } else {
                                                AdaptiveColor::TRANSPARENT
                                            }
                                        })
                                        .text_color(move || {
                                            if has_draft() {
                                                theme().primary_foreground
                                            } else {
                                                token("text-muted")()
                                            }
                                        })
                                        .label(t!("发送"))
                                        .on_press(move || self.send_draft(Delivery::Now))
                                        .child(Icon::Enter)
                                }),
                            ),
                    ),
            )
    }
}

/// How near the end, in points, the stream counts as scrolled to its end.
const PIN_SLACK: f32 = 48.0;

#[cfg(test)]
mod tests {
    use helm_protocol::model::{ChatItem, ConversationId};

    use super::{ChatLog, Fold, ToolRun};

    /// Item `seq` of `kind` with `payload`.
    fn raw(seq: i64, kind: &str, payload: serde_json::Value) -> ChatItem {
        ChatItem::builder()
            .conversation_id(ConversationId("c".to_owned()))
            .seq(seq)
            .kind(kind.to_owned())
            .payload(payload)
            .created_at(0)
            .build()
    }

    /// A tool call titled `title` in `status`.
    fn tool(seq: i64, title: &str, status: &str) -> ChatItem {
        raw(
            seq,
            "tool_call",
            serde_json::json!({ "title": title, "status": status }),
        )
    }

    #[test]
    fn runs_of_tool_calls_fold_and_delegations_break_them() {
        let mut log = ChatLog::default();
        for item in [
            item(1, "starting"),
            tool(2, "ls", "completed"),
            raw(3, "thought", serde_json::json!({ "text": "hm" })),
            tool(4, "cat README.md", "failed"),
            tool(5, "wc -l", "in_progress"),
            item(6, "done"),
            // A lone call reads fine unfolded.
            tool(7, "pwd", "completed"),
            item(8, "and"),
            // A delegation's card must stay in sight.
            tool(9, "helm: agent_dispatch", "completed"),
            tool(10, "git status", "completed"),
        ] {
            log.merge(item, true);
        }
        let runs = log.tool_runs();
        assert_eq!(
            runs.get(&2),
            Some(&Fold::Head(ToolRun {
                calls: 3,
                running: 1,
                failed: 1,
                last: "wc -l".to_owned(),
            }))
        );
        for seq in [3, 4, 5] {
            assert_eq!(runs.get(&seq), Some(&Fold::Member(2)));
        }
        assert_eq!(runs.len(), 4, "nothing else folds: {runs:?}");
    }

    /// Item `seq` of one conversation, saying `text`.
    fn item(seq: i64, text: &str) -> ChatItem {
        ChatItem::builder()
            .conversation_id(ConversationId("c".to_owned()))
            .seq(seq)
            .kind("agent_message".to_owned())
            .payload(serde_json::json!({ "text": text }))
            .created_at(0)
            .build()
    }

    /// The seqs and texts the log holds, in order.
    fn held(log: &ChatLog) -> Vec<(i64, String)> {
        log.rows()
            .into_iter()
            .filter_map(|(seq, _)| {
                let text = log.get(seq)?.payload.get("text")?.as_str()?;
                Some((seq, text.to_owned()))
            })
            .collect()
    }

    #[test]
    fn merge_appends_inserts_and_replaces_by_seq() {
        let mut log = ChatLog::default();
        log.merge(item(1, "one"), true);
        log.merge(item(3, "three"), true);
        log.merge(item(4, "four"), true);
        // Inserted in the middle.
        log.merge(item(2, "two"), true);
        // Replaced in place, with a new stamp.
        let before = log.rows();
        log.merge(item(3, "three!"), true);
        let after = log.rows();
        assert_eq!(
            held(&log),
            [(1, "one"), (2, "two"), (3, "three!"), (4, "four")]
                .map(|(seq, text)| (seq, text.to_owned()))
        );
        assert_ne!(before.get(2), after.get(2), "the replaced row is stamped");
        assert_eq!(before.get(1), after.get(1), "the others keep theirs");
        // Appended.
        log.merge(item(5, "five"), true);
        assert_eq!(log.first_seq(), Some(1));
        assert_eq!(log.rows().len(), 5);
    }

    #[test]
    fn a_loaded_page_does_not_replace_held_items() {
        let mut log = ChatLog::default();
        log.merge(item(2, "streamed"), true);
        log.merge(item(1, "old"), false);
        log.merge(item(2, "stale"), false);
        assert_eq!(
            held(&log),
            [(1, "old"), (2, "streamed")].map(|(s, t)| (s, t.to_owned()))
        );
    }
}
