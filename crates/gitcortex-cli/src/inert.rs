//! Render repository-controlled text (paths, symbols, refs) so that neither a
//! terminal nor a Markdown renderer interprets it.

/// Escape control characters, including terminal escapes, and the invisible
/// characters that reorder or hide text.
pub fn plain(text: &str) -> String {
    text.chars().fold(String::new(), |mut out, ch| {
        let hidden = matches!(ch,
            '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
        if ch.is_control() || hidden {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
        out
    })
}

/// Markdown code span whose fence no backtick run in `text` can close.
pub fn code_span(text: &str) -> String {
    let text = plain(text);
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// [`code_span`] for a table cell. A `|` ends the cell even inside a code span,
/// and `\|` is not safe after another backslash.
pub fn code_cell(text: &str) -> String {
    code_span(&text.replace('|', "\\u{7c}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = "a\n# x\r\u{1b}[31m``b` [l](https://e.example) <img src=x> @someone |";

    #[test]
    fn plain_text_has_no_control_or_reordering_characters() {
        let out = plain(&format!("{HOSTILE}\u{202e}\u{61c}\u{9b}"));
        let reorders = |c| matches!(c, '\u{202e}' | '\u{61c}');
        assert!(!out.chars().any(|c| c.is_control() || reorders(c)));
        assert!(out.starts_with("a\\n# x\\r\\u{1b}[31m"), "{out}");
        assert_eq!(plain("src/naïve file.rs"), "src/naïve file.rs");
    }

    #[test]
    fn code_span_fence_outlasts_backticks_in_the_text() {
        let out = code_span(HOSTILE);
        assert!(out.starts_with("```a\\n") && out.ends_with("|```"), "{out}");
        assert!(!out[3..out.len() - 3].contains("```"), "{out}");
        assert_eq!(code_span("`x`"), "`` `x` ``");
        assert_eq!(code_span("main"), "`main`");
    }

    #[test]
    fn code_cell_never_contains_a_cell_separator() {
        assert_eq!(code_cell("a\\|b"), "`a\\\\u{7c}b`");
    }
}
