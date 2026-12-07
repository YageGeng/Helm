//! Delegations in the chat (`docs/specs/M5-agents.md` §5.4): a card where
//! the agent delegated, a card for the results that came back, and the
//! way back from a child to its parent.

use helm_protocol::core::{CancelAgentCall, ListAgentCalls};
use helm_protocol::delegation::{AgentCall, CallId, CallResult, CallState};
use helm_protocol::model::{ChatContent, ConversationId, ToolCallItem};
use nsh_base::theme;
use nsh_core::LineHeight;
use nsh_core::prelude::*;
use nsh_core::t;

use super::ChatPane;
use crate::ui::{self, Tone};
use crate::{BODY, Icon, SMALL, Titled, token};

/// The `ref` an `agent_dispatch` tool call sent, wherever the agent put
/// its arguments in the call's input.
fn dispatched_ref(call: &ToolCallItem) -> Option<String> {
    /// The first string under a `ref` key in `value`, depth first.
    fn find(value: &serde_json::Value) -> Option<&str> {
        match value {
            serde_json::Value::Object(map) => map
                .get("ref")
                .and_then(serde_json::Value::as_str)
                .or_else(|| map.values().find_map(find)),
            serde_json::Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    if !call.title.contains("agent_dispatch") {
        return None;
    }
    call.raw_input.as_ref().and_then(find).map(str::to_owned)
}

/// What a delegation's state, or a team work's, reads as.
pub(crate) fn state_label(state: CallState) -> String {
    match state {
        CallState::Queued => t!("排队中"),
        CallState::Running => t!("进行中"),
        CallState::Completed => t!("完成"),
        CallState::Failed => t!("失败"),
        CallState::Cancelled => t!("已取消"),
    }
}

impl ChatPane {
    /// Loads the delegations conversation `id` made.
    pub(crate) fn load_calls(self, id: ConversationId) {
        self.calls.set(Vec::new());
        let request = ListAgentCalls {
            parent_id: id.clone(),
        };
        self.workspace
            .request(request, self.notice, move |_, calls| {
                if self.open_id_untracked().as_ref() == Some(&id) {
                    self.calls.set(calls);
                }
            });
    }

    /// Keeps `call` as it now stands; the caller shows its parent.
    pub(crate) fn call_changed(self, call: AgentCall) {
        self.calls.update(|calls| {
            match calls.iter_mut().find(|held| held.id == call.id) {
                Some(held) => *held = call,
                None => calls.push(call),
            }
        });
    }

    /// `read` of the call `id` this column holds, without copying it.
    fn with_call<R>(
        self,
        id: &CallId,
        read: impl FnOnce(&AgentCall) -> R,
    ) -> Option<R> {
        self.calls
            .with(|calls| calls.iter().find(|c| c.id == *id).map(read))
    }

    /// Whom `call` went to: its profile's name, or its agent's.
    fn call_target(self, call: &AgentCall) -> String {
        let profile = call.profile_id.as_ref().and_then(|id| {
            self.workspace.my_agents.profiles.with(|profiles| {
                profiles
                    .iter()
                    .find(|p| p.id == *id)
                    .map(|p| p.name.clone())
            })
        });
        profile.unwrap_or_else(|| self.workspace.agent_called(&call.agent_id))
    }

    /// A tool call, followed by the card of the delegation it made.
    pub(crate) fn tool_with_call(
        self,
        content: impl Fn() -> Option<ChatContent> + Copy + 'static,
        shown: impl Fn() -> String + Copy + 'static,
    ) -> impl IntoElement {
        let call_ref = move || match content() {
            Some(ChatContent::ToolCall(call)) => dispatched_ref(&call),
            _ => None,
        };
        let made = move || {
            let call_ref = call_ref()?;
            self.calls.with(|calls| {
                calls
                    .iter()
                    .find(|call| call.call_ref == call_ref)
                    .map(|call| call.id.clone())
            })
        };
        view()
            .gap(px(6.0))
            .child(self.tool_row(content, shown))
            .child(each(
                move || made().into_iter().collect::<Vec<_>>(),
                |id| id.clone(),
                move |id, _| self.call_card(id.get_untracked()),
            ))
    }

    /// The card of delegation `id`: whom it went to, how it stands, its
    /// instruction's first line, and 打开 and 取消.
    fn call_card(self, id: CallId) -> impl IntoElement {
        // Kept aside so the closures below stay `Copy`.
        let key = stored(id);
        let name = move || {
            key.with(|id| self.with_call(id, |c| self.call_target(c)))
                .unwrap_or_default()
        };
        let open = move || {
            key.with(|id| self.with_call(id, |c| !c.state.is_ended()))
                .unwrap_or(false)
        };
        let child = move || {
            key.with(|id| self.with_call(id, |c| c.conversation_id.clone()))
                .flatten()
        };
        view()
            .max_w(px(560.0))
            .p(px(10.0))
            .gap(px(8.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(move || theme().border)
            .bg(token("surface"))
            .label(move || {
                SharedString::from(t!("委派：%{name}", name = name()))
            })
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        view()
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded(px(12.0))
                            .items_center()
                            .justify_center()
                            .bg(token("fill-2"))
                            .child(
                                text(move || {
                                    name()
                                        .chars()
                                        .next()
                                        .map(String::from)
                                        .unwrap_or_default()
                                })
                                .text_size(px(SMALL))
                                .font_weight(FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        text(name)
                            .text_size(px(BODY))
                            .font_weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(ui::tag(move || {
                        key.with(|id| {
                            self.with_call(id, |c| state_label(c.state))
                        })
                        .unwrap_or_default()
                    }))
                    .child(view().flex_1())
                    .child(when(
                        move || child().is_some(),
                        move || {
                            ui::button(
                                t!("打开"),
                                None,
                                Tone::Ghost,
                                move || {
                                    if let Some(child) = child() {
                                        self.open(child);
                                    }
                                },
                            )
                        },
                    ))
                    .child(when(open, move || {
                        ui::button(t!("取消"), None, Tone::Ghost, move || {
                            self.cancel_call(key.with(|id| id.clone()))
                        })
                    })),
            )
            .child(
                text(move || {
                    key.with(|id| {
                        self.with_call(id, |c| {
                            c.instruction.lines().next().map(str::to_owned)
                        })
                    })
                    .flatten()
                    .unwrap_or_default()
                })
                .text_size(px(SMALL))
                .text_color(token("text-muted"))
                .truncate(),
            )
    }

    /// Stops delegation `id`.
    fn cancel_call(self, id: CallId) {
        self.workspace.request(
            CancelAgentCall { id },
            self.notice,
            move |_, call| self.call_changed(call),
        );
    }

    /// The results a delegation brought back: one row each, its result
    /// folded until opened, never the raw JSON.
    pub(crate) fn results_card(
        self,
        results: Vec<CallResult>,
    ) -> impl IntoElement {
        view()
            .max_w(px(640.0))
            .self_end()
            .p(px(10.0))
            .gap(px(6.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(move || theme().border)
            .bg(token("fill"))
            .label(t!("委派结果"))
            .child(
                text(t!("委派结果"))
                    .text_size(px(SMALL))
                    .font_weight(FontWeight::MEDIUM),
            )
            .children(
                results
                    .into_iter()
                    .map(move |result| self.result_row(result)),
            )
    }

    /// One result: whom it came from and how it ended, its text behind
    /// 展开.
    fn result_row(self, result: CallResult) -> impl IntoElement {
        let unfolded = signal(false);
        let state = state_label(result.state);
        // Followed, not read once: the calls may load after this row.
        let key = stored((result.call_id.clone(), result.call_ref.clone()));
        let caption = move || {
            let name = key.with(|(id, call_ref)| {
                self.with_call(id, |c| self.call_target(c))
                    .unwrap_or_else(|| call_ref.clone())
            });
            t!("%{name} · %{state}", name = name, state = state.clone())
        };
        let body = result
            .result
            .clone()
            .or_else(|| result.error.clone())
            .unwrap_or_default();
        view()
            .gap(px(4.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(text(caption).text_size(px(SMALL)).flex_1())
                    .child(ui::button(
                        move || {
                            SharedString::from(if unfolded.get() {
                                t!("收起")
                            } else {
                                t!("展开")
                            })
                        },
                        None,
                        Tone::Ghost,
                        move || unfolded.set(!unfolded.get_untracked()),
                    )),
            )
            .child(when(
                move || unfolded.get(),
                move || {
                    text(body.clone())
                        .text_size(px(SMALL))
                        .line_height(LineHeight::Multiple(1.6))
                        .select_text()
                },
            ))
    }

    /// 返回 {parent}, in a delegated child's header.
    pub(crate) fn back_to_parent(self) -> impl IntoElement {
        let parent = move || {
            let id = self.open_id()?;
            self.workspace.conversations.with(|all| {
                let parent_id =
                    all.iter().find(|c| c.id == id)?.parent_id.clone()?;
                all.iter().find(|c| c.id == parent_id).cloned()
            })
        };
        when(
            move || parent().is_some(),
            move || {
                let title =
                    parent().map(|p| p.shown_title()).unwrap_or_default();
                ui::button(
                    t!("返回 %{title}", title = title),
                    Some(Icon::ArrowLeft),
                    Tone::Ghost,
                    move || {
                        if let Some(parent) = parent() {
                            self.open(parent.id);
                        }
                    },
                )
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use helm_protocol::model::ToolCallItem;

    use super::dispatched_ref;

    #[test]
    fn the_ref_is_found_in_a_dispatch_call_only() {
        let call = |title: &str, input: serde_json::Value| {
            ToolCallItem::builder()
                .tool_call_id("t")
                .title(title)
                .kind("other")
                .status("completed")
                .raw_input(Some(input))
                .build()
        };
        let nested = serde_json::json!({
            "server": "helm",
            "arguments": {"instruction": "x", "ref": "r1"},
        });
        assert_eq!(
            dispatched_ref(&call("helm: agent_dispatch", nested.clone())),
            Some("r1".to_owned())
        );
        assert_eq!(dispatched_ref(&call("helm: terminal_run", nested)), None);
    }
}
