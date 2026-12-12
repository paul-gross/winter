//! The key-spec grammar of `[keybindings]`: a written spec and the leader to the keys they stand for, the spec a
//! configuration value stands for, how a key is normalized for matching, and the text of a key.

use toml::Value;
use unicode_general_category::{GeneralCategory, get_general_category};

use crate::dashboard::terminal::{Key, KeyCode, Modifiers};
use crate::termination::{ConfigValue, KeySpecError, float_repr};

/// A parsed key spec: one key, or a sequence of two keys or more, each normalized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeySpec {
    /// Never empty.
    pub keys: Vec<Key>,
}

/// The leader's keys: `leader` checked for emptiness, then parsed with `<leader>` refused.
pub(crate) fn parse_leader(leader: &str) -> Result<Vec<Key>, KeySpecError> {
    if is_blank(leader) {
        return Err(KeySpecError::EmptyLeader);
    }
    items(leader, None)
}

/// `spec` with `<leader>` expanded to `leader`, the parsed leader.
pub(crate) fn parse(spec: &str, leader: &[Key]) -> Result<KeySpec, KeySpecError> {
    if is_blank(spec) {
        return Err(KeySpecError::Empty);
    }
    items(spec, Some(leader)).map(|keys| KeySpec { keys })
}

/// The key spec a `[keybindings.bindings]` value stands for: the reference's `str()` of the value for a string, a
/// number, and a boolean, and the TOML text of any other.
pub(crate) fn spec_text(value: &ConfigValue) -> String {
    let decoded = toml::from_str::<toml::Table>(&format!("v = {}", value.text))
        .ok()
        .and_then(|mut table| table.remove("v"));
    match decoded {
        Some(Value::String(text)) => text,
        Some(Value::Float(number)) => float_repr(number),
        Some(Value::Boolean(true)) => "True".to_owned(),
        Some(Value::Boolean(false)) => "False".to_owned(),
        _ => value.text.clone(),
    }
}

/// A key as it is matched: Shift+Tab and BackTab are BackTab without shift.
pub(crate) fn normalize(key: Key) -> Key {
    let back_tab = match key.code {
        KeyCode::BackTab => true,
        KeyCode::Tab => key.modifiers.shift,
        _ => false,
    };
    if !back_tab {
        return key;
    }
    Key {
        code: KeyCode::BackTab,
        modifiers: Modifiers {
            shift: false,
            ..key.modifiers
        },
    }
}

/// The text of one key in the footer and in the reports. No control character reaches it.
pub(crate) fn key_text(key: &Key) -> String {
    let name = match key.code {
        KeyCode::Char(' ') => "space".to_owned(),
        KeyCode::Char(c) => char_text(c),
        KeyCode::Enter => "⏎".to_owned(),
        KeyCode::Tab => "tab".to_owned(),
        KeyCode::BackTab => "shift+tab".to_owned(),
        KeyCode::Esc => "esc".to_owned(),
        KeyCode::Backspace => "⌫".to_owned(),
        KeyCode::Delete => "del".to_owned(),
        KeyCode::Insert => "insert".to_owned(),
        KeyCode::Up => "↑".to_owned(),
        KeyCode::Down => "↓".to_owned(),
        KeyCode::Left => "←".to_owned(),
        KeyCode::Right => "→".to_owned(),
        KeyCode::Home => "home".to_owned(),
        KeyCode::End => "end".to_owned(),
        KeyCode::PageUp => "pgup".to_owned(),
        KeyCode::PageDown => "pgdn".to_owned(),
        KeyCode::F(number) => format!("f{number}"),
    };
    let Modifiers { ctrl, alt, shift } = key.modifiers;
    let alt = if alt { "alt+" } else { "" };
    let shift = if shift { "shift+" } else { "" };
    let ctrl = if ctrl { "^" } else { "" };
    format!("{alt}{shift}{ctrl}{name}")
}

/// A character as typed; a control character by its caret form, or `\u{..}` above DEL.
fn char_text(c: char) -> String {
    match c {
        '\0'..='\x1f' => format!("^{}", char::from(c as u8 + 0x40)),
        '\x7f' => "^?".to_owned(),
        c if c.is_control() => c.escape_unicode().to_string(),
        c => c.to_string(),
    }
}

/// The keys of each item of `spec`, from the left. `leader` is what `<leader>` stands for, `None` while the leader
/// itself is parsed.
fn items(spec: &str, leader: Option<&[Key]>) -> Result<Vec<Key>, KeySpecError> {
    let mut keys = Vec::new();
    let mut rest = spec.chars();
    while let Some(c) = rest.next() {
        match c {
            '>' => return Err(KeySpecError::UnexpectedClose { spec: spec.into() }),
            '<' => {
                let Some((body, after)) = rest.as_str().split_once('>') else {
                    return Err(KeySpecError::Unclosed { spec: spec.into() });
                };
                rest = after.chars();
                if body.is_empty() {
                    return Err(KeySpecError::EmptyGroup { spec: spec.into() });
                }
                if body.eq_ignore_ascii_case("leader") {
                    keys.extend_from_slice(leader.ok_or(KeySpecError::LeaderInLeader)?);
                } else {
                    keys.push(normalize(group(body, spec)?));
                }
            }
            c => keys.push(Key {
                code: char_code(c),
                modifiers: Modifiers::default(),
            }),
        }
    }
    Ok(keys)
}

/// The key of the group `<body>`, which is not empty and not `leader` alone.
fn group(body: &str, spec: &str) -> Result<Key, KeySpecError> {
    let (prefixes, base) = match body.rsplit_once('-') {
        Some((prefixes, base)) => (Some(prefixes), base),
        None => (None, body),
    };
    if base.is_empty() {
        return Err(KeySpecError::MissingKey { spec: spec.into() });
    }
    if base.eq_ignore_ascii_case("leader") {
        return Err(KeySpecError::LeaderWithModifiers);
    }
    let mut code = match named(&base.to_lowercase()) {
        Some(code) => code,
        None => base_char(base, spec)?,
    };
    let mut modifiers = Modifiers::default();
    for modifier in prefixes.into_iter().flat_map(|text| text.split('-')) {
        match modifier {
            "C" | "c" => modifiers.ctrl = true,
            "A" | "a" | "M" | "m" => modifiers.alt = true,
            "S" | "s" => modifiers.shift = true,
            _ => {
                return Err(KeySpecError::UnknownModifier {
                    modifier: modifier.into(),
                    spec: spec.into(),
                });
            }
        }
    }
    // Shift on a letter is the uppercase of the letter as written: lowering first would change one such as ẞ. A
    // letter whose uppercase is several characters, such as ß, is kept.
    if modifiers.shift
        && let Some(written) = single(base.chars())
        && is_letter(written)
    {
        modifiers.shift = false;
        code = KeyCode::Char(single(written.to_uppercase()).unwrap_or(written));
    }
    Ok(Key { code, modifiers })
}

/// The key of a base that names none: one character, a letter lowered.
fn base_char(base: &str, spec: &str) -> Result<KeyCode, KeySpecError> {
    let Some(c) = single(base.chars()) else {
        return Err(KeySpecError::UnknownKeyName {
            name: base.into(),
            spec: spec.into(),
        });
    };
    if !is_letter(c) {
        return Ok(char_code(c));
    }
    single(c.to_lowercase())
        .map(KeyCode::Char)
        .ok_or_else(|| KeySpecError::Unlowerable {
            name: base.into(),
            spec: spec.into(),
        })
}

/// The key of a key name, given in lower case.
fn named(name: &str) -> Option<KeyCode> {
    Some(match name {
        "cr" | "return" | "enter" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        "bs" | "backspace" => KeyCode::Backspace,
        "esc" | "escape" => KeyCode::Esc,
        "del" | "delete" => KeyCode::Delete,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "insert" => KeyCode::Insert,
        "f1" => KeyCode::F(1),
        "f2" => KeyCode::F(2),
        "f3" => KeyCode::F(3),
        "f4" => KeyCode::F(4),
        "f5" => KeyCode::F(5),
        "f6" => KeyCode::F(6),
        "f7" => KeyCode::F(7),
        "f8" => KeyCode::F(8),
        "f9" => KeyCode::F(9),
        "f10" => KeyCode::F(10),
        "f11" => KeyCode::F(11),
        "f12" => KeyCode::F(12),
        _ => return None,
    })
}

/// The key a character stands for on its own.
fn char_code(c: char) -> KeyCode {
    match c {
        '\t' => KeyCode::Tab,
        c => KeyCode::Char(c),
    }
}

/// The only character of `chars`.
fn single(mut chars: impl Iterator<Item = char>) -> Option<char> {
    let first = chars.next()?;
    chars.next().is_none().then_some(first)
}

/// Python's `str.isalpha` of one character. `char::is_alphabetic` also takes letter numbers and marks.
fn is_letter(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::UppercaseLetter
            | GeneralCategory::LowercaseLetter
            | GeneralCategory::TitlecaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
    )
}

/// Whether `text` is empty or all white space as Python's `str.isspace` counts it, which takes U+001C to U+001F.
fn is_blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_model::config_value;

    fn key(code: KeyCode) -> Key {
        Key {
            code,
            modifiers: Modifiers::default(),
        }
    }

    fn char_key(c: char) -> Key {
        key(KeyCode::Char(c))
    }

    fn with(code: KeyCode, ctrl: bool, alt: bool, shift: bool) -> Key {
        Key {
            code,
            modifiers: Modifiers { ctrl, alt, shift },
        }
    }

    fn keys(spec: &str) -> Vec<Key> {
        parse(spec, &[char_key('\\')]).unwrap().keys
    }

    fn refusal(spec: &str) -> String {
        parse(spec, &[char_key('\\')]).unwrap_err().to_string()
    }

    #[test]
    fn each_written_form_gives_its_keys() {
        let ctrl = |c| with(KeyCode::Char(c), true, false, false);
        let alt = |c| with(KeyCode::Char(c), false, true, false);
        let cases = [
            ("s", vec![char_key('s')]),
            ("D", vec![char_key('D')]),
            ("<C-s>", vec![ctrl('s')]),
            ("<A-s>", vec![alt('s')]),
            ("<M-s>", vec![alt('s')]),
            ("<a-s>", vec![alt('s')]),
            ("<s-x>", vec![char_key('X')]),
            ("<c-m-s>", vec![with(KeyCode::Char('s'), true, true, false)]),
            ("<C-C-s>", vec![ctrl('s')]),
            ("<S-s>", vec![char_key('S')]),
            ("<C-A-s>", vec![with(KeyCode::Char('s'), true, true, false)]),
            ("<S-A-s>", vec![alt('S')]),
            ("<leader>S", vec![char_key('\\'), char_key('S')]),
            ("<LEADER>", vec![char_key('\\')]),
            ("gd", vec![char_key('g'), char_key('d')]),
            ("<C-x><C-s>", vec![ctrl('x'), ctrl('s')]),
            ("<C-S>", vec![ctrl('s')]),
            ("<D>", vec![char_key('d')]),
            ("<<>", vec![char_key('<')]),
            (" r", vec![char_key(' '), char_key('r')]),
            ("\tr", vec![key(KeyCode::Tab), char_key('r')]),
            ("<\t>", vec![key(KeyCode::Tab)]),
            ("<S-tab>", vec![key(KeyCode::BackTab)]),
            (
                "<C-S-Tab>",
                vec![with(KeyCode::BackTab, true, false, false)],
            ),
        ];
        for (spec, expected) in cases {
            assert_eq!(keys(spec), expected, "{spec}");
        }
    }

    #[test]
    fn each_key_name_gives_its_key_in_any_case() {
        let cases = [
            ("<cr>", KeyCode::Enter),
            ("<Return>", KeyCode::Enter),
            ("<ENTER>", KeyCode::Enter),
            ("<Tab>", KeyCode::Tab),
            ("<space>", KeyCode::Char(' ')),
            ("<bs>", KeyCode::Backspace),
            ("<backspace>", KeyCode::Backspace),
            ("<esc>", KeyCode::Esc),
            ("<escape>", KeyCode::Esc),
            ("<del>", KeyCode::Delete),
            ("<delete>", KeyCode::Delete),
            ("<up>", KeyCode::Up),
            ("<down>", KeyCode::Down),
            ("<left>", KeyCode::Left),
            ("<right>", KeyCode::Right),
            ("<home>", KeyCode::Home),
            ("<end>", KeyCode::End),
            ("<pageup>", KeyCode::PageUp),
            ("<pagedown>", KeyCode::PageDown),
            ("<insert>", KeyCode::Insert),
            // The Kelvin sign, whose lowercase is `k`.
            ("<bac\u{212a}space>", KeyCode::Backspace),
        ];
        for (spec, code) in cases {
            assert_eq!(keys(spec), [key(code)], "{spec}");
        }
        for number in 1..=12 {
            assert_eq!(keys(&format!("<f{number}>")), [key(KeyCode::F(number))]);
        }
    }

    #[test]
    fn a_leader_of_two_keys_contributes_both() {
        let leader = parse_leader("ab").unwrap();
        assert_eq!(
            parse("<leader>x", &leader).unwrap().keys,
            [char_key('a'), char_key('b'), char_key('x')]
        );
        assert_eq!(parse_leader("<space>").unwrap(), [char_key(' ')]);
    }

    #[test]
    fn a_letter_is_what_python_counts_as_one() {
        let cases = [
            ("<S-ß>", char_key('ß')),
            ("<S-ẞ>", char_key('ẞ')),
            ("<S-é>", char_key('É')),
            ("<É>", char_key('é')),
            ("<Ⅰ>", char_key('Ⅰ')),
            ("<S-Ⅰ>", with(KeyCode::Char('Ⅰ'), false, false, true)),
            ("<S-1>", with(KeyCode::Char('1'), false, false, true)),
            ("İ", char_key('İ')),
        ];
        for (spec, expected) in cases {
            assert_eq!(keys(spec), [expected], "{spec}");
        }
    }

    #[test]
    fn each_parse_error_names_the_spec_as_repr_does() {
        let cases = [
            ("", "empty key spec"),
            ("  ", "empty key spec"),
            ("\u{1c}", "empty key spec"),
            (">", "unexpected '>' in '>'"),
            ("<C-s", "unclosed '<' in '<C-s'"),
            ("<>", "empty '<>' group in '<>'"),
            ("<C->", "missing key after modifier in '<C->'"),
            ("<->", "missing key after modifier in '<->'"),
            ("<C-->", "missing key after modifier in '<C-->'"),
            ("<C-leader>", "<leader> may not be combined with modifiers"),
            ("<C-LEADER>", "<leader> may not be combined with modifiers"),
            ("<f13>", "unknown key name 'f13' in '<f13>'"),
            ("<X-s>", "unknown modifier 'X' in '<X-s>'"),
            ("<C--s>", "unknown modifier '' in '<C--s>'"),
            ("<İ>", "key 'İ' has no one-character lowercase in '<İ>'"),
            ("<S-İ>", "key 'İ' has no one-character lowercase in '<S-İ>'"),
            ("<C-İ>", "key 'İ' has no one-character lowercase in '<C-İ>'"),
            ("'\n>", "unexpected '>' in \"'\\n>\""),
        ];
        for (spec, message) in cases {
            assert_eq!(refusal(spec), message, "{spec:?}");
        }
    }

    #[test]
    fn the_first_error_of_the_order_is_the_one_answered() {
        let cases = [
            ("><", "unexpected '>' in '><'"),
            ("<f13>>", "unknown key name 'f13' in '<f13>>'"),
            ("<x-leader>", "<leader> may not be combined with modifiers"),
            ("<X-f13>", "unknown key name 'f13' in '<X-f13>'"),
            ("<X-İ>", "key 'İ' has no one-character lowercase in '<X-İ>'"),
            ("<X-Y-s>", "unknown modifier 'X' in '<X-Y-s>'"),
        ];
        for (spec, message) in cases {
            assert_eq!(refusal(spec), message, "{spec:?}");
        }
    }

    #[test]
    fn the_leader_is_refused_when_blank_or_naming_itself() {
        for leader in ["", " ", "\u{1c}"] {
            let error = parse_leader(leader).unwrap_err();
            assert_eq!(error.to_string(), "empty leader key", "{leader:?}");
        }
        assert_eq!(
            parse_leader("<leader>").unwrap_err().to_string(),
            "leader key may not contain <leader>"
        );
        assert_eq!(
            parse_leader("<C-s").unwrap_err().to_string(),
            "unclosed '<' in '<C-s'"
        );
    }

    #[test]
    fn a_value_reads_as_the_reference_prints_it() {
        let cases = [
            (r#""<C-s>""#, "<C-s>"),
            (r#""a\"b'\n""#, "a\"b'\n"),
            ("3", "3"),
            ("0x10", "16"),
            ("1.5", "1.5"),
            ("1e20", "1e+20"),
            ("true", "True"),
            ("false", "False"),
            (r#"["a", 1]"#, r#"["a", 1]"#),
            ("1979-05-27", "1979-05-27"),
        ];
        for (written, expected) in cases {
            let table: toml::Table = toml::from_str(&format!("v = {written}")).unwrap();
            assert_eq!(spec_text(&config_value(&table["v"])), expected, "{written}");
        }
    }

    #[test]
    fn shift_tab_and_back_tab_are_matched_as_one_key() {
        let back_tab = key(KeyCode::BackTab);
        for fed in [
            with(KeyCode::Tab, false, false, true),
            with(KeyCode::BackTab, false, false, true),
            back_tab,
        ] {
            assert_eq!(normalize(fed), back_tab, "{fed:?}");
        }
        for fed in [
            key(KeyCode::Tab),
            with(KeyCode::Char('a'), true, false, false),
            with(KeyCode::Up, false, false, true),
        ] {
            assert_eq!(normalize(fed), fed);
        }
    }

    #[test]
    fn a_key_reads_as_its_glyph_and_modifiers() {
        let ctrl = |code| with(code, true, false, false);
        let cases = [
            (char_key(' '), "space"),
            (char_key('\\'), "\\"),
            (char_key(','), ","),
            (key(KeyCode::Enter), "⏎"),
            (key(KeyCode::Tab), "tab"),
            (key(KeyCode::BackTab), "shift+tab"),
            (key(KeyCode::Esc), "esc"),
            (key(KeyCode::Backspace), "⌫"),
            (key(KeyCode::Delete), "del"),
            (key(KeyCode::Insert), "insert"),
            (key(KeyCode::F(5)), "f5"),
            (key(KeyCode::Up), "↑"),
            (key(KeyCode::Down), "↓"),
            (key(KeyCode::Left), "←"),
            (key(KeyCode::Right), "→"),
            (key(KeyCode::Home), "home"),
            (key(KeyCode::End), "end"),
            (key(KeyCode::PageUp), "pgup"),
            (key(KeyCode::PageDown), "pgdn"),
            (char_key('\n'), "^J"),
            (char_key('\0'), "^@"),
            (char_key('\u{1b}'), "^["),
            (char_key('\u{7f}'), "^?"),
            (char_key('\u{9b}'), "\\u{9b}"),
            (with(KeyCode::Up, false, false, true), "shift+↑"),
            (ctrl(KeyCode::Char('k')), "^k"),
            (ctrl(KeyCode::Char(' ')), "^space"),
            (with(KeyCode::Char('s'), true, true, false), "alt+^s"),
            (with(KeyCode::Up, true, true, true), "alt+shift+^↑"),
        ];
        for (key, text) in cases {
            assert_eq!(key_text(&key), text, "{key:?}");
        }
    }
}
