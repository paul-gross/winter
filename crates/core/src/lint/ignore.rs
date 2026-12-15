//! The `[lint.ignore]` path patterns, compiled into matchers that answer for every pattern text.
//!
//! A pattern is matched against the path within its repository: `*` and `?` stay in one directory, `**` spans any
//! number. `compile` is total: any text yields a [`PathGlob`] or a [`GlobError`], never a panic.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use fancy_regex::{Regex, RegexBuilder};
use toml::{Table, Value};

use crate::checks::{CheckStatus, LintFinding, LintScope};
use crate::files::ReadFiles;
use crate::lint::builtin::PRUNE;
use crate::termination::ConfigError;
use crate::workspace_files::{CONFIG_FILE, LOCAL_CONFIG_FILE};
use crate::{config_file, config_merge, config_model};

/// A single exemption and its declaration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IgnoreRule {
    pub repo: String,
    pub root: PathBuf,
    pub glob: String,
    pub check: Option<String>,
    pub origin: Option<Origin>,
}

/// The workspace declaration of a rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Origin {
    pub table: String,
    pub key: String,
    pub spelled: String,
}

impl IgnoreRule {
    /// The declaration as it appears in reports.
    pub fn label(&self) -> String {
        if let Some(origin) = &self.origin {
            format!(
                "workspace [{}] {} = \"{}\"",
                origin.table, origin.key, origin.spelled
            )
        } else if let Some(check) = &self.check {
            format!(
                "{} [lint.ignore.checks] {} = \"{}\"",
                self.repo, check, self.glob
            )
        } else {
            format!("{} [lint.ignore] paths = \"{}\"", self.repo, self.glob)
        }
    }
}

/// Findings retained, suppressed, and produced by the exemption pass.
pub struct Outcome {
    pub kept: Vec<LintFinding>,
    pub ignored: Vec<(LintFinding, IgnoreRule)>,
    pub diagnostics: Vec<LintFinding>,
}

/// Exemption state shared by all scopes of one run.
pub struct Exemptions<'f> {
    files: &'f dyn ReadFiles,
    root: PathBuf,
    walks: HashMap<PathBuf, Vec<PathBuf>>,
}

const REPO_FIX: &str = "Fix the ignore declaration — as written it suppresses nothing.";
const WS_FIX: &str =
    "Fix the declaration or remove it. A rule winter cannot read suppresses nothing.";

impl<'f> Exemptions<'f> {
    pub fn new(files: &'f dyn ReadFiles, root: &Path) -> Self {
        Self {
            files,
            root: files.resolve(root),
            walks: HashMap::new(),
        }
    }

    pub fn apply(&mut self, findings: Vec<LintFinding>, scope: &LintScope) -> Outcome {
        let paths: Vec<_> = scope.paths.iter().map(|p| self.files.resolve(p)).collect();
        let mut diagnostics = Vec::new();
        let mut rules = self.repository_rules(&paths, &mut diagnostics);
        rules.extend(self.workspace_rules(&paths, &mut diagnostics));
        let mut live = Vec::new();
        for rule in rules {
            match compile(&rule.glob) {
                Ok(glob) => live.push((rule, glob)),
                Err(error) => diagnostics.push(self.diag(
                    CheckStatus::Warn,
                    format!("unusable glob in {} — {error}", rule.label()),
                    self.rel(&rule.root.join("winter-ext.toml")),
                    REPO_FIX,
                )),
            }
        }
        let mut kept = Vec::new();
        let mut ignored = Vec::new();
        for finding in findings {
            let matched = finding
                .file
                .as_deref()
                .filter(|s| !s.is_empty() && !s.contains('\0'))
                .and_then(|file| {
                    let path = Path::new(file);
                    let absolute = self.files.resolve(
                        if path.is_absolute() {
                            path.to_path_buf()
                        } else {
                            self.root.join(path)
                        }
                        .as_path(),
                    );
                    live.iter().find(|(rule, glob)| {
                        rule.check.as_ref().is_none_or(|c| c == &finding.check)
                            && absolute
                                .strip_prefix(&rule.root)
                                .ok()
                                .is_some_and(|p| glob.matches(&relative(p)))
                    })
                });
            if let Some((rule, _)) = matched {
                ignored.push((finding, rule.clone()));
            } else {
                kept.push(finding);
            }
        }
        for (rule, glob) in &live {
            if ignored.iter().any(|(_, used)| used == rule) {
                continue;
            }
            let entries = self.walks.entry(rule.root.clone()).or_insert_with(|| {
                let mut entries = Vec::new();
                walk_entries(self.files, &rule.root, &mut entries);
                entries
            });
            let matching: Vec<_> = entries
                .iter()
                .filter(|entry| {
                    glob.matches(&relative(entry.strip_prefix(&rule.root).unwrap_or(entry)))
                })
                .collect();
            let reason = if matching.is_empty() {
                Some("matches no file in the repo")
            } else if matching
                .iter()
                .any(|entry| paths.iter().any(|path| entry.starts_with(path)))
            {
                Some("suppressed no finding")
            } else {
                None
            };
            if let Some(reason) = reason {
                let file = if rule.origin.is_some() {
                    CONFIG_FILE.into()
                } else {
                    self.rel(&rule.root.join("winter-ext.toml"))
                };
                diagnostics.push(self.diag(
                    CheckStatus::Warn,
                    format!("stale ignore rule — {} {reason}", rule.label()),
                    file,
                    "Delete the rule. An ignore that suppresses nothing is a false claim about the repo.",
                ));
            }
        }
        Outcome {
            kept,
            ignored,
            diagnostics,
        }
    }

    fn diag(&self, status: CheckStatus, message: String, file: String, fix: &str) -> LintFinding {
        LintFinding {
            source: "core".into(),
            check: "lint-ignore".into(),
            status,
            message,
            file: Some(file),
            line: None,
            remediation: Some(fix.into()),
        }
    }

    fn rel(&self, path: &Path) -> String {
        relative(path.strip_prefix(&self.root).unwrap_or(path))
    }

    fn repository_rules(&self, paths: &[PathBuf], diags: &mut Vec<LintFinding>) -> Vec<IgnoreRule> {
        let mut roots = Vec::new();
        for path in paths {
            if !path.starts_with(&self.root) {
                continue;
            }
            let mut c = if self.files.is_dir(path) {
                Some(path.as_path())
            } else {
                path.parent()
            };
            while let Some(dir) = c {
                if dir == self.root || !dir.starts_with(&self.root) {
                    break;
                }
                if self.files.is_file(&dir.join("winter-ext.toml")) {
                    if !roots.iter().any(|p: &PathBuf| p == dir) {
                        roots.push(dir.to_path_buf());
                    }
                    break;
                }
                c = dir.parent();
            }
        }
        let mut rules = Vec::new();
        for root in roots {
            let file = root.join("winter-ext.toml");
            let table = match config_file::read(self.files, &file) {
                Ok(t) => t,
                Err(e) => {
                    diags.push(self.diag(
                        CheckStatus::Fail,
                        format!("cannot read winter-ext.toml — {}", read_cause(&e)),
                        self.rel(&file),
                        REPO_FIX,
                    ));
                    continue;
                }
            };
            let file = self.rel(&file);
            let Some(ignore) = self.ignore_table(&table, false, &file, diags) else {
                continue;
            };
            let repo = table
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    root.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
            for (check, glob) in self.rule_globs(ignore, "lint.ignore", &file, REPO_FIX, diags) {
                rules.push(IgnoreRule {
                    repo: repo.clone(),
                    root: root.clone(),
                    glob,
                    check,
                    origin: None,
                });
            }
        }
        rules
    }

    fn ignore_table<'a>(
        &self,
        table: &'a Table,
        workspace: bool,
        file: &str,
        diags: &mut Vec<LintFinding>,
    ) -> Option<&'a Table> {
        let lint = table.get("lint")?.as_table()?;
        let fix = if workspace { WS_FIX } else { REPO_FIX };
        self.unknown_keys(lint, "lint", &["ignore", "scripts"], file, fix, diags);
        let value = lint.get("ignore")?;
        let Some(ignore) = value.as_table() else {
            diags.push(self.diag(
                CheckStatus::Warn,
                "`lint.ignore` must be a table".into(),
                file.into(),
                fix,
            ));
            return None;
        };
        let keys: &[&str] = if workspace {
            &["checks", "paths", "repo", "repos"]
        } else {
            &["checks", "paths"]
        };
        self.unknown_keys(ignore, "lint.ignore", keys, file, fix, diags);
        Some(ignore)
    }

    fn unknown_keys(
        &self,
        table: &Table,
        prefix: &str,
        keys: &[&str],
        file: &str,
        fix: &str,
        diags: &mut Vec<LintFinding>,
    ) {
        let mut unknown: Vec<_> = table
            .keys()
            .filter(|k| !keys.contains(&k.as_str()))
            .collect();
        unknown.sort();
        let expected = keys
            .iter()
            .map(|k| format!("`{k}`"))
            .collect::<Vec<_>>()
            .join(", ");
        for key in unknown {
            diags.push(self.diag(
                CheckStatus::Warn,
                format!("unknown key `{prefix}.{key}` — expected one of {expected}"),
                file.into(),
                fix,
            ));
        }
    }

    fn globs(
        &self,
        value: Option<&Value>,
        key: &str,
        noun: &str,
        file: &str,
        fix: &str,
        diags: &mut Vec<LintFinding>,
    ) -> Vec<String> {
        let Some(value) = value else {
            return Vec::new();
        };
        let mut result = Vec::new();
        match value {
            Value::String(s) if !s.is_empty() => result.push(s.clone()),
            Value::String(_) => diags.push(self.diag(
                CheckStatus::Warn,
                format!("`{key}` contains an empty {noun}"),
                file.into(),
                fix,
            )),
            Value::Array(values) => {
                for value in values {
                    if let Some(s) = value.as_str().filter(|s| !s.is_empty()) {
                        result.push(s.to_owned());
                    } else {
                        diags.push(self.diag(
                            CheckStatus::Warn,
                            format!(
                                "`{key}` contains a non-{noun} entry {}",
                                config_model::config_value(value)
                            ),
                            file.into(),
                            fix,
                        ));
                    }
                }
            }
            _ => diags.push(self.diag(
                CheckStatus::Warn,
                format!("`{key}` must be a {noun} or a list of {noun}s"),
                file.into(),
                fix,
            )),
        }
        result
    }

    fn rule_globs(
        &self,
        table: &Table,
        prefix: &str,
        file: &str,
        fix: &str,
        diags: &mut Vec<LintFinding>,
    ) -> Vec<(Option<String>, String)> {
        let mut result: Vec<_> = self
            .globs(
                table.get("paths"),
                &format!("{prefix}.paths"),
                "glob",
                file,
                fix,
                diags,
            )
            .into_iter()
            .map(|g| (None, g))
            .collect();
        if let Some(value) = table.get("checks") {
            if let Some(checks) = value.as_table() {
                let mut names: Vec<_> = checks.keys().collect();
                names.sort();
                for name in names {
                    result.extend(
                        self.globs(
                            checks.get(name),
                            &format!("{prefix}.checks.{name}"),
                            "glob",
                            file,
                            fix,
                            diags,
                        )
                        .into_iter()
                        .map(|g| (Some(name.clone()), g)),
                    );
                }
            } else {
                diags.push(self.diag(
                    CheckStatus::Warn,
                    format!("`{prefix}.checks` must be a table of check names"),
                    file.into(),
                    fix,
                ));
            }
        }
        result
    }

    fn workspace_rules(&self, paths: &[PathBuf], diags: &mut Vec<LintFinding>) -> Vec<IgnoreRule> {
        let file = CONFIG_FILE;
        let mut tables = Vec::new();
        for name in [file, LOCAL_CONFIG_FILE] {
            match config_file::read(self.files, &self.root.join(name)) {
                Ok(t) => tables.push(t),
                Err(e) => {
                    diags.push(self.diag(
                        CheckStatus::Fail,
                        format!("cannot read {name} — {}", read_cause(&e)),
                        file.into(),
                        WS_FIX,
                    ));
                    return Vec::new();
                }
            }
        }
        let table = match config_merge::merge(tables.remove(0), tables.remove(0)) {
            Ok(table) => table,
            Err(error) => {
                diags.push(self.diag(
                    CheckStatus::Fail,
                    format!("cannot read {file} — {error}"),
                    file.into(),
                    WS_FIX,
                ));
                return Vec::new();
            }
        };
        let Some(ignore) = self.ignore_table(&table, true, file, diags) else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        for (check, glob) in self.rule_globs(ignore, "lint.ignore", file, WS_FIX, diags) {
            rules.push(workspace_rule(
                &self.root,
                "workspace",
                "lint.ignore",
                glob,
                check,
                None,
            ));
        }
        let mut known = HashSet::new();
        if let Some(entries) = table.get("project_repository").and_then(Value::as_array) {
            for entry in entries.iter().filter_map(Value::as_table) {
                if let Some(name) = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    known.insert(name.to_owned());
                } else if let Some(url) = entry
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let name = url
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or_default();
                    known.insert(name.strip_suffix(".git").unwrap_or(name).to_owned());
                }
            }
        }
        let mut named = known.clone();
        if let Some(value) = ignore.get("repos") {
            if let Some(s) = value.as_str()
                && !s.is_empty()
            {
                named.insert(s.to_owned());
            }
            if let Some(a) = value.as_array() {
                named.extend(
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
        }
        if let Some(t) = ignore.get("repo").and_then(Value::as_table) {
            named.extend(t.keys().cloned());
        }
        let mut dirs: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for path in paths {
            if let Ok(rel) = path.strip_prefix(&self.root) {
                let mut dir = self.root.clone();
                for part in rel.components().take(2) {
                    dir.push(part);
                    let name = part.as_os_str().to_string_lossy().into_owned();
                    if named.contains(&name) && self.files.is_dir(&dir) {
                        let found = dirs.entry(name).or_default();
                        if !found.contains(&dir) {
                            found.push(dir.clone());
                        }
                        break;
                    }
                }
            }
        }
        let repos = self.globs(
            ignore.get("repos"),
            "lint.ignore.repos",
            "repo name",
            file,
            WS_FIX,
            diags,
        );
        for name in repos {
            if self.unknown_repo(&known, &name, "lint.ignore.repos", diags) {
                continue;
            }
            if let Some(found) = dirs.get(&name) {
                for dir in found {
                    rules.push(workspace_rule(
                        dir,
                        &name,
                        "lint.ignore",
                        "**".into(),
                        None,
                        Some(("repos", &name)),
                    ));
                }
            }
        }
        if let Some(value) = ignore.get("repo") {
            if let Some(repos) = value.as_table() {
                let mut names: Vec<_> = repos.keys().collect();
                names.sort();
                for name in names {
                    let prefix = format!("lint.ignore.repo.\"{name}\"");
                    let Some(entry) = repos[name].as_table() else {
                        diags.push(self.diag(
                            CheckStatus::Warn,
                            format!("`{prefix}` must be a table"),
                            file.into(),
                            WS_FIX,
                        ));
                        continue;
                    };
                    self.unknown_keys(entry, &prefix, &["checks", "paths"], file, WS_FIX, diags);
                    if self.unknown_repo(&known, name, &prefix, diags) {
                        continue;
                    }
                    let globs = self.rule_globs(entry, &prefix, file, WS_FIX, diags);
                    if let Some(found) = dirs.get(name) {
                        for (check, glob) in &globs {
                            for dir in found {
                                rules.push(workspace_rule(
                                    dir,
                                    name,
                                    &prefix,
                                    glob.clone(),
                                    check.clone(),
                                    None,
                                ));
                            }
                        }
                    }
                }
            } else {
                diags.push(self.diag(
                    CheckStatus::Warn,
                    "`lint.ignore.repo` must be a table keyed by repo name".into(),
                    file.into(),
                    WS_FIX,
                ));
            }
        }
        rules
    }

    fn unknown_repo(
        &self,
        known: &HashSet<String>,
        name: &str,
        table: &str,
        diags: &mut Vec<LintFinding>,
    ) -> bool {
        if !known.is_empty() && !known.contains(name) {
            diags.push(self.diag(
                CheckStatus::Warn,
                format!("`{table}` names `{name}`, which is not a declared project repository"),
                CONFIG_FILE.into(),
                WS_FIX,
            ));
            true
        } else {
            false
        }
    }
}

fn walk_entries(files: &dyn ReadFiles, root: &Path, found: &mut Vec<PathBuf>) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(names) = files.entries(&dir) else {
            continue;
        };
        for name in names {
            let path = dir.join(&name);
            found.push(path.clone());
            if files.is_dir(&path)
                && !PRUNE.iter().any(|pruned| name == *pruned)
                && matches!(files.read_link(&path), Ok(None))
            {
                pending.push(path);
            }
        }
    }
}

fn workspace_rule(
    root: &Path,
    repo: &str,
    table: &str,
    glob: String,
    check: Option<String>,
    explicit: Option<(&str, &str)>,
) -> IgnoreRule {
    let (key, spelled) = explicit
        .map(|(k, s)| (k.to_owned(), s.to_owned()))
        .unwrap_or_else(|| {
            (
                check.clone().unwrap_or_else(|| "paths".into()),
                glob.clone(),
            )
        });
    let table = if check.is_some() {
        format!("{table}.checks")
    } else {
        table.to_owned()
    };
    IgnoreRule {
        repo: repo.into(),
        root: root.to_path_buf(),
        glob,
        check,
        origin: Some(Origin {
            table,
            key,
            spelled,
        }),
    }
}

fn relative(path: &Path) -> String {
    if path.is_absolute() {
        return path.to_string_lossy().into_owned();
    }
    let text = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if text.is_empty() { ".".into() } else { text }
}

fn read_cause(error: &ConfigError) -> String {
    match error {
        ConfigError::FileRead { cause, .. } => cause.to_string(),
        other => other.to_string(),
    }
}

/// A compiled `[lint.ignore]` path pattern.
#[derive(Debug)]
pub struct PathGlob(Regex);

/// Why a pattern does not compile.
#[derive(Debug, thiserror::Error)]
pub enum GlobError {
    #[error("bad character range {low}-{high}")]
    Range { low: char, high: char },
    #[error("{0}")]
    Engine(String),
}

/// Compiles a pattern into a matcher, or answers why it cannot.
pub fn compile(pattern: &str) -> Result<PathGlob, GlobError> {
    let segments: Vec<&str> = pattern.split('/').collect();
    let only = segments.len() == 1;
    let mut parts = String::new();
    for (k, segment) in segments.iter().enumerate() {
        if *segment == "**" {
            parts.push_str(match (k, only) {
                (0, true) => ".*",
                (0, false) => "(?:.*/)?",
                _ => "(?:/.*)?",
            });
            continue;
        }
        if k > 0 && !(k == 1 && segments[0] == "**") {
            parts.push('/');
        }
        translate_segment(segment, &mut parts)?;
    }
    let text = format!("\\A(?s:{parts})\\z");
    RegexBuilder::new(&text)
        .delegate_size_limit(usize::MAX)
        .build()
        .map(PathGlob)
        .map_err(|error| GlobError::Engine(error.to_string()))
}

impl PathGlob {
    /// Whether the pattern matches the path within its repository; an engine error is no match.
    pub fn matches(&self, relative: &str) -> bool {
        self.0.is_match(relative).unwrap_or(false)
    }
}

fn literal(out: &mut String, c: char) {
    let _ = write!(out, "\\x{{{:x}}}", c as u32);
}

fn translate_segment(segment: &str, out: &mut String) -> Result<(), GlobError> {
    let chars: Vec<char> = segment.chars().collect();
    let mut b = 0;
    while b < chars.len() {
        match chars[b] {
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '[' => {
                if let Some((end, class)) = class_at(&chars, b)? {
                    out.push_str(&class);
                    b = end + 1;
                    continue;
                }
                literal(out, '[');
            }
            c => literal(out, c),
        }
        b += 1;
    }
    Ok(())
}

/// The class opened at `b`, with the index of its closing `]`; `None` when it never closes.
fn class_at(chars: &[char], b: usize) -> Result<Option<(usize, String)>, GlobError> {
    let mut i = b + 1;
    if chars.get(i) == Some(&'!') {
        i += 1;
    }
    if chars.get(i) == Some(&']') {
        i += 1;
    }
    let Some(offset) = chars
        .get(i..)
        .and_then(|rest| rest.iter().position(|&c| c == ']'))
    else {
        return Ok(None);
    };
    let end = i + offset;
    let mut body = &chars[b + 1..end];
    let negated = body.first() == Some(&'!');
    if negated {
        body = &body[1..];
    }
    let mut class = String::from("[");
    if negated {
        class.push('^');
    }
    let mut j = 0;
    while j < body.len() {
        let x = body[j];
        match (body.get(j + 1), body.get(j + 2)) {
            (Some('-'), Some(&y)) => {
                if y < x {
                    return Err(GlobError::Range { low: x, high: y });
                }
                literal(&mut class, x);
                class.push('-');
                literal(&mut class, y);
                j += 3;
            }
            (Some('-'), None) => {
                literal(&mut class, x);
                literal(&mut class, '-');
                j += 2;
            }
            _ => {
                literal(&mut class, x);
                j += 1;
            }
        }
    }
    class.push(']');
    Ok(Some((end, class)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_walk_uses_bounded_stack() {
        struct DeepTree;
        impl ReadFiles for DeepTree {
            fn read(&self, _: &Path) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn is_file(&self, _: &Path) -> bool {
                false
            }
            fn exists(&self, _: &Path) -> bool {
                true
            }
            fn missing(&self, _: &Path) -> bool {
                false
            }
            fn is_dir(&self, _: &Path) -> bool {
                true
            }
            fn entries(&self, path: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
                Ok(if path.components().count() < 2_000 {
                    vec!["d".into()]
                } else {
                    vec![]
                })
            }
            fn read_link(&self, _: &Path) -> std::io::Result<Option<PathBuf>> {
                Ok(None)
            }
            fn is_executable(&self, _: &Path) -> bool {
                false
            }
        }
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let mut found = Vec::new();
                walk_entries(&DeepTree, Path::new("/"), &mut found);
                assert_eq!(found.len(), 1_999);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn rule_labels_describe_the_declaration() {
        let mut rule = IgnoreRule {
            repo: "api".into(),
            root: PathBuf::from("/ws/api"),
            glob: "x/**".into(),
            check: None,
            origin: None,
        };
        assert_eq!(rule.label(), "api [lint.ignore] paths = \"x/**\"");
        rule.check = Some("file-size".into());
        assert_eq!(
            rule.label(),
            "api [lint.ignore.checks] file-size = \"x/**\""
        );
        rule.origin = Some(Origin {
            table: "lint.ignore.repo.\"api\".checks".into(),
            key: "file-size".into(),
            spelled: "x/**".into(),
        });
        assert_eq!(
            rule.label(),
            "workspace [lint.ignore.repo.\"api\".checks] file-size = \"x/**\""
        );
        rule.origin = Some(Origin {
            table: "lint.ignore".into(),
            key: "paths".into(),
            spelled: "notes/**".into(),
        });
        assert_eq!(rule.label(), "workspace [lint.ignore] paths = \"notes/**\"");
        rule.origin = Some(Origin {
            table: "lint.ignore".into(),
            key: "repos".into(),
            spelled: "vendored".into(),
        });
        assert_eq!(rule.label(), "workspace [lint.ignore] repos = \"vendored\"");
    }

    fn glob(pattern: &str) -> PathGlob {
        compile(pattern).unwrap_or_else(|error| panic!("{pattern}: {error}"))
    }

    fn check(pattern: &str, matching: &[&str], not_matching: &[&str]) {
        let g = glob(pattern);
        for m in matching {
            assert!(g.matches(m), "{pattern} should match {m}");
        }
        for m in not_matching {
            assert!(!g.matches(m), "{pattern} should not match {m}");
        }
    }

    #[test]
    fn the_glob_table_rows_hold() {
        check("results/*", &["results/a.md"], &["results/a/b.md"]);
        check("results/**", &["results", "results/a/b.md"], &["resultsx"]);
        check("**/a.md", &["a.md", "x/y/a.md"], &["xa.md"]);
        check("a/**/b", &["a/b", "a/x/y/b"], &["ab"]);
        check("a[!x]b", &["a/b", "ayb"], &["axb"]);
        assert!(matches!(
            compile("[z-a]"),
            Err(GlobError::Range {
                low: 'z',
                high: 'a'
            })
        ));
    }

    #[test]
    fn the_edge_patterns_hold() {
        check("**", &[".", "x/y"], &[]);
        check("a?c", &["abc"], &["a/c"]);
        check("a[b", &["a[b"], &["ab"]);
        check("[]a]", &["]", "a"], &["b"]);
        check("[^a]", &["^", "a"], &["b"]);
        check("[a-]", &["-", "a"], &["b"]);
        check("a.b", &["a.b"], &["axb"]);
        check("a\\b", &["a\\b"], &["ab"]);
    }

    #[test]
    fn every_short_pattern_answers_without_panicking() {
        let alphabet = [
            "[", "]", "!", "^", "-", "*", "?", "/", "\\", ".", "a", "z", "é",
        ];
        let mut patterns = vec![String::new()];
        let mut layer = vec![String::new()];
        for _ in 0..4 {
            layer = layer
                .iter()
                .flat_map(|p| alphabet.iter().map(move |c| format!("{p}{c}")))
                .collect();
            patterns.extend(layer.iter().cloned());
        }
        assert_eq!(patterns.len(), 30_941);
        for pattern in &patterns {
            match compile(pattern) {
                Ok(g) => {
                    let _ = g.matches("a/z");
                }
                Err(GlobError::Range { .. } | GlobError::Engine(_)) => {}
            }
        }
    }

    #[test]
    fn a_very_long_pattern_compiles_and_matches() {
        let g = glob(&"?".repeat(50_000));
        assert!(g.matches(&"x".repeat(50_000)));
        assert!(!g.matches(&"x".repeat(49_999)));
    }
}
