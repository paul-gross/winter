//! The reader of one JSON line, as the reference tool's `json.loads` reads it, and the text its `str()` gives.
//!
//! The reader is of its own because it accepts `NaN`, `Infinity`, and `-Infinity`, and keeps an integer of any
//! length whole; `serde_json` does neither without a feature that every module of the crate would then share.

use crate::termination::{float_repr, repr};

/// The deepest nesting of arrays and objects read; a deeper line is not read.
const MAX_DEPTH: usize = 512;

/// One JSON value.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Value {
    Null,
    Bool(bool),
    /// The decimal digits with an optional leading minus; `-0` is read as `0`.
    Int(String),
    Float(f64),
    Str(String),
    List(Vec<Value>),
    /// The pairs in the order their keys first appeared; a repeated key keeps its last value.
    Dict(Vec<(String, Value)>),
}

impl Value {
    /// The text `str()` gives the value: a string is itself, and nested strings are quoted.
    pub(super) fn to_text(&self) -> String {
        match self {
            Value::Str(text) => text.clone(),
            other => other.nested_text(),
        }
    }

    fn nested_text(&self) -> String {
        match self {
            Value::Null => "None".to_owned(),
            Value::Bool(true) => "True".to_owned(),
            Value::Bool(false) => "False".to_owned(),
            Value::Int(digits) => digits.clone(),
            Value::Float(number) => float_repr(*number),
            Value::Str(text) => repr(text),
            Value::List(items) => {
                let parts: Vec<String> = items.iter().map(Value::nested_text).collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Dict(pairs) => {
                let parts: Vec<String> = pairs
                    .iter()
                    .map(|(key, value)| format!("{}: {}", repr(key), value.nested_text()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }

    /// Whether the value is true as a condition: not `null`, `false`, zero, or empty.
    pub(super) fn is_truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            Value::Int(digits) => digits != "0",
            Value::Float(number) => *number != 0.0,
            Value::Str(text) => !text.is_empty(),
            Value::List(items) => !items.is_empty(),
            Value::Dict(pairs) => !pairs.is_empty(),
        }
    }

    /// The name of the value's type, as the reference tool names it.
    pub(super) fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "str",
            Value::List(_) => "list",
            Value::Dict(_) => "dict",
        }
    }
}

/// The one value `line` holds, or `None` when it is not JSON.
pub(super) fn parse(line: &str) -> Option<Value> {
    let mut reader = Reader {
        chars: line.chars().collect(),
        at: 0,
    };
    reader.skip_space();
    let value = reader.value(0)?;
    reader.skip_space();
    (reader.at == reader.chars.len()).then_some(value)
}

struct Reader {
    chars: Vec<char>,
    at: usize,
}

impl Reader {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let count = word.chars().count();
        let matches = self
            .chars
            .get(self.at..self.at + count)
            .is_some_and(|slice| slice.iter().copied().eq(word.chars()));
        if matches {
            self.at += count;
        }
        matches
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        match self.peek()? {
            '"' => self.string().map(Value::Str),
            '{' => self.object(depth),
            '[' => self.array(depth),
            'n' => self.eat_word("null").then_some(Value::Null),
            't' => self.eat_word("true").then_some(Value::Bool(true)),
            'f' => self.eat_word("false").then_some(Value::Bool(false)),
            'N' => self.eat_word("NaN").then_some(Value::Float(f64::NAN)),
            'I' => self
                .eat_word("Infinity")
                .then_some(Value::Float(f64::INFINITY)),
            '-' if self.chars.get(self.at + 1) == Some(&'I') => {
                self.at += 1;
                self.eat_word("Infinity")
                    .then_some(Value::Float(f64::NEG_INFINITY))
            }
            '-' | '0'..='9' => self.number(),
            _ => None,
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        self.at - start
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.at;
        self.eat('-');
        if self.eat('0') {
            // A leading zero ends the integer part.
        } else if !matches!(self.peek(), Some('1'..='9')) {
            return None;
        } else {
            self.digits();
        }
        let integer_end = self.at;
        let mut is_float = false;
        if self.peek() == Some('.')
            && self
                .chars
                .get(self.at + 1)
                .is_some_and(char::is_ascii_digit)
        {
            self.at += 1;
            self.digits();
            is_float = true;
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            let mark = self.at;
            self.at += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.at += 1;
            }
            if self.digits() == 0 {
                self.at = mark;
            } else {
                is_float = true;
            }
        }
        if is_float {
            let text: String = self.chars[start..self.at].iter().collect();
            return text.parse::<f64>().ok().map(Value::Float);
        }
        let text: String = self.chars[start..integer_end].iter().collect();
        Some(Value::Int(if text == "-0" { "0".to_owned() } else { text }))
    }

    fn hex4(&mut self) -> Option<u32> {
        let slice = self.chars.get(self.at..self.at + 4)?;
        let mut code = 0;
        for c in slice {
            code = code * 16 + c.to_digit(16)?;
        }
        self.at += 4;
        Some(code)
    }

    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let c = self.peek()?;
            self.at += 1;
            match c {
                '"' => return Some(out),
                '\\' => {
                    let escape = self.peek()?;
                    self.at += 1;
                    match escape {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => out.push(self.unicode_escape()?),
                        _ => return None,
                    }
                }
                c if (c as u32) < 0x20 => return None,
                c => out.push(c),
            }
        }
    }

    /// The character of a `\u` escape whose `u` is read; a surrogate pair joins, and a lone surrogate, which a
    /// Rust string cannot hold, reads as U+FFFD.
    fn unicode_escape(&mut self) -> Option<char> {
        let first = self.hex4()?;
        if (0xD800..0xDC00).contains(&first)
            && self.chars.get(self.at) == Some(&'\\')
            && self.chars.get(self.at + 1) == Some(&'u')
        {
            let mark = self.at;
            self.at += 2;
            match self.hex4() {
                Some(second) if (0xDC00..0xE000).contains(&second) => {
                    let code = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                    return Some(char::from_u32(code).unwrap_or('\u{FFFD}'));
                }
                _ => self.at = mark,
            }
        }
        Some(char::from_u32(first).unwrap_or('\u{FFFD}'))
    }

    fn array(&mut self, depth: usize) -> Option<Value> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.at += 1;
        let mut items = Vec::new();
        self.skip_space();
        if self.eat(']') {
            return Some(Value::List(items));
        }
        loop {
            self.skip_space();
            items.push(self.value(depth + 1)?);
            self.skip_space();
            if self.eat(']') {
                return Some(Value::List(items));
            }
            if !self.eat(',') {
                return None;
            }
        }
    }

    fn object(&mut self, depth: usize) -> Option<Value> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.at += 1;
        let mut pairs: Vec<(String, Value)> = Vec::new();
        self.skip_space();
        if self.eat('}') {
            return Some(Value::Dict(pairs));
        }
        loop {
            self.skip_space();
            if self.peek() != Some('"') {
                return None;
            }
            let key = self.string()?;
            self.skip_space();
            if !self.eat(':') {
                return None;
            }
            self.skip_space();
            let value = self.value(depth + 1)?;
            match pairs.iter_mut().find(|(existing, _)| *existing == key) {
                Some(pair) => pair.1 = value,
                None => pairs.push((key, value)),
            }
            self.skip_space();
            if self.eat('}') {
                return Some(Value::Dict(pairs));
            }
            if !self.eat(',') {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &str) -> String {
        parse(line).expect("a value").to_text()
    }

    #[test]
    fn scalars_render_as_str_renders_them() {
        assert_eq!(text("5"), "5");
        assert_eq!(text("-0"), "0");
        assert_eq!(text("1.0"), "1.0");
        assert_eq!(text("1e16"), "1e+16");
        assert_eq!(text("0.00001"), "1e-05");
        assert_eq!(text("1e400"), "inf");
        assert_eq!(text("-Infinity"), "-inf");
        assert_eq!(text("NaN"), "nan");
        assert_eq!(text("null"), "None");
        assert_eq!(text("true"), "True");
        assert_eq!(text("false"), "False");
        assert_eq!(text(r#""x""#), "x");
    }

    #[test]
    fn an_integer_keeps_every_digit() {
        let digits = "9".repeat(5000);
        assert_eq!(text(&digits), digits);
    }

    #[test]
    fn containers_render_with_quoted_strings() {
        assert_eq!(text(r#"[1, "a", [], {}]"#), "[1, 'a', [], {}]");
        assert_eq!(text(r#"{"k": "v", "n": null}"#), "{'k': 'v', 'n': None}");
    }

    #[test]
    fn a_repeated_key_keeps_its_first_position_and_last_value() {
        assert_eq!(text(r#"{"a":1,"b":2,"a":3}"#), "{'a': 3, 'b': 2}");
    }

    #[test]
    fn truthiness_follows_the_reference() {
        for falsy in ["null", "false", "0", "-0", "0.0", r#""""#, "[]", "{}"] {
            assert!(!parse(falsy).expect("a value").is_truthy(), "{falsy}");
        }
        for truthy in ["true", "2", "0.5", "NaN", r#""x""#, "[0]", r#"{"a":0}"#] {
            assert!(parse(truthy).expect("a value").is_truthy(), "{truthy}");
        }
    }

    #[test]
    fn type_names_are_the_reference_names() {
        for (line, name) in [
            ("[]", "list"),
            (r#""x""#, "str"),
            ("1", "int"),
            ("1.5", "float"),
            ("true", "bool"),
            ("null", "NoneType"),
        ] {
            assert_eq!(parse(line).expect("a value").type_name(), name);
        }
    }

    #[test]
    fn white_space_is_only_the_four_json_characters() {
        assert!(parse(" \t\r\n1 \n").is_some());
        assert!(parse("\u{b}1").is_none());
        assert!(parse("\u{a0}1").is_none());
    }

    #[test]
    fn malformed_lines_are_not_read() {
        for line in [
            "",
            "not json",
            "[1,]",
            "{\"a\":1,}",
            "{\"a\"}",
            "1 2",
            "01",
            "1.",
            "-",
            "\"a\nb\"",
            "\"\\x\"",
            "\"abc",
            "[1",
            "٣",
            "tru",
            "+1",
            "{1:2}",
        ] {
            assert!(parse(line).is_none(), "{line:?}");
        }
    }

    #[test]
    fn a_surrogate_pair_joins_and_a_lone_surrogate_reads() {
        assert_eq!(text(r#""\ud834\udd1e""#), "\u{1d11e}");
        assert_eq!(text(r#""\ud800""#), "\u{fffd}");
        assert_eq!(text(r#""\udc00x""#), "\u{fffd}x");
        assert_eq!(text(r#""\ud800\u0041""#), "\u{fffd}A");
    }

    #[test]
    fn escapes_are_read() {
        assert_eq!(text(r#""a\n\t\"\\\/\u00e9""#), "a\n\t\"\\/é");
    }

    #[test]
    fn nesting_past_the_bound_is_not_read() {
        let deep = "[".repeat(100_000);
        assert!(parse(&deep).is_none());
        let within = format!("{}{}", "[".repeat(512), "]".repeat(512));
        assert!(parse(&within).is_some());
        let over = format!("{}{}", "[".repeat(513), "]".repeat(513));
        assert!(parse(&over).is_none());
    }
}
