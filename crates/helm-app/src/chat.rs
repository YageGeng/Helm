//! The chat page: a conversation's items as they stream in, the
//! permission dock and the composer (`docs/specs/M2-session.md` §2.7).

use helm_protocol::core::{
    CancelTurn, CoreEvent, Delivery, ListChatItems, RespondPermission,
    RpcNotification, SendMessage,
};
use helm_protocol::model::{
    ChatContent, ChatItem, ConversationId, ConversationStatus,
    PermissionChoice, PermissionItem, PermissionOutcome, StopReason,
};
use nsh_base::{input, text_view, theme};
use nsh_core::LineHeight;
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;
use tokio::sync::mpsc;

use crate::{BODY, Icon, Route, SMALL, TITLE_BAR, Workspace, token, ui};

/// Reading column width (`--page-reading`).
pub(crate) const PAGE_READING: f32 = 800.0;
/// Items loaded when a conversation opens.
const PAGE: u32 = 200;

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

    /// Applies one notification.
    fn apply(self, event: CoreEvent) {
        match event {
            CoreEvent::ChatItem(item) => {
                let open = matches!(
                    self.route.get_untracked(),
                    Route::Conversation(id) if id == item.conversation_id
                );
                if open {
                    self.chat.update(|items| {
                        match items
                            .binary_search_by_key(&item.seq, |held| held.seq)
                        {
                            Ok(index) => {
                                if let Some(held) = items.get_mut(index) {
                                    *held = item;
                                }
                            }
                            Err(index) => items.insert(index, item),
                        }
                    });
                }
            }
            CoreEvent::QueueChanged(queue) => self.show_queue(queue),
            CoreEvent::ConfigChanged(config) => {
                if self.open_id_untracked() == Some(config.conversation_id) {
                    self.config.set(config.options);
                }
            }
            CoreEvent::ConversationChanged(conversation) => {
                let before = self.conversations.with_untracked(|all| {
                    all.iter()
                        .find(|held| held.id == conversation.id)
                        .map(|held| held.status)
                });
                if let Some(before) = before {
                    self.status_changed(before, &conversation);
                }
                self.conversations.update(|all| {
                    if let Some(held) =
                        all.iter_mut().find(|held| held.id == conversation.id)
                    {
                        *held = conversation;
                    }
                });
            }
            CoreEvent::TaskChanged(task) => self.task_changed(task),
            CoreEvent::TaskDeleted(deleted) => self.task_deleted(&deleted.id),
            CoreEvent::TerminalOutput(output) => self.terminal_output(output),
            CoreEvent::TerminalExit(exit) => self.terminal_exit(exit),
        }
    }

    /// Opens a conversation and loads its latest items.
    pub(crate) fn open_conversation(self, id: ConversationId) {
        self.route.set(Route::Conversation(id.clone()));
        self.chat.set(Vec::new());
        self.notice.set(None);
        self.load_config(id.clone());
        self.load_queue(id.clone());
        self.send_card.set(false);
        self.task(async move {
            let Some(client) = self.client() else {
                return;
            };
            let page = ListChatItems {
                conversation_id: id.clone(),
                after: None,
                before: None,
                limit: PAGE,
            };
            match client.call(page).await {
                // Notifications may have arrived meanwhile; merge, newest wins.
                Ok(loaded) => self.chat.update(|items| {
                    let mut merged = loaded;
                    for item in items.drain(..) {
                        match merged
                            .binary_search_by_key(&item.seq, |held| held.seq)
                        {
                            Ok(index) => {
                                if let Some(held) = merged.get_mut(index) {
                                    *held = item;
                                }
                            }
                            Err(index) => merged.insert(index, item),
                        }
                    }
                    *items = merged;
                }),
                Err(error) => {
                    tracing::warn!("loading {} failed: {}", id, error);
                    self.notice
                        .set(Some(t!("加载失败：%{error}", error = error)));
                }
            }
        });
    }

    /// The open conversation's id, read without subscribing.
    pub(crate) fn open_id_untracked(self) -> Option<ConversationId> {
        match self.route.get_untracked() {
            Route::Conversation(id) => Some(id),
            _ => None,
        }
    }

    /// The open conversation's id.
    fn open_id(self) -> Option<ConversationId> {
        match self.route.get() {
            Route::Conversation(id) => Some(id),
            _ => None,
        }
    }

    /// Whether the open conversation is in a turn.
    pub(crate) fn running(self) -> bool {
        let Some(id) = self.open_id() else {
            return false;
        };
        self.conversations.with(|all| {
            all.iter().any(|conversation| {
                conversation.id == id
                    && matches!(
                        conversation.status,
                        ConversationStatus::Running
                            | ConversationStatus::Waiting
                    )
            })
        })
    }

    /// The permission request waiting for an answer, if any.
    fn pending_permission(self) -> Option<PermissionItem> {
        self.chat.with(|items| {
            items.iter().rev().find_map(|item| {
                match ChatContent::try_from(item) {
                    Ok(ChatContent::Permission(request))
                        if request.outcome.is_none() =>
                    {
                        Some(request)
                    }
                    _ => None,
                }
            })
        })
    }

    /// Sends the draft as a new turn.
    pub(crate) fn send_draft(self, delivery: Delivery) {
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
        self.task(async move {
            let Some(client) = self.client() else {
                return;
            };
            if let Err(error) = client
                .call(
                    SendMessage::builder()
                        .conversation_id(conversation_id)
                        .text(text.clone())
                        .delivery(delivery)
                        .images(images.clone())
                        .build(),
                )
                .await
            {
                tracing::warn!("sending failed: {}", error);
                // Give the text and images back so nothing is lost.
                self.draft.set(text);
                self.images.set(images);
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
        self.task(async move {
            let Some(client) = self.client() else {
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
        self.task(async move {
            let Some(client) = self.client() else {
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
        self.conversations
            .with(|all| all.iter().filter(|c| c.id == id).cloned().collect())
    }

    /// The chat page: its header, the stream, then the docks and the
    /// composer.
    pub(crate) fn chat_page(self) -> impl IntoElement {
        view()
            .flex_1()
            .child(self.chat_header())
            .child(
                scroll().flex_1().child(
                    view()
                        .w_full()
                        .max_w(px(PAGE_READING))
                        .self_center()
                        .px(px(16.0))
                        .pt(px(16.0))
                        .pb(px(16.0))
                        .gap(px(12.0))
                        .child(each(
                            move || self.chat.get(),
                            |item| item.seq,
                            move |item, _| self.chat_row(item),
                        )),
                ),
            )
            .child(when(
                move || self.notice.get().is_some(),
                move || self.notice_line(),
            ))
            .child(when(
                move || self.pending_permission().is_some(),
                move || self.permission_dock(),
            ))
            .child(when(
                move || self.mentions.with(|paths| !paths.is_empty()),
                move || self.mention_list(),
            ))
            .child(when(move || self.has_queue(), move || self.queue_list()))
            .child(when(
                move || self.send_card.get() && self.running(),
                move || self.send_card(),
            ))
            .child(when(
                move || self.picker.get().is_some(),
                move || self.picker_list(),
            ))
            .child(self.composer())
    }

    /// The chat page's header: status, title, who and where, and the
    /// right panel's toggle.
    fn chat_header(self) -> impl IntoElement {
        view()
            .h(px(TITLE_BAR))
            .flex_shrink_0()
            .px(px(16.0))
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_b_color(move || theme().border)
            .child(each(
                move || self.open_conversation_row(),
                |conversation| conversation.id.clone(),
                move |conversation, _| self.status_mark(conversation),
            ))
            .child(
                text(move || self.title())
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
                                .map(|id| self.project_name(id))
                                .unwrap_or_default();
                            [self.agent_name(), project, t!(c.status.label())]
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
            .child(self.inspector_toggle())
    }

    /// One item of the stream, styled by its kind.
    fn chat_row(self, item: ReadSignal<ChatItem>) -> AnyElement {
        let content =
            move || item.with(|item| ChatContent::try_from(item).ok());
        let shown = move || content().map(|c| c.shown()).unwrap_or_default();
        let kind = item.with_untracked(|item| item.kind.clone());
        match kind.as_str() {
            "user_message" => {
                let images = match content() {
                    Some(ChatContent::UserMessage { images, .. }) => images,
                    _ => Vec::new(),
                };
                view()
                    .self_end()
                    .items_end()
                    .gap(px(6.0))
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
                    .into_element()
            }
            "agent_message" => text_view()
                .markdown(move || Some(SharedString::from(shown())))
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
            "tool_call" => self.tool_row(item).into_element(),
            "plan" => self.plan_card(item).into_element(),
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
    fn tool_row(self, item: ReadSignal<ChatItem>) -> impl IntoElement {
        let call = move || {
            item.with(|item| match ChatContent::try_from(item) {
                Ok(ChatContent::ToolCall(call)) => Some(call),
                _ => None,
            })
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
            .label(move || {
                SharedString::from(item.with(|item| {
                    ChatContent::try_from(item)
                        .map(|c| c.shown())
                        .unwrap_or_default()
                }))
            })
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
    fn plan_card(self, item: ReadSignal<ChatItem>) -> impl IntoElement {
        let entries = move || {
            item.with(|item| match ChatContent::try_from(item) {
                Ok(ChatContent::Plan { entries }) => entries,
                _ => Vec::new(),
            })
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
                |(index, entry)| format!("{index}/{}", entry.content),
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
    fn permission_dock(self) -> impl IntoElement {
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
                            self.pending_permission()
                                .map(|request| {
                                    t!(
                                        "需要你确认：%{title}",
                                        title = request.title
                                    )
                                })
                                .unwrap_or_default()
                        })
                        .pb(px(4.0))
                        .text_size(px(BODY))
                        .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(each(
                        move || {
                            self.pending_permission()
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
    fn composer(self) -> impl IntoElement {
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
                        if self.pending_permission().is_some() {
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
                            .child(view().flex_1())
                            .child(when(
                                move || self.running(),
                                move || {
                                    ui::tool(Icon::ChevronDown, t!("发送方式"), 28.0, move || {
                                        self.send_card.update(|open| *open = !*open);
                                    })
                                },
                            ))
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

    /// The open conversation's agent, as the composer names it.
    fn agent_name(self) -> String {
        let Some(id) = self.open_id() else {
            return String::new();
        };
        let agent = self.conversations.with(|all| {
            all.iter()
                .find(|conversation| conversation.id == id)
                .map(|c| c.agent_id.clone())
        });
        match agent.as_deref() {
            Some("codex-acp") => "Codex".to_owned(),
            Some("claude-acp") => "Claude Code".to_owned(),
            Some(other) => other.to_owned(),
            None => String::new(),
        }
    }
}
