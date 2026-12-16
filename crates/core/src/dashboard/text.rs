//! The one sanitizer of text a screen draws.

use std::borrow::Cow;
use std::fmt::Write as _;

/// Every string read from a repository, a child process, or a failure, before a screen places it in a cell.
///
/// Each C0 control (U+0000-U+001F) but tab and line feed, DEL (U+007F), and each C1 control (U+0080-U+009F)
/// becomes the escape that names it: a caret and a letter for C0 and DEL (ESC is `^[`, DEL is `^?`), and
/// `\u{..}` for C1 (U+009B is `\u{9b}`). A tab becomes one space. A line feed is kept: a screen that draws one
/// line splits or cuts there itself, and never draws it as a control. Text with none of these is returned
/// borrowed.
pub(crate) fn safe(text: &str) -> Cow<'_, str> {
    if !text.chars().any(needs_escape) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push(' '),
            '\u{7f}' => out.push_str("^?"),
            // A C0 control is the caret and the character 0x40 above it.
            c if c.is_ascii_control() && c != '\n' => {
                out.push('^');
                out.push(char::from(c as u8 + 0x40));
            }
            c if ('\u{80}'..='\u{9f}').contains(&c) => {
                write!(out, "\\u{{{:x}}}", u32::from(c)).expect("a string takes a write");
            }
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// `text` as one drawn line: through [`safe`], with the line feed it keeps escaped too.
pub(crate) fn one_line(text: &str) -> String {
    safe(text).replace('\n', "^J")
}

fn needs_escape(c: char) -> bool {
    c == '\t' || (c.is_control() && c != '\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_c0_control_but_tab_and_line_feed_becomes_its_caret() {
        for code in 0u8..0x20 {
            if code == b'\t' || code == b'\n' {
                continue;
            }
            let text = char::from(code).to_string();
            let expected = format!("^{}", char::from(code + 0x40));
            assert_eq!(safe(&text), expected, "U+{code:04X}");
        }
        assert_eq!(safe("\u{1b}[31mred"), "^[[31mred");
    }

    #[test]
    fn delete_becomes_its_caret() {
        assert_eq!(safe("a\u{7f}b"), "a^?b");
    }

    #[test]
    fn every_c1_control_becomes_its_unicode_escape() {
        for code in 0x80u32..=0x9f {
            let text = char::from_u32(code).expect("a scalar").to_string();
            assert_eq!(safe(&text), format!("\\u{{{code:x}}}"), "U+{code:04X}");
        }
        assert_eq!(safe("\u{9b}"), "\\u{9b}");
    }

    #[test]
    fn a_tab_becomes_one_space_and_a_line_feed_is_kept() {
        assert_eq!(safe("a\tb\nc"), "a b\nc");
    }

    #[test]
    fn text_with_no_control_is_borrowed_unchanged() {
        let text = "plain — text, ünïcode \u{a0}\u{a1}";
        assert!(matches!(safe(text), Cow::Borrowed(same) if same == text));
        assert!(matches!(safe("one\nline"), Cow::Borrowed("one\nline")));
    }
}
