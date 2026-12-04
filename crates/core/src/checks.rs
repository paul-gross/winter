//! The results of a doctor probe and the findings of a lint check, the parsers that read one script's output into
//! them, and the lint runners that start the scripts and read their output back.
//!
//! The parsers are pure: each takes the text a script wrote and the way it exited, and starts nothing. The probe
//! runners of `probes` and the lint runners here start the scripts and hand what they wrote to the parsers.

mod digits;
mod json;
mod probes;

use std::path::{Path, PathBuf};

use json::Value;

use crate::config_model::Workspace;
use crate::extensions::{self, Contribution, Extension, ExtensionSet};
use crate::ports::Ports;
use crate::scripts::{self, Refusal, Row, ScriptCall};

pub use probes::{run_extension_probes, run_workspace_probe};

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

/// The findings of one contributor that declares lint scripts, empty when its scripts ran clean. A contributor
/// that declares none has no outcome, so "no checks contributed" and "checks ran clean" stay apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintCheckOutcome {
    /// As a [`LintFinding`]'s source.
    pub source: String,
    pub findings: Vec<LintFinding>,
}

/// Which part of the workspace a lint check is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LintScopeKind {
    All,
    Repo,
    Env,
    Changed,
}

impl LintScopeKind {
    /// The word `WINTER_LINT_SCOPE` carries.
    pub fn word(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Repo => "repo",
            Self::Env => "env",
            Self::Changed => "changed",
        }
    }
}

/// One resolved lint scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintScope {
    pub kind: LintScopeKind,
    /// The absolute paths `WINTER_LINT_PATHS` joins by newlines.
    pub paths: Vec<PathBuf>,
}

/// One finding protocol record, or one the binary composes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintFinding {
    /// As a [`ProbeResult`]'s source.
    pub source: String,
    pub check: String,
    pub status: CheckStatus,
    pub message: String,
    pub file: Option<String>,
    pub line: Option<i64>,
    pub remediation: Option<String>,
}

/// The source of the workspace's own results.
const WORKSPACE_SOURCE: &str = "project";

/// The check a finding carries when an extension's manifest failed to load.
const MANIFEST_CHECK: &str = "manifest";

/// The name a result carries when the probe's output, not a probe record, is what it reports.
const PROTOCOL_NAME: &str = "doctor";

/// The check a finding carries when the lint check's output, not a finding record, is what it reports.
const LINT_CHECK: &str = "lint";

/// How many characters of an unreadable line its message quotes.
const QUOTED_LINE: usize = 80;

/// The results of one probe: one per non-blank stdout line in order, then a `fail` when `exit` is not zero.
/// `exit` is the exit code, or minus the signal number when the probe was killed.
pub fn parse_probe_output(source: &str, stdout: &str, stderr: &str, exit: i32) -> Vec<ProbeResult> {
    let mut results: Vec<ProbeResult> = records(stdout)
        .map(|line| read_probe_line(source, line))
        .collect();
    if let Some(message) = exit_message(stderr, exit, "probe") {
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

/// The findings of one lint check: one per non-blank stdout line in order, then a `fail` when `exit` is not zero.
/// `exit` is the exit code, or minus the signal number when the check was killed.
pub fn parse_lint_output(source: &str, stdout: &str, stderr: &str, exit: i32) -> Vec<LintFinding> {
    let mut findings: Vec<LintFinding> = records(stdout)
        .map(|line| read_lint_line(source, line))
        .collect();
    if let Some(message) = exit_message(stderr, exit, "lint check") {
        findings.push(lint_violation(source, CheckStatus::Fail, message));
    }
    findings
}

/// The workspace's own lint scripts run once each against `scope`, in declared order: `None` when it declares none,
/// else one outcome with source `project`. A script that may not or cannot start is its one `fail`, and the later
/// scripts still run.
pub fn run_workspace_lint(
    ports: &Ports<'_>,
    workspace: &Workspace,
    cli: &Path,
    scope: &LintScope,
) -> Option<LintCheckOutcome> {
    let scripts = &workspace.config.lint_scripts;
    if scripts.is_empty() {
        return None;
    }
    let lint = lint_row(cli, scope);
    let findings = scripts
        .iter()
        .flat_map(|declared| {
            run_lint_script(
                ports,
                workspace,
                WORKSPACE_SOURCE,
                &workspace.root,
                "workspace",
                declared,
                Row::WorkspaceLint { lint },
            )
        })
        .collect();
    Some(LintCheckOutcome {
        source: WORKSPACE_SOURCE.to_owned(),
        findings,
    })
}

/// Each adopted member of `set.extensions` with a manifest file, in order, runs its manifest's lint scripts once
/// each against `scope`. A manifest that fails to load is one outcome with source the extension's name, a manifest
/// declaring no lint script adds none, and any other member adds one outcome with source its resolved prefix. A
/// failing script or extension never stops a later one.
pub fn run_extension_lint(
    ports: &Ports<'_>,
    workspace: &Workspace,
    set: &ExtensionSet,
    cli: &Path,
    scope: &LintScope,
) -> Vec<LintCheckOutcome> {
    let mode = workspace.config.adopt_extensions;
    set.extensions
        .iter()
        .filter(|extension| extensions::adopts(mode, extension, Contribution::Lint))
        .filter_map(|extension| extension_lint(ports, workspace, extension, cli, scope))
        .collect()
}

fn extension_lint(
    ports: &Ports<'_>,
    workspace: &Workspace,
    extension: &Extension,
    cli: &Path,
    scope: &LintScope,
) -> Option<LintCheckOutcome> {
    let manifest = match extensions::load_manifest(ports.files, extension, extension.manifest) {
        Ok(manifest) => manifest,
        Err(error) => {
            return Some(LintCheckOutcome {
                source: extension.name.clone(),
                findings: vec![LintFinding {
                    source: extension.name.clone(),
                    check: MANIFEST_CHECK.to_owned(),
                    status: CheckStatus::Fail,
                    message: error.to_string(),
                    file: None,
                    line: None,
                    remediation: None,
                }],
            });
        }
    };
    if manifest.lint.is_empty() {
        return None;
    }
    let config_dir = ports.files.resolve(&extension.config_dir);
    let row = Row::ExtensionLint {
        extension: scripts::Extension {
            source: &extension.source,
            prefix: &manifest.prefix,
            config_dir: &config_dir,
            service_prefix: &workspace.config.service_prefix,
        },
        lint: lint_row(cli, scope),
    };
    let findings = manifest
        .lint
        .iter()
        .flat_map(|declared| {
            run_lint_script(
                ports,
                workspace,
                &manifest.prefix,
                &extension.source,
                "extension",
                declared,
                row,
            )
        })
        .collect();
    Some(LintCheckOutcome {
        source: manifest.prefix.clone(),
        findings,
    })
}

fn lint_row<'a>(cli: &'a Path, scope: &'a LintScope) -> scripts::Lint<'a> {
    scripts::Lint {
        cli,
        scope: scope.kind.word(),
        paths: &scope.paths,
    }
}

/// The findings of the script `declared` in `directory`, run captured with `row`'s call, or the one `fail` of the
/// refusal or start error that kept it from running. `owner` names the directory in an escape's message.
fn run_lint_script(
    ports: &Ports<'_>,
    workspace: &Workspace,
    source: &str,
    directory: &Path,
    owner: &str,
    declared: &str,
    row: Row<'_>,
) -> Vec<LintFinding> {
    let script = match scripts::preflight(ports.files, directory, declared) {
        Ok(script) => script,
        Err(refusal) => return vec![refused(source, owner, declared, refusal)],
    };
    let call = ScriptCall::new(row, &workspace.root, &script, ports.tracer);
    match call.lend(|call| ports.programs.run(call)) {
        Ok(finished) => parse_lint_output(
            source,
            &String::from_utf8_lossy(&finished.stdout),
            &String::from_utf8_lossy(&finished.stderr),
            finished.exit.number(),
        ),
        Err(error) => vec![lint_failure(
            source,
            format!(
                "lint script {} could not be started: {error}",
                script.display()
            ),
            None,
        )],
    }
}

/// The one `fail` of a script `refusal` kept from running.
fn refused(source: &str, owner: &str, declared: &str, refusal: Refusal) -> LintFinding {
    match refusal {
        Refusal::Escaping(_) => lint_failure(
            source,
            format!("lint path `{declared}` escapes the {owner} directory"),
            None,
        ),
        Refusal::Missing(path) => lint_failure(
            source,
            format!("lint script not found at {}", path.display()),
            None,
        ),
        Refusal::NotExecutable(path) => lint_failure(
            source,
            format!("lint script not executable: {}", path.display()),
            Some(format!("chmod +x {}", path.display())),
        ),
    }
}

fn lint_failure(source: &str, message: String, remediation: Option<String>) -> LintFinding {
    LintFinding {
        remediation,
        ..lint_violation(source, CheckStatus::Fail, message)
    }
}

/// The non-blank lines of `stdout`, each stripped.
fn records(stdout: &str) -> impl Iterator<Item = &str> {
    lines(stdout)
        .into_iter()
        .map(strip)
        .filter(|line| !line.is_empty())
}

/// The message of the `fail` a non-zero `exit` appends: the stripped stderr, or one naming the exit code.
fn exit_message(stderr: &str, exit: i32, what: &str) -> Option<String> {
    if exit == 0 {
        return None;
    }
    let stderr = strip(stderr);
    Some(if stderr.is_empty() {
        format!("{what} exited with code {exit}")
    } else {
        stderr.to_owned()
    })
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

fn lint_violation(source: &str, status: CheckStatus, message: String) -> LintFinding {
    LintFinding {
        source: source.to_owned(),
        check: LINT_CHECK.to_owned(),
        status,
        message,
        file: None,
        line: None,
        remediation: None,
    }
}

/// The pairs of the one object `line` holds, or the message of the violation it is instead.
fn read_object(line: &str) -> Result<Vec<(String, Value)>, String> {
    let Some(value) = json::parse(line) else {
        let start: String = line.chars().take(QUOTED_LINE).collect();
        return Err(format!("unparseable line: {start}"));
    };
    match value {
        Value::Dict(pairs) => Ok(pairs),
        other => Err(format!("expected JSON object, got {}", other.type_name())),
    }
}

/// The value of `key` in `pairs`.
fn field<'a>(pairs: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    pairs.iter().find(|(name, _)| name == key).map(|(_, v)| v)
}

/// The status `pairs` give, or the message naming the unknown status given instead.
fn read_status(pairs: &[(String, Value)]) -> Result<CheckStatus, String> {
    match field(pairs, "status") {
        Some(Value::Str(text)) if text == "pass" => Ok(CheckStatus::Pass),
        Some(Value::Str(text)) if text == "warn" => Ok(CheckStatus::Warn),
        Some(Value::Str(text)) if text == "fail" => Ok(CheckStatus::Fail),
        other => {
            let given = other.map_or_else(|| "None".to_owned(), Value::to_text);
            Err(format!(
                "unknown status `{given}` (expected pass/warn/fail)"
            ))
        }
    }
}

/// The message `pairs` give: absent or null is empty, and any other value is its text.
fn read_message(pairs: &[(String, Value)]) -> String {
    match field(pairs, "message") {
        None | Some(Value::Null) => String::new(),
        Some(value) => value.to_text(),
    }
}

/// The remediation `pairs` give: a falsy value is none, and any other is its text.
fn read_remediation(pairs: &[(String, Value)]) -> Option<String> {
    field(pairs, "remediation")
        .filter(|value| value.is_truthy())
        .map(Value::to_text)
}

fn read_probe_line(source: &str, line: &str) -> ProbeResult {
    let pairs = match read_object(line) {
        Ok(pairs) => pairs,
        Err(message) => return violation(source, message),
    };
    let name = match field(&pairs, "name") {
        Some(Value::Str(name)) if !name.is_empty() => name.as_str(),
        _ => return violation(source, "probe missing `name`".to_owned()),
    };
    let status = match read_status(&pairs) {
        Ok(status) => status,
        Err(message) => return result(source, name, CheckStatus::Warn, message, None),
    };
    result(
        source,
        name,
        status,
        read_message(&pairs),
        read_remediation(&pairs),
    )
}

fn read_lint_line(source: &str, line: &str) -> LintFinding {
    let pairs = match read_object(line) {
        Ok(pairs) => pairs,
        Err(message) => return lint_violation(source, CheckStatus::Warn, message),
    };
    let check = match field(&pairs, "check").filter(|value| value.is_truthy()) {
        Some(value) => Some(value),
        None => field(&pairs, "name"),
    };
    let check = match check {
        Some(Value::Str(check)) if !check.is_empty() => check.clone(),
        _ => {
            return lint_violation(
                source,
                CheckStatus::Warn,
                "finding missing `check`".to_owned(),
            );
        }
    };
    let status = match read_status(&pairs) {
        Ok(status) => status,
        Err(message) => {
            return LintFinding {
                source: source.to_owned(),
                check,
                status: CheckStatus::Warn,
                message,
                file: None,
                line: None,
                remediation: None,
            };
        }
    };
    LintFinding {
        source: source.to_owned(),
        check,
        status,
        message: read_message(&pairs),
        file: read_file(&pairs),
        line: read_line_number(&pairs),
        remediation: read_remediation(&pairs),
    }
}

/// The file `pairs` give: a non-empty string, else none.
fn read_file(pairs: &[(String, Value)]) -> Option<String> {
    match field(pairs, "file") {
        Some(Value::Str(file)) if !file.is_empty() => Some(file.clone()),
        _ => None,
    }
}

/// The line `pairs` give: an integer, or a string whose stripped form is all decimal digits, that fits an `i64`;
/// else none. A boolean is not an integer here.
fn read_line_number(pairs: &[(String, Value)]) -> Option<i64> {
    match field(pairs, "line") {
        Some(Value::Int(digits)) => digits.parse().ok(),
        Some(Value::Str(text)) => digits::read(strip(text)),
        _ => None,
    }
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

    #[test]
    fn each_lint_scope_kind_answers_its_contract_word() {
        let words: Vec<&str> = [
            LintScopeKind::All,
            LintScopeKind::Repo,
            LintScopeKind::Env,
            LintScopeKind::Changed,
        ]
        .into_iter()
        .map(LintScopeKind::word)
        .collect();
        assert_eq!(words, ["all", "repo", "env", "changed"]);
    }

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

    fn lint(stdout: &str) -> LintFinding {
        let mut findings = parse_lint_output("ext", stdout, "", 0);
        assert_eq!(findings.len(), 1, "{findings:?}");
        findings.remove(0)
    }

    fn line_of(value: &str) -> Option<i64> {
        lint(&format!(
            r#"{{"check":"c","status":"pass","line":{value}}}"#
        ))
        .line
    }

    fn file_of(value: &str) -> Option<String> {
        lint(&format!(
            r#"{{"check":"c","status":"pass","file":{value}}}"#
        ))
        .file
    }

    #[test]
    fn the_check_is_a_truthy_check_else_the_name() {
        for (line, expected) in [
            (r#"{"check":"a","status":"pass"}"#, "a"),
            (r#"{"name":"b","status":"pass"}"#, "b"),
            (r#"{"check":"","name":"b","status":"pass"}"#, "b"),
            (r#"{"check":0,"name":"b","status":"pass"}"#, "b"),
        ] {
            let found = lint(line);
            assert_eq!(found.check, expected, "{line}");
            assert_eq!(found.status, CheckStatus::Pass, "{line}");
        }
    }

    #[test]
    fn a_finding_without_a_usable_check_warns_under_lint() {
        for line in [
            r#"{"check":5,"status":"pass"}"#,
            r#"{"status":"pass"}"#,
            r#"{"check":"","name":"","status":"pass"}"#,
            r#"{"check":false,"name":7,"status":"pass"}"#,
        ] {
            let found = lint(line);
            assert_eq!(found.check, "lint", "{line}");
            assert_eq!(found.status, CheckStatus::Warn, "{line}");
            assert_eq!(found.message, "finding missing `check`", "{line}");
            assert_eq!(found.source, "ext");
        }
    }

    #[test]
    fn the_line_is_an_integer_or_a_decimal_digit_string() {
        assert_eq!(line_of("7"), Some(7));
        assert_eq!(line_of(r#"" 12 ""#), Some(12));
        assert_eq!(line_of(r#""٣""#), Some(3));
        assert_eq!(line_of("-3"), Some(-3));
        assert_eq!(line_of("-0"), Some(0));
        assert_eq!(line_of(r#""　\u001f42\n""#), Some(42));
        for value in [
            "true",
            "false",
            "1.5",
            r#""1a""#,
            r#""²""#,
            r#""""#,
            r#""  ""#,
            r#""-3""#,
            "9223372036854775808",
            "-9223372036854775809",
            r#""9223372036854775808""#,
            "null",
            "[7]",
        ] {
            assert_eq!(line_of(value), None, "{value}");
        }
        assert_eq!(line_of("9223372036854775807"), Some(i64::MAX));
        assert_eq!(line_of("-9223372036854775808"), Some(i64::MIN));
        assert_eq!(lint(r#"{"check":"c","status":"pass"}"#).line, None);
    }

    #[test]
    fn the_file_is_a_non_empty_string() {
        assert_eq!(file_of(r#""src/a.rs""#).as_deref(), Some("src/a.rs"));
        for value in [r#""""#, "3", "null"] {
            assert_eq!(file_of(value), None, "{value}");
        }
        assert_eq!(lint(r#"{"check":"c","status":"pass"}"#).file, None);
    }

    #[test]
    fn violations_warn_in_order_then_a_non_zero_exit_fails() {
        let stdout = "not json\n[1]\n{\"check\":\"x\",\"status\":\"meh\"}\n";
        let findings = parse_lint_output("ext", stdout, "oops\n", 1);
        let shape: Vec<_> = findings
            .iter()
            .map(|f| (f.check.as_str(), f.status))
            .collect();
        assert_eq!(
            shape,
            [
                ("lint", CheckStatus::Warn),
                ("lint", CheckStatus::Warn),
                ("x", CheckStatus::Warn),
                ("lint", CheckStatus::Fail),
            ]
        );
        assert_eq!(findings[0].message, "unparseable line: not json");
        assert_eq!(findings[1].message, "expected JSON object, got list");
        assert_eq!(
            findings[2].message,
            "unknown status `meh` (expected pass/warn/fail)"
        );
        assert_eq!(findings[3].message, "oops");
        assert!(findings.iter().all(|f| f.source == "ext"
            && f.file.is_none()
            && f.line.is_none()
            && f.remediation.is_none()));
        let empty = parse_lint_output("ext", "", " \n", 3);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].message, "lint check exited with code 3");
        assert!(parse_lint_output("ext", "", "ignored", 0).is_empty());
    }

    #[test]
    fn a_finding_reads_message_and_remediation_as_a_probe_does() {
        let found = lint(
            r#"{"check":"c","status":"fail","message":[1, "a"],"remediation":0,"file":"f","line":"2"}"#,
        );
        assert_eq!(found.status, CheckStatus::Fail);
        assert_eq!(found.message, "[1, 'a']");
        assert_eq!(found.remediation, None);
        assert_eq!(found.file.as_deref(), Some("f"));
        assert_eq!(found.line, Some(2));
        let found = lint(r#"{"check":"c","status":"warn","message":null,"remediation":2}"#);
        assert_eq!(found.status, CheckStatus::Warn);
        assert_eq!(found.message, "");
        assert_eq!(found.remediation.as_deref(), Some("2"));
    }
}
