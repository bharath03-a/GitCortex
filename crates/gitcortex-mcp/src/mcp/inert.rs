//! Render repository-controlled text so that neither a terminal nor a reader
//! takes it for something else.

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
