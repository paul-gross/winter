//! The results of a doctor probe, and the parser that reads one probe's output into them.
//!
//! The parser is pure: it takes the text a probe wrote and the way it exited, and starts nothing.

mod json;

use json::Value;

/// How one check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

/// One probe protocol record, or one the binary composes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    /// The extension's resolved prefix, the extension's name for a manifest failure, or `project`.
    pub source: String,
    pub name: String,
    pub status: CheckStatus,
    pub message: String,
    pub remediation: Option<String>,
}

/// The name a result carries when the probe's output, not a probe record, is what it reports.
const PROTOCOL_NAME: &str = "doctor";

/// How many characters of an unreadable line its message quotes.
const QUOTED_LINE: usize = 80;

/// The results of one probe: one per non-blank stdout line in order, then a `fail` when `exit` is not zero.
/// `exit` is the exit code, or minus the signal number when the probe was killed.
pub fn parse_probe_output(source: &str, stdout: &str, stderr: &str, exit: i32) -> Vec<ProbeResult> {
    let mut results: Vec<ProbeResult> = lines(stdout)
        .into_iter()
        .map(strip)
        .filter(|line| !line.is_empty())
        .map(|line| read_line(source, line))
        .collect();
    if exit != 0 {
        let stderr = strip(stderr);
        let message = if stderr.is_empty() {
            format!("probe exited with code {exit}")
        } else {
            stderr.to_owned()
        };
        results.push(result(
            source,
            PROTOCOL_NAME,
            CheckStatus::Fail,
            message,
            None,
        ));
    }
    results
}

fn result(
    source: &str,
    name: &str,
    status: CheckStatus,
    message: String,
    remediation: Option<String>,
) -> ProbeResult {
    ProbeResult {
        source: source.to_owned(),
        name: name.to_owned(),
        status,
        message,
        remediation,
    }
}

fn violation(source: &str, message: String) -> ProbeResult {
    result(source, PROTOCOL_NAME, CheckStatus::Warn, message, None)
}

fn read_line(source: &str, line: &str) -> ProbeResult {
    let Some(value) = json::parse(line) else {
        let start: String = line.chars().take(QUOTED_LINE).collect();
        return violation(source, format!("unparseable line: {start}"));
    };
    let Value::Dict(pairs) = value else {
        return violation(
            source,
            format!("expected JSON object, got {}", value.type_name()),
        );
    };
    let field = |key: &str| pairs.iter().find(|(name, _)| name == key).map(|(_, v)| v);
    let name = match field("name") {
        Some(Value::Str(name)) if !name.is_empty() => name.as_str(),
        _ => return violation(source, "probe missing `name`".to_owned()),
    };
    let status = match field("status") {
        Some(Value::Str(text)) if text == "pass" => CheckStatus::Pass,
        Some(Value::Str(text)) if text == "warn" => CheckStatus::Warn,
        Some(Value::Str(text)) if text == "fail" => CheckStatus::Fail,
        other => {
            let given = other.map_or_else(|| "None".to_owned(), Value::to_text);
            return result(
                source,
                name,
                CheckStatus::Warn,
                format!("unknown status `{given}` (expected pass/warn/fail)"),
                None,
            );
        }
    };
    let message = match field("message") {
        None | Some(Value::Null) => String::new(),
        Some(value) => value.to_text(),
    };
    let remediation = field("remediation")
        .filter(|value| value.is_truthy())
        .map(Value::to_text);
    result(source, name, status, message, remediation)
}

/// `text` split into lines at the boundaries the reference tool's `splitlines` uses; no line keeps its ending.
fn lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        out.push(&text[start..at]);
        start = at + c.len_utf8();
        if c == '\r' && matches!(chars.peek(), Some((_, '\n'))) {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `text` without the white space at its ends: Rust's white space and the four information separators.
fn strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(stdout: &str) -> Vec<ProbeResult> {
        parse_probe_output("ext", stdout, "", 0)
    }

    fn one(stdout: &str) -> ProbeResult {
        let mut results = parse(stdout);
        assert_eq!(results.len(), 1, "{results:?}");
        results.remove(0)
    }

    #[test]
    fn a_line_that_is_not_json_warns_with_its_start() {
        let found = one("not json");
        assert_eq!(found.name, "doctor");
        assert_eq!(found.status, CheckStatus::Warn);
        assert_eq!(found.message, "unparseable line: not json");
        assert_eq!(found.source, "ext");
        let long = "x".repeat(200);
        assert_eq!(
            one(&long).message,
            format!("unparseable line: {}", "x".repeat(80))
        );
    }

    #[test]
    fn json_that_is_not_an_object_warns() {
        for (line, kind) in [
            ("[1]", "list"),
            (r#""x""#, "str"),
            ("3", "int"),
            ("1.5", "float"),
            ("true", "bool"),
            ("null", "NoneType"),
        ] {
            let found = one(line);
            assert_eq!(found.name, "doctor");
            assert_eq!(found.status, CheckStatus::Warn);
            assert_eq!(found.message, format!("expected JSON object, got {kind}"));
        }
    }

    #[test]
    fn an_object_without_a_usable_name_warns() {
        for line in [
            r#"{"status":"pass"}"#,
            r#"{"name":""}"#,
            r#"{"name":5,"status":"pass"}"#,
        ] {
            let found = one(line);
            assert_eq!(found.name, "doctor");
            assert_eq!(found.status, CheckStatus::Warn);
            assert_eq!(found.message, "probe missing `name`");
        }
    }

    #[test]
    fn an_unknown_status_warns_under_the_given_name() {
        let found = one(r#"{"name":"db","status":"meh"}"#);
        assert_eq!(found.name, "db");
        assert_eq!(found.status, CheckStatus::Warn);
        assert_eq!(
            found.message,
            "unknown status `meh` (expected pass/warn/fail)"
        );
        assert_eq!(one(r#"{"name":"db","status":[1]}"#).name, "db");
        assert!(
            one(r#"{"name":"db","status":[1,"a"]}"#)
                .message
                .contains("[1, 'a']")
        );
        assert!(
            one(r#"{"name":"db","status":{"k":1}}"#)
                .message
                .contains("{'k': 1}")
        );
        assert!(one(r#"{"name":"db"}"#).message.contains("`None`"));
        assert!(
            one(r#"{"name":"db","status":"PASS"}"#)
                .message
                .contains("`PASS`")
        );
    }

    #[test]
    fn each_status_is_read() {
        for (status, expected) in [
            ("pass", CheckStatus::Pass),
            ("warn", CheckStatus::Warn),
            ("fail", CheckStatus::Fail),
        ] {
            let found = one(&format!(r#"{{"name":"n","status":"{status}"}}"#));
            assert_eq!(found.status, expected);
            assert_eq!(found.message, "");
            assert_eq!(found.remediation, None);
        }
    }

    #[test]
    fn the_message_is_str_of_its_value() {
        for (value, expected) in [
            ("5", "5"),
            ("true", "True"),
            (r#"[1, "a"]"#, "[1, 'a']"),
            ("1.0", "1.0"),
            ("null", ""),
            (r#""text""#, "text"),
        ] {
            let line = format!(r#"{{"name":"n","status":"pass","message":{value}}}"#);
            assert_eq!(one(&line).message, expected, "{value}");
        }
    }

    #[test]
    fn a_falsy_remediation_is_none_and_any_other_is_str() {
        for falsy in [r#""""#, "0", "false", "[]", "null"] {
            let line = format!(r#"{{"name":"n","status":"pass","remediation":{falsy}}}"#);
            assert_eq!(one(&line).remediation, None, "{falsy}");
        }
        for (value, expected) in [("2", "2"), ("NaN", "nan"), (r#""fix it""#, "fix it")] {
            let line = format!(r#"{{"name":"n","status":"pass","remediation":{value}}}"#);
            assert_eq!(one(&line).remediation.as_deref(), Some(expected), "{value}");
        }
    }

    #[test]
    fn lines_split_at_every_boundary_of_the_reference() {
        let record = |name: &str| format!(r#"{{"name":"{name}","status":"pass"}}"#);
        for boundary in [
            "\r\n", "\r", "\n", "\u{b}", "\u{c}", "\u{1c}", "\u{1d}", "\u{1e}", "\u{85}",
            "\u{2028}", "\u{2029}",
        ] {
            let text = format!("{}{boundary}{}", record("a"), record("b"));
            let names: Vec<_> = parse(&text).into_iter().map(|r| r.name).collect();
            assert_eq!(names, ["a", "b"], "{boundary:?}");
        }
    }

    #[test]
    fn the_unit_separator_strips_but_does_not_split() {
        let found = one("\u{1f}{\"name\":\"a\",\"status\":\"pass\"}\u{1f}");
        assert_eq!(found.name, "a");
        assert_eq!(
            parse("{\"name\":\"a\",\u{1f}\"status\":\"pass\"}")[0].name,
            "doctor"
        );
    }

    #[test]
    fn blank_lines_are_skipped_and_edges_do_not_prevent_a_parse() {
        assert!(parse("").is_empty());
        assert!(parse(" \n\t\n\u{a0}\n").is_empty());
        let found = one("  \t{\"name\":\"a\",\"status\":\"pass\"}  \n");
        assert_eq!(found.status, CheckStatus::Pass);
    }

    #[test]
    fn a_nan_value_is_read() {
        let found = one(r#"{"name":"a","status":"pass","x":NaN}"#);
        assert_eq!(found.status, CheckStatus::Pass);
    }

    #[test]
    fn a_repeated_key_keeps_its_last_value() {
        let found = one(r#"{"name":"a","status":"fail","status":"pass"}"#);
        assert_eq!(found.status, CheckStatus::Pass);
    }

    #[test]
    fn a_nested_repeated_key_keeps_its_first_position() {
        let found = one(r#"{"name":"a","status":"pass","message":{"a":1,"b":2,"a":3}}"#);
        assert_eq!(found.message, "{'a': 3, 'b': 2}");
    }

    #[test]
    fn a_float_that_overflows_renders_inf() {
        let found = one(r#"{"name":"a","status":"pass","message":1e400}"#);
        assert_eq!(found.message, "inf");
    }

    #[test]
    fn a_lone_surrogate_is_read() {
        let found = one(r#"{"name":"a","status":"pass","message":"\ud800"}"#);
        assert_eq!(found.message, "\u{fffd}");
    }

    #[test]
    fn over_deep_nesting_is_an_unparseable_line() {
        let deep = "[".repeat(100_000);
        let found = one(&deep);
        assert_eq!(found.status, CheckStatus::Warn);
        assert!(found.message.starts_with("unparseable line: "));
    }

    #[test]
    fn a_non_zero_exit_appends_one_fail_after_the_lines() {
        let stdout = "{\"name\":\"a\",\"status\":\"pass\"}\n{\"name\":\"b\",\"status\":\"warn\"}\nnot json\n";
        let results = parse_probe_output("ext", stdout, " boom\n", 2);
        let names: Vec<_> = results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "doctor", "doctor"]);
        let last = &results[3];
        assert_eq!(last.status, CheckStatus::Fail);
        assert_eq!(last.message, "boom");
        assert_eq!(last.remediation, None);
        let empty = parse_probe_output("ext", "", "", 2);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].message, "probe exited with code 2");
        assert_eq!(
            parse_probe_output("ext", "", "\u{1f}\n", -9)[0].message,
            "probe exited with code -9"
        );
    }

    #[test]
    fn a_clean_exit_with_no_output_gives_nothing() {
        assert!(parse_probe_output("ext", "", "ignored", 0).is_empty());
    }
}
