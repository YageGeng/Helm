//! Agent text as Markdown the way Antumi shows it.

/// Markdown for an agent's text with every single line break kept, as
/// Antumi's remark-breaks does: a paragraph line that another line of the
/// same paragraph follows ends in a hard break. Lines that open or are
/// other blocks (lists, headings, quotes, tables, fences) keep theirs, or
/// the backslash would show.
pub(super) fn hard_breaks(text: &str) -> String {
    /// Whether `line` is blank or opens a block other than a paragraph.
    fn opens_block(line: &str) -> bool {
        let line = line.trim_start();
        let ordered = line
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .strip_prefix(['.', ')'])
            .is_some_and(|rest| {
                rest.starts_with(' ')
                    && line.starts_with(|c: char| c.is_ascii_digit())
            });
        line.is_empty()
            || ordered
            || ["```", "~~~", "#", ">", "|", "- ", "* ", "+ ", "---", "==="]
                .iter()
                .any(|marker| line.starts_with(marker))
    }

    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let mut fenced = false;
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        let fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
        if fence {
            fenced = !fenced;
        }
        out.push_str(line);
        let Some(next) = lines.peek() else {
            break;
        };
        // A list item's text may take a break; a heading or table row not.
        let own_line =
            trimmed.starts_with(['#', '|']) || trimmed.is_empty() || fence;
        if !fenced && !own_line && !opens_block(next) {
            out.push('\\');
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::hard_breaks;

    #[test]
    fn single_line_breaks_are_kept_outside_code() {
        assert_eq!(
            hard_breaks("1\n2\n\nnext\n```\na\nb\n```\nend"),
            "1\\\n2\n\nnext\n```\na\nb\n```\nend"
        );
        // Block lines never end in a break that would show.
        assert_eq!(
            hard_breaks("# t\n- a\n- b\n1. c\n> q"),
            "# t\n- a\n- b\n1. c\n> q"
        );
        assert_eq!(hard_breaks("- a\n  more"), "- a\\\n  more");
    }
}
