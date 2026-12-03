//! The `[[service]]` vocabulary the built-in providers share: its types, the `command` alias rule, and the
//! values derived from what a service declares. Each provider loads its own files.

use std::path::{Path, PathBuf};

use toml::{Table, Value};

use super::provider::DeclaredScope;
use crate::diagnostics::{self, Diagnostics};

/// A readiness probe, `[service.health]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Health {
    pub kind: HealthKind,
    /// A URL, a shell command, a regex, or a duration, by `kind`.
    pub target: String,
    /// In seconds.
    pub timeout: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthKind {
    Url,
    Cmd,
    Log,
    Uptime,
}

/// A startup retry policy, `[service.startup]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Startup {
    pub retries: i64,
    /// In seconds.
    pub retry_delay: f64,
}

/// The declared port of a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Port {
    Literal(i64),
    /// Kept as declared.
    Expression(String),
}

/// The declared `scope` of a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclScope {
    Project,
    Workspace,
}

impl From<DeclScope> for DeclaredScope {
    fn from(scope: DeclScope) -> Self {
        match scope {
            DeclScope::Project => Self::Env,
            DeclScope::Workspace => Self::Workspace,
        }
    }
}

/// Normalizes the deprecated `command` key of a `[[service]]` entry: alone it becomes `cmd`, with a warning
/// that names the service; beside `cmd` it is dropped.
pub fn command_alias(entry: &mut Table, diagnostics: &mut Diagnostics<'_>) {
    let Some(command) = entry.remove("command") else {
        return;
    };
    if entry.contains_key("cmd") {
        return;
    }
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<unknown>");
    let line = format!("warning: service '{name}': `command` is deprecated; rename it to `cmd`");
    diagnostics::notice(diagnostics.err, &line);
    entry.insert("cmd".to_owned(), command);
}

/// Whether a launch gives the pane no command.
pub fn interactive_at_launch(cmd: &str) -> bool {
    cmd.is_empty()
}

/// Whether the semantic checks call the service interactive.
pub fn interactive_for_checks(cmd: &str) -> bool {
    cmd.trim().is_empty()
}

/// The offset of a port expression, `WINTER_PORT_BASE + <offset>`; `None` when `expression` is not one.
pub fn port_offset(expression: &str) -> Option<i64> {
    let offset = expression
        .trim_start()
        .strip_prefix("WINTER_PORT_BASE")?
        .trim_start()
        .strip_prefix('+')?
        .trim();
    digits(offset)
}

/// The seconds of an uptime duration, a count and one of `s`, `m`, `h`, `d`; `None` when `text` is not one.
pub fn uptime_seconds(text: &str) -> Option<i64> {
    let text = text.trim();
    let mut characters = text.chars();
    let unit = match characters.next_back()? {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return None,
    };
    digits(characters.as_str())?.checked_mul(unit)
}

/// The number a non-empty run of ASCII digits writes.
fn digits(text: &str) -> Option<i64> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Whether the relative path `cwd`, read lexically, stays inside the scope root.
pub fn cwd_inside_scope(cwd: &str) -> bool {
    if cwd.starts_with('/') {
        return false;
    }
    let mut depth = 0_usize;
    for part in cwd.split('/') {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(above) => depth = above,
                None => return false,
            },
            _ => depth += 1,
        }
    }
    true
}

/// The directory a service starts in: `cwd` below the scope root, which is `<root>/<env>` for a feature
/// scope and `root` itself for the workspace scope, whose `env` is `None`.
pub fn launch_directory(root: &Path, env: Option<&str>, cwd: Option<&str>) -> PathBuf {
    let scope_root = match env {
        Some(env) => root.join(env),
        None => root.to_path_buf(),
    };
    match cwd {
        Some(cwd) if !cwd.is_empty() => scope_root.join(cwd),
        _ => scope_root,
    }
}

/// The names `value` references as `${NAME}`, each once, in first-appearance order.
pub fn references(value: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for (at, _) in value.match_indices("${") {
        if let Some(name) = reference_name(&value[at + 2..])
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    names
}

/// Each `${` of `value` that starts no reference, with what follows it up to and including the next `}`, or to
/// the end.
pub fn malformed_references(value: &str) -> Vec<&str> {
    value
        .match_indices("${")
        .filter(|(at, _)| reference_name(&value[at + 2..]).is_none())
        .map(|(at, _)| {
            let end = value[at..]
                .find('}')
                .map_or(value.len(), |close| at + close + 1);
            &value[at..end]
        })
        .collect()
}

/// One run of a declared value: text, or a `${NAME}` reference.
pub enum Part<'v> {
    Text(&'v str),
    Reference(&'v str),
}

/// `value` as its runs of text and references, in order.
pub fn parts(value: &str) -> Vec<Part<'_>> {
    let mut found = Vec::new();
    let mut text_from = 0;
    let mut at = 0;
    while let Some(offset) = value[at..].find("${") {
        let start = at + offset;
        if let Some(name) = reference_name(&value[start + 2..]) {
            if text_from < start {
                found.push(Part::Text(&value[text_from..start]));
            }
            found.push(Part::Reference(name));
            at = start + 2 + name.len() + 1;
            text_from = at;
        } else {
            at = start + 2;
        }
    }
    let rest = &value[text_from..];
    if !rest.is_empty() {
        found.push(Part::Text(rest));
    }
    found
}

/// The name of the reference whose `${` precedes `rest`.
pub(crate) fn reference_name(rest: &str) -> Option<&str> {
    let (name, _) = rest.split_once('}')?;
    let starts = |c: char| c.is_ascii_alphabetic() || c == '_';
    let continues = |c: char| c.is_ascii_alphanumeric() || c == '_';
    (name.starts_with(starts) && name.chars().all(continues)).then_some(name)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use toml::Table;

    use super::*;
    use crate::logging::Log;

    /// The entry `text` after the alias rule, and what the rule wrote.
    fn aliased(text: &str) -> (Table, String) {
        let mut entry: Table = toml::from_str(text).expect("valid TOML");
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        command_alias(&mut entry, &mut diagnostics);
        (entry, String::from_utf8(err).expect("UTF-8"))
    }

    fn table(text: &str) -> Table {
        toml::from_str(text).expect("valid TOML")
    }

    #[test]
    fn command_alone_becomes_cmd_with_one_warning_naming_the_service() {
        let (entry, written) = aliased("name = \"api\"\ncommand = \"run\"");

        assert_eq!(entry, table("name = \"api\"\ncmd = \"run\""));
        assert_eq!(written.lines().count(), 1, "{written}");
        assert!(written.contains("'api'"), "{written}");
        assert!(written.contains("deprecated"), "{written}");
    }

    #[test]
    fn the_alias_warning_without_a_string_name_names_unknown() {
        for text in ["command = \"run\"", "name = 3\ncommand = \"run\""] {
            let (_, written) = aliased(text);

            assert!(written.contains("<unknown>"), "{text}: {written}");
        }
    }

    #[test]
    fn command_beside_cmd_is_dropped_without_a_warning() {
        let (entry, written) = aliased("cmd = \"new\"\ncommand = \"old\"");

        assert_eq!(entry, table("cmd = \"new\""));
        assert_eq!(written, "");
    }

    #[test]
    fn an_entry_with_neither_key_is_unchanged() {
        let (entry, written) = aliased("name = \"api\"");

        assert_eq!(entry, table("name = \"api\""));
        assert_eq!(written, "");
    }

    #[test]
    fn interactive_is_empty_at_launch_and_blank_for_checks() {
        assert!(interactive_at_launch(""));
        assert!(!interactive_at_launch("  "));
        assert!(interactive_for_checks("  "));
        assert!(!interactive_for_checks("run"));
    }

    #[test]
    fn a_port_expression_gives_its_offset() {
        for expression in [
            "WINTER_PORT_BASE + 3",
            "WINTER_PORT_BASE+3",
            " WINTER_PORT_BASE + 3 ",
        ] {
            assert_eq!(port_offset(expression), Some(3), "{expression:?}");
        }
    }

    #[test]
    fn another_text_is_no_port_expression() {
        for expression in [
            "WINTER_PORT_BASE - 3",
            "3 + WINTER_PORT_BASE",
            "WINTER_PORT_BASE + x",
        ] {
            assert_eq!(port_offset(expression), None, "{expression:?}");
        }
    }

    #[test]
    fn an_uptime_duration_gives_its_seconds() {
        for (text, seconds) in [("30s", 30), ("2m", 120), ("1h", 3_600), ("1d", 86_400)] {
            assert_eq!(uptime_seconds(text), Some(seconds), "{text:?}");
        }
    }

    #[test]
    fn another_text_is_no_uptime_duration() {
        for text in ["1.5m", "10", "1w", ""] {
            assert_eq!(uptime_seconds(text), None, "{text:?}");
        }
    }

    #[test]
    fn cwd_inside_scope_is_read_lexically() {
        for cwd in ["api", "a/./b", "a/../b"] {
            assert!(cwd_inside_scope(cwd), "{cwd:?}");
        }
        for cwd in ["/srv", "..", "../x", "a/../../x"] {
            assert!(!cwd_inside_scope(cwd), "{cwd:?}");
        }
    }

    #[test]
    fn the_launch_directory_is_the_cwd_below_the_scope_root() {
        let root = Path::new("/ws");

        assert_eq!(
            launch_directory(root, Some("alpha"), Some("api")),
            PathBuf::from("/ws/alpha/api")
        );
        for cwd in [None, Some("")] {
            assert_eq!(
                launch_directory(root, Some("alpha"), cwd),
                PathBuf::from("/ws/alpha"),
                "{cwd:?}"
            );
        }
        assert_eq!(launch_directory(root, None, None), PathBuf::from("/ws"));
    }

    #[test]
    fn a_reference_is_a_name_in_braces() {
        assert_eq!(references("${A} ${_b1} ${A}"), ["A", "_b1"]);
        assert_eq!(references("$A"), [""; 0]);
        assert_eq!(malformed_references("${A} ${_b1} $A"), [""; 0]);
    }

    #[test]
    fn a_malformed_reference_runs_to_the_next_brace_or_the_end() {
        for text in ["${1A}", "${}", "${A"] {
            assert_eq!(malformed_references(text), [text]);
            assert_eq!(references(text), [""; 0], "{text:?}");
        }
        assert_eq!(malformed_references("x${1A}y${"), ["${1A}", "${"]);
    }

    #[test]
    fn a_declared_scope_maps_to_the_provider_scope() {
        assert_eq!(DeclaredScope::from(DeclScope::Project), DeclaredScope::Env);
        assert_eq!(
            DeclaredScope::from(DeclScope::Workspace),
            DeclaredScope::Workspace
        );
    }
}
