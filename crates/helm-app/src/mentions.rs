//! `@` references to project files in the composer: candidates as the
//! user types, written into the text as `@path`
//! (`docs/specs/M2-session.md` §2.9, 2.4c).

use helm_protocol::core::ListFiles;
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::chat::ChatPane;
use crate::{PAGE_READING, SMALL, token};

/// The `@` word the draft ends with, without its `@` (and an opening
/// quote); `None` when the draft does not end in one.
fn typed_mention(draft: &str) -> Option<&str> {
    let last = draft.rsplit(char::is_whitespace).next()?;
    let query = last.strip_prefix('@')?;
    Some(query.strip_prefix('"').unwrap_or(query))
}

/// `draft` with its trailing `@` word replaced by a reference to `path`,
/// quoted when the path holds a space, and a space to type on.
fn with_mention(draft: &str, path: &str) -> String {
    let start = draft
        .rfind(char::is_whitespace)
        .map_or(0, |index| index + 1);
    let kept = draft.get(..start).unwrap_or_default();
    if path.contains(' ') {
        format!("{kept}@\"{path}\" ")
    } else {
        format!("{kept}@{path} ")
    }
}

impl ChatPane {
    /// Looks up candidates whenever the draft ends in an `@` word. Call
    /// once, under the app's owner.
    pub(crate) fn watch_mentions(self) {
        effect(move || {
            let draft = self.draft.get();
            let query = typed_mention(&draft).map(str::to_owned);
            let project_id = match (query.as_ref(), self.conversation.get()) {
                (Some(_), Some(id)) => {
                    self.workspace.conversations.with(|all| {
                        all.iter()
                            .find(|c| c.id == id)
                            .and_then(|c| c.project_id.clone())
                    })
                }
                _ => None,
            };
            let (Some(query), Some(project_id)) = (query, project_id) else {
                self.mentions.set(Vec::new());
                return;
            };
            self.workspace.task(async move {
                let Some(client) = self.workspace.client() else {
                    return;
                };
                let list = ListFiles {
                    project_id,
                    query: query.clone(),
                };
                match client.call(list).await {
                    // Only if the user has not typed on meanwhile.
                    Ok(paths) => {
                        let current = self.draft.get_untracked();
                        if typed_mention(&current) == Some(query.as_str()) {
                            self.mentions.set(paths);
                        }
                    }
                    Err(error) => {
                        tracing::warn!("looking up files failed: {}", error)
                    }
                }
            });
        });
    }

    /// Writes the reference to `path` over the `@` word being typed.
    fn insert_mention(self, path: &str) {
        let draft = self.draft.get_untracked();
        self.draft.set(with_mention(&draft, path));
        self.mentions.set(Vec::new());
    }

    /// The candidates above the composer.
    pub(crate) fn mention_list(self) -> impl IntoElement {
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(8.0))
            .child(
                view()
                    .p(px(4.0))
                    .max_h(px(320.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_lg()
                    .child(scroll().child(each(
                        move || self.mentions.get(),
                        |path| path.clone(),
                        move |path, _| {
                            let shown = path.get_untracked();
                            view()
                                .min_h(px(32.0))
                                .px(px(8.0))
                                .justify_center()
                                .rounded(px(8.0))
                                .hover(|s| s.bg(token("fill")))
                                .label(t!("引用：%{shown}", shown = shown))
                                .on_press(move || {
                                    self.insert_mention(&path.get_untracked())
                                })
                                .child(
                                    text(shown).text_size(px(SMALL)).truncate(),
                                )
                        },
                    ))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{typed_mention, with_mention};

    #[test]
    fn only_a_trailing_at_word_is_a_mention() {
        assert_eq!(typed_mention("look at @src/li"), Some("src/li"));
        assert_eq!(typed_mention("@"), Some(""));
        assert_eq!(typed_mention("look at @\"my"), Some("my"));
        assert_eq!(typed_mention("look at @src/lib.rs "), None);
        assert_eq!(typed_mention("mail me@home"), None);
    }

    #[test]
    fn mentions_replace_the_word_and_quote_spaces() {
        assert_eq!(with_mention("see @li", "src/lib.rs"), "see @src/lib.rs ");
        assert_eq!(with_mention("@my", "my notes.md"), "@\"my notes.md\" ");
    }
}
