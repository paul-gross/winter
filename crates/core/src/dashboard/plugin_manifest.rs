//! The dashboard plugin declaration, decoded as data.
//!
//! A `winter-plugin.toml` is read into valid records and typed local failures. Decoding launches no program,
//! registers no key and touches no file: the caller hands over the text and, for a workspace or personal source, the
//! plugin directory's basename.

use std::collections::BTreeMap;
use std::fmt;

use toml::{Table, Value};

use super::text::safe;

/// The one declaration version this host decodes.
pub(crate) const SUPPORTED_VERSION: i64 = 1;

/// Where an action or observation applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    Workspace,
    Environment,
    Worktree,
    Standalone,
}

impl Scope {
    /// The name a declaration writes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Environment => "environment",
            Self::Worktree => "worktree",
            Self::Standalone => "standalone",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "workspace" => Self::Workspace,
            "environment" => Self::Environment,
            "worktree" => Self::Worktree,
            "standalone" => Self::Standalone,
            _ => return None,
        })
    }
}

/// How an action's program is launched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Background,
    Terminal,
}

/// A program and its arguments: non-empty, a non-empty executable, no NUL anywhere. Its values are never rendered.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Command(Vec<String>);

impl Command {
    pub(crate) fn argv(&self) -> &[String] {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn of(argv: &[&str]) -> Self {
        Self(argv.iter().map(|word| (*word).to_owned()).collect())
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Command(<{} args>)", self.0.len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Action {
    pub id: String,
    pub title: String,
    pub scopes: Vec<Scope>,
    pub key: String,
    pub command: Command,
    pub mode: Mode,
    pub requires: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub id: String,
    pub scopes: Vec<Scope>,
    pub command: Command,
}

/// The valid records of one declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Manifest {
    pub id: String,
    pub actions: Vec<Action>,
    pub observations: Vec<Observation>,
}

/// The contribution array a rejected entry was declared in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Action,
    Observation,
}

impl Kind {
    fn array(self) -> &'static str {
        match self {
            Self::Action => "actions",
            Self::Observation => "observations",
        }
    }
}

/// What is wrong with a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Problem {
    Missing,
    WrongType,
    Invalid,
    Unknown,
    Duplicate,
}

/// Which declaration part a rejection concerns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Subject {
    /// An entry, by position and, when it carries a well-formed one, its id. Never its title.
    Entry {
        kind: Kind,
        index: usize,
        id: Option<String>,
    },
    /// A contribution array this host does not know.
    Contribution,
    /// A top-level key this host does not know.
    TopLevel,
}

/// One skipped part of an otherwise usable declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rejection {
    pub subject: Subject,
    /// The offending key. Plugin-authored when `problem` is `Unknown`.
    pub key: String,
    pub problem: Problem,
}

impl Rejection {
    fn entry(kind: Kind, index: usize, id: Option<&str>, key: &str, problem: Problem) -> Self {
        Self {
            subject: Subject::Entry {
                kind,
                index,
                id: id.map(str::to_owned),
            },
            key: key.to_owned(),
            problem,
        }
    }

    /// What the author can do about it.
    pub(crate) fn remedy(&self) -> &'static str {
        match self.problem {
            Problem::Missing => "add the key",
            Problem::WrongType | Problem::Invalid => "correct the value",
            Problem::Unknown => "remove the key, or update winter to a version that supports it",
            Problem::Duplicate => "give each entry of this kind its own id",
        }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A key is plugin text and may hold a line feed, which `safe` keeps.
        let key = safe(&self.key).replace('\n', "\\n");
        match &self.subject {
            Subject::Entry { kind, index, id } => {
                write!(f, "{}[{index}]", kind.array())?;
                if let Some(id) = id {
                    write!(f, " (id {id})")?;
                }
                write!(f, ": ")?;
            }
            Subject::Contribution if self.problem == Problem::WrongType => {
                write!(
                    f,
                    "contribution `{key}` must be an array of tables: skipped"
                )?;
            }
            Subject::Contribution => write!(f, "contribution `{key}` is not supported: skipped")?,
            Subject::TopLevel => write!(f, "top-level key `{key}` is not supported: skipped")?,
        }
        if matches!(self.subject, Subject::Entry { .. }) {
            let what = match self.problem {
                Problem::Missing => "missing",
                Problem::WrongType => "wrong type for",
                Problem::Invalid => "invalid value for",
                Problem::Unknown => "unknown key",
                Problem::Duplicate => "duplicate id in",
            };
            write!(f, "{what} `{key}`, entry skipped")?;
        }
        write!(f, "; {}", self.remedy())
    }
}

/// Why a whole declaration is unusable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileFailure {
    /// Not TOML, at a one-based line.
    Syntax {
        line: usize,
    },
    VersionMissing,
    VersionWrongType,
    VersionUnsupported {
        found: i64,
    },
    IdMissing,
    IdInvalid,
    /// The directory basename differs from the declared id.
    IdMismatch,
}

/// A failed declaration: the id when it could be read, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub id: Option<String>,
    pub failure: FileFailure,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(id) = &self.id {
            write!(f, "plugin {id}: ")?;
        }
        match &self.failure {
            FileFailure::Syntax { line } => write!(f, "invalid TOML near line {line}"),
            FileFailure::VersionMissing => write!(
                f,
                "`version` is missing; supported version is {SUPPORTED_VERSION}"
            ),
            FileFailure::VersionWrongType => write!(
                f,
                "`version` must be an integer; supported version is {SUPPORTED_VERSION}"
            ),
            FileFailure::VersionUnsupported { found } => {
                write!(
                    f,
                    "version {found} is not supported; supported version is {SUPPORTED_VERSION}"
                )
            }
            FileFailure::IdMissing => write!(f, "`id` is missing"),
            FileFailure::IdInvalid => write!(f, "`id` must match [a-z][a-z0-9-]*"),
            FileFailure::IdMismatch => write!(f, "`id` must equal the plugin directory's name"),
        }
    }
}

/// The records a declaration yielded and what was skipped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub manifest: Manifest,
    pub rejections: Vec<Rejection>,
}

/// Decodes one declaration. `directory` is the basename the id must equal for a workspace or personal source, and
/// `None` for an extension source.
pub(crate) fn decode(text: &str, directory: Option<&str>) -> Result<Decoded, Failure> {
    let table: Table = text.parse().map_err(|error: toml::de::Error| Failure {
        id: None,
        failure: FileFailure::Syntax {
            line: error.span().map_or(1, |span| {
                text[..span.start.min(text.len())].matches('\n').count() + 1
            }),
        },
    })?;
    let id = match table.get("id") {
        Some(Value::String(id)) if valid_id(id) => Some(id.clone()),
        _ => None,
    };
    let fail = |failure| Failure {
        id: id.clone(),
        failure,
    };

    match table.get("version") {
        None => return Err(fail(FileFailure::VersionMissing)),
        Some(Value::Integer(SUPPORTED_VERSION)) => {}
        Some(Value::Integer(found)) => {
            return Err(fail(FileFailure::VersionUnsupported { found: *found }));
        }
        Some(_) => return Err(fail(FileFailure::VersionWrongType)),
    }
    let Some(id) = id.clone() else {
        return Err(fail(match table.get("id") {
            None => FileFailure::IdMissing,
            Some(_) => FileFailure::IdInvalid,
        }));
    };
    if directory.is_some_and(|name| name != id) {
        return Err(fail(FileFailure::IdMismatch));
    }

    let mut rejections = Vec::new();
    let mut actions = Vec::new();
    let mut observations = Vec::new();
    for (key, value) in &table {
        match key.as_str() {
            "version" | "id" => {}
            "actions" => decode_array(
                Kind::Action,
                value,
                &mut rejections,
                |index, item, rejections| {
                    if let Some(action) = decode_action(index, item, rejections) {
                        actions.push((index, action));
                    }
                },
            ),
            "observations" => decode_array(
                Kind::Observation,
                value,
                &mut rejections,
                |index, item, rejections| {
                    if let Some(observation) = decode_observation(index, item, rejections) {
                        observations.push((index, observation));
                    }
                },
            ),
            _ => rejections.push(Rejection {
                subject: if matches!(value, Value::Array(_)) {
                    Subject::Contribution
                } else {
                    Subject::TopLevel
                },
                key: key.clone(),
                problem: Problem::Unknown,
            }),
        }
    }

    let actions = disable_duplicates(Kind::Action, actions, |a| &a.id, &mut rejections);
    let observations =
        disable_duplicates(Kind::Observation, observations, |o| &o.id, &mut rejections);
    Ok(Decoded {
        manifest: Manifest {
            id,
            actions,
            observations,
        },
        rejections,
    })
}

fn decode_array(
    kind: Kind,
    value: &Value,
    rejections: &mut Vec<Rejection>,
    mut each: impl FnMut(usize, &Table, &mut Vec<Rejection>),
) {
    let Value::Array(items) = value else {
        rejections.push(Rejection {
            subject: Subject::Contribution,
            key: kind.array().to_owned(),
            problem: Problem::WrongType,
        });
        return;
    };
    for (index, item) in items.iter().enumerate() {
        match item {
            Value::Table(table) => each(index, table, rejections),
            _ => rejections.push(Rejection::entry(
                kind,
                index,
                None,
                kind.array(),
                Problem::WrongType,
            )),
        }
    }
}

const ACTION_KEYS: [&str; 7] = [
    "id", "title", "scopes", "key", "command", "mode", "requires",
];
const OBSERVATION_KEYS: [&str; 3] = ["id", "scopes", "command"];

fn decode_action(index: usize, item: &Table, rejections: &mut Vec<Rejection>) -> Option<Action> {
    let kind = Kind::Action;
    let id = entry_id(item);
    let reject = |key: &str, problem| Rejection::entry(kind, index, id.as_deref(), key, problem);
    let fail = |rejections: &mut Vec<Rejection>, key: &str, problem| {
        rejections.push(reject(key, problem));
        None
    };

    if let Some(unknown) = item.keys().find(|key| !ACTION_KEYS.contains(&key.as_str())) {
        return fail(rejections, unknown, Problem::Unknown);
    }
    let id = match required_id(item) {
        Ok(id) => id,
        Err(problem) => return fail(rejections, "id", problem),
    };
    let title = match item.get("title") {
        None => return fail(rejections, "title", Problem::Missing),
        Some(Value::String(title))
            if !title.trim().is_empty() && !title.chars().any(char::is_control) =>
        {
            title.clone()
        }
        Some(Value::String(_)) => return fail(rejections, "title", Problem::Invalid),
        Some(_) => return fail(rejections, "title", Problem::WrongType),
    };
    let scopes = match scopes(
        item,
        &[
            Scope::Workspace,
            Scope::Environment,
            Scope::Worktree,
            Scope::Standalone,
        ],
    ) {
        Ok(scopes) => scopes,
        Err(problem) => return fail(rejections, "scopes", problem),
    };
    let key = match item.get("key") {
        None => return fail(rejections, "key", Problem::Missing),
        Some(Value::String(key)) if !key.trim().is_empty() => key.clone(),
        Some(Value::String(_)) => return fail(rejections, "key", Problem::Invalid),
        Some(_) => return fail(rejections, "key", Problem::WrongType),
    };
    let command = match command(item) {
        Ok(command) => command,
        Err(problem) => return fail(rejections, "command", problem),
    };
    let mode = match item.get("mode") {
        None => return fail(rejections, "mode", Problem::Missing),
        Some(Value::String(mode)) if mode == "background" => Mode::Background,
        Some(Value::String(mode)) if mode == "terminal" => Mode::Terminal,
        Some(Value::String(_)) => return fail(rejections, "mode", Problem::Invalid),
        Some(_) => return fail(rejections, "mode", Problem::WrongType),
    };
    let requires = match item.get("requires") {
        None => None,
        Some(Value::String(observer)) if valid_id(observer) => Some(observer.clone()),
        Some(Value::String(_)) => return fail(rejections, "requires", Problem::Invalid),
        Some(_) => return fail(rejections, "requires", Problem::WrongType),
    };
    Some(Action {
        id,
        title,
        scopes,
        key,
        command,
        mode,
        requires,
    })
}

fn decode_observation(
    index: usize,
    item: &Table,
    rejections: &mut Vec<Rejection>,
) -> Option<Observation> {
    let kind = Kind::Observation;
    let id = entry_id(item);
    let fail = |rejections: &mut Vec<Rejection>, key: &str, problem| {
        rejections.push(Rejection::entry(kind, index, id.as_deref(), key, problem));
        None
    };

    if let Some(unknown) = item
        .keys()
        .find(|key| !OBSERVATION_KEYS.contains(&key.as_str()))
    {
        return fail(rejections, unknown, Problem::Unknown);
    }
    let id = match required_id(item) {
        Ok(id) => id,
        Err(problem) => return fail(rejections, "id", problem),
    };
    let scopes = match scopes(item, &[Scope::Environment, Scope::Worktree]) {
        Ok(scopes) => scopes,
        Err(problem) => return fail(rejections, "scopes", problem),
    };
    let command = match command(item) {
        Ok(command) => command,
        Err(problem) => return fail(rejections, "command", problem),
    };
    Some(Observation {
        id,
        scopes,
        command,
    })
}

pub(crate) fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The id to name an entry by, only when it is well formed.
fn entry_id(item: &Table) -> Option<String> {
    match item.get("id") {
        Some(Value::String(id)) if valid_id(id) => Some(id.clone()),
        _ => None,
    }
}

fn required_id(item: &Table) -> Result<String, Problem> {
    match item.get("id") {
        None => Err(Problem::Missing),
        Some(Value::String(id)) if valid_id(id) => Ok(id.clone()),
        Some(Value::String(_)) => Err(Problem::Invalid),
        Some(_) => Err(Problem::WrongType),
    }
}

fn scopes(item: &Table, allowed: &[Scope]) -> Result<Vec<Scope>, Problem> {
    let items = match item.get("scopes") {
        None => return Err(Problem::Missing),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(Problem::WrongType),
    };
    let mut scopes = Vec::new();
    for entry in items {
        let Value::String(name) = entry else {
            return Err(Problem::WrongType);
        };
        let scope = Scope::parse(name)
            .filter(|scope| allowed.contains(scope))
            .ok_or(Problem::Invalid)?;
        if scopes.contains(&scope) {
            return Err(Problem::Invalid);
        }
        scopes.push(scope);
    }
    if scopes.is_empty() {
        Err(Problem::Invalid)
    } else {
        Ok(scopes)
    }
}

fn command(item: &Table) -> Result<Command, Problem> {
    let items = match item.get("command") {
        None => return Err(Problem::Missing),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(Problem::WrongType),
    };
    let mut argv = Vec::with_capacity(items.len());
    for entry in items {
        let Value::String(arg) = entry else {
            return Err(Problem::WrongType);
        };
        if arg.contains('\0') {
            return Err(Problem::Invalid);
        }
        argv.push(arg.clone());
    }
    match argv.first() {
        Some(executable) if !executable.is_empty() => Ok(Command(argv)),
        _ => Err(Problem::Invalid),
    }
}

/// Drops every entry whose id another entry of the same kind shares, reporting each.
fn disable_duplicates<T>(
    kind: Kind,
    entries: Vec<(usize, T)>,
    id: impl Fn(&T) -> &str,
    rejections: &mut Vec<Rejection>,
) -> Vec<T> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (_, entry) in &entries {
        *counts.entry(id(entry).to_owned()).or_default() += 1;
    }
    let mut kept = Vec::new();
    for (index, entry) in entries {
        if counts[id(&entry)] > 1 {
            rejections.push(Rejection::entry(
                kind,
                index,
                Some(id(&entry)),
                "id",
                Problem::Duplicate,
            ));
        } else {
            kept.push(entry);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEOVIM: &str = r#"
version = 1
id = "nvim"

[[actions]]
id = "open"
title = "Open in Neovim"
scopes = ["worktree", "standalone"]
key = "o"
command = ["python3", "nvim.py", "open"]
mode = "background"
"#;

    fn action(extra: &str) -> String {
        format!(
            "version = 1\nid = \"p\"\n[[actions]]\nid = \"a\"\ntitle = \"A\"\nscopes = [\"workspace\"]\nkey = \"a\"\n\
             command = [\"x\"]\nmode = \"background\"\n{extra}"
        )
    }

    fn rejected(text: &str) -> Vec<Rejection> {
        decode(text, Some("p"))
            .expect("the file decodes")
            .rejections
    }

    #[test]
    fn the_neovim_example_decodes() {
        let decoded = decode(NEOVIM, Some("nvim")).expect("decodes");
        assert!(decoded.rejections.is_empty());
        let [open] = decoded.manifest.actions.as_slice() else {
            panic!("one action")
        };
        assert_eq!(open.id, "open");
        assert_eq!(open.title, "Open in Neovim");
        assert_eq!(open.scopes, [Scope::Worktree, Scope::Standalone]);
        assert_eq!(open.mode, Mode::Background);
        assert_eq!(open.command.argv(), ["python3", "nvim.py", "open"]);
        assert_eq!(open.requires, None);
    }

    #[test]
    fn an_invalid_version_rejects_the_file_naming_the_supported_one() {
        let failure = decode("version = 2\nid = \"nvim\"\n", None).unwrap_err();
        assert_eq!(failure.id.as_deref(), Some("nvim"));
        assert_eq!(
            failure.failure,
            FileFailure::VersionUnsupported { found: 2 }
        );
        assert!(failure.to_string().contains("supported version is 1"));
        assert_eq!(
            decode("version = \"1\"\nid = \"n\"\n", None)
                .unwrap_err()
                .failure,
            FileFailure::VersionWrongType
        );
        assert_eq!(
            decode("id = \"n\"\n", None).unwrap_err().failure,
            FileFailure::VersionMissing
        );
    }

    #[test]
    fn identity_and_syntax_failures_reject_the_file() {
        assert_eq!(
            decode("version = 1\nid = \"Nvim\"\n", None)
                .unwrap_err()
                .failure,
            FileFailure::IdInvalid
        );
        assert_eq!(
            decode("version = 1\n", None).unwrap_err().failure,
            FileFailure::IdMissing
        );
        assert_eq!(
            decode("version = 1\nid = \"nvim\"\n", Some("vim"))
                .unwrap_err()
                .failure,
            FileFailure::IdMismatch
        );
        assert_eq!(
            decode("version = 1\nid = \n", None).unwrap_err().failure,
            FileFailure::Syntax { line: 2 }
        );
    }

    #[test]
    fn an_empty_executable_skips_the_entry_without_echoing_the_command() {
        let text = action("").replace("command = [\"x\"]", "command = [\"\", \"secret-token\"]");
        let decoded = decode(&text, Some("p")).unwrap();
        assert!(decoded.manifest.actions.is_empty());
        let [rejection] = decoded.rejections.as_slice() else {
            panic!("one rejection")
        };
        assert_eq!(
            (rejection.key.as_str(), &rejection.problem),
            ("command", &Problem::Invalid)
        );
        assert!(!rejection.to_string().contains("secret-token"));
        for bad in ["[]", "[\"a\\u0000b\"]", "\"x\""] {
            let text = action("").replace("command = [\"x\"]", &format!("command = {bad}"));
            assert!(
                decode(&text, Some("p"))
                    .unwrap()
                    .manifest
                    .actions
                    .is_empty(),
                "{bad}"
            );
        }
    }

    #[test]
    fn duplicate_ids_disable_every_duplicate_and_spare_the_rest() {
        let text = format!(
            "{}{}",
            action(""),
            "[[actions]]\nid = \"a\"\ntitle = \"B\"\nscopes = [\"workspace\"]\nkey = \"b\"\ncommand = [\"y\"]\nmode = \"terminal\"\n[[actions]]\nid = \"c\"\ntitle = \"C\"\nscopes = [\"workspace\"]\nkey = \"c\"\ncommand = [\"z\"]\nmode = \"terminal\"\n"
        );
        let decoded = decode(&text, Some("p")).unwrap();
        let ids: Vec<_> = decoded
            .manifest
            .actions
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, ["c"]);
        assert_eq!(decoded.rejections.len(), 2);
        assert!(
            decoded
                .rejections
                .iter()
                .all(|r| r.problem == Problem::Duplicate)
        );
    }

    #[test]
    fn errors_identify_the_entry_by_id_or_position_never_by_title() {
        let text = action("")
            .replace("id = \"a\"", "id = \"BAD\"")
            .replace("title = \"A\"", "title = \"Owner-Claim\"");
        let [rejection] = rejected(&text).try_into().unwrap();
        assert_eq!(
            rejection.subject,
            Subject::Entry {
                kind: Kind::Action,
                index: 0,
                id: None
            }
        );
        assert!(!rejection.to_string().contains("Owner-Claim"));
        let text = action("").replace("scopes = [\"workspace\"]", "scopes = []");
        let [rejection] = rejected(&text).try_into().unwrap();
        assert_eq!(
            rejection.subject,
            Subject::Entry {
                kind: Kind::Action,
                index: 0,
                id: Some("a".into())
            }
        );
    }

    #[test]
    fn entry_rules_skip_only_the_malformed_entry() {
        for (from, to) in [
            ("title = \"A\"", "title = \"  \""),
            ("title = \"A\"", "title = \"a\\nb\""),
            (
                "scopes = [\"workspace\"]",
                "scopes = [\"workspace\", \"workspace\"]",
            ),
            ("scopes = [\"workspace\"]", "scopes = [\"galaxy\"]"),
            ("mode = \"background\"", "mode = \"daemon\""),
            ("key = \"a\"", "key = 3"),
        ] {
            let decoded = decode(&action("").replace(from, to), Some("p")).unwrap();
            assert!(decoded.manifest.actions.is_empty(), "{to}");
            assert_eq!(decoded.rejections.len(), 1, "{to}");
        }
        let missing = action("").replace("mode = \"background\"\n", "");
        assert_eq!(rejected(&missing)[0].problem, Problem::Missing);
    }

    #[test]
    fn a_mixed_manifest_keeps_the_independent_action_and_never_promotes_a_dependent_one() {
        let text = format!(
            "{}{}",
            action(""),
            "[[actions]]\nid = \"dep\"\ntitle = \"D\"\nscopes = [\"worktree\"]\nkey = \"d\"\ncommand = [\"d\"]\nmode = \"background\"\nrequires = \"mr\"\n\
             [[actions]]\nid = \"newer\"\ntitle = \"N\"\nscopes = [\"worktree\"]\nkey = \"n\"\ncommand = [\"n\"]\nmode = \"background\"\nrequires = \"mr\"\nrequires-when = \"later\"\n\
             [[actions]]\nid = \"odd\"\ntitle = \"O\"\nscopes = [\"worktree\"]\nkey = \"o\"\ncommand = [\"o\"]\nmode = \"background\"\nrequires = 7\n"
        );
        let decoded = decode(&text, Some("p")).unwrap();
        let readiness: Vec<_> = decoded
            .manifest
            .actions
            .iter()
            .map(|a| (a.id.as_str(), a.requires.as_deref()))
            .collect();
        assert_eq!(readiness, [("a", None), ("dep", Some("mr"))]);
        let problems: Vec<_> = decoded
            .rejections
            .iter()
            .map(|r| (r.key.as_str(), r.problem.clone()))
            .collect();
        assert_eq!(
            problems,
            [
                ("requires-when", Problem::Unknown),
                ("requires", Problem::WrongType)
            ]
        );
    }

    #[test]
    fn unsupported_kinds_and_keys_are_named_and_skipped() {
        let text = format!("unexpected = 1\n{}[[badges]]\nid = \"x\"\n", action(""));
        let decoded = decode(&text, Some("p")).unwrap();
        assert_eq!(decoded.manifest.actions.len(), 1);
        let subjects: Vec<_> = decoded
            .rejections
            .iter()
            .map(|r| (&r.subject, r.key.as_str()))
            .collect();
        assert!(subjects.contains(&(&Subject::Contribution, "badges")));
        assert!(subjects.contains(&(&Subject::TopLevel, "unexpected")));
    }

    #[test]
    fn observations_decode_with_their_narrower_scopes() {
        let text = "version = 1\nid = \"p\"\n[[observations]]\nid = \"mr\"\nscopes = [\"worktree\"]\ncommand = [\"o\"]\n\
                    [[observations]]\nid = \"bad\"\nscopes = [\"standalone\"]\ncommand = [\"o\"]\n";
        let decoded = decode(text, Some("p")).unwrap();
        assert_eq!(decoded.manifest.observations.len(), 1);
        assert_eq!(decoded.manifest.observations[0].scopes, [Scope::Worktree]);
        assert_eq!(decoded.rejections.len(), 1);
    }

    #[test]
    fn a_known_array_of_the_wrong_type_is_not_called_unsupported() {
        let text = format!("actions = 3\n{}", "version = 1\nid = \"p\"\n").replacen(
            "version = 1\nid = \"p\"\n",
            "",
            1,
        );
        let text = format!("version = 1\nid = \"p\"\n{text}");
        let [rejection] = rejected(&text).try_into().unwrap();
        let shown = rejection.to_string();
        assert!(shown.contains("must be an array of tables"), "{shown}");
        assert!(!shown.contains("not supported"), "{shown}");
    }

    #[test]
    fn a_line_feed_in_an_unknown_key_is_escaped_when_reported() {
        let text = action("").replace(
            "mode = \"background\"",
            "mode = \"background\"\n\"a\\nb\" = 1",
        );
        let [rejection] = rejected(&text).try_into().unwrap();
        assert!(!rejection.to_string().contains('\n'));
    }

    #[test]
    fn unknown_key_names_are_escaped_when_reported() {
        let text = action("").replace(
            "mode = \"background\"",
            "mode = \"background\"\n\"a\\u001bb\" = 1",
        );
        let [rejection] = rejected(&text).try_into().unwrap();
        assert!(!rejection.to_string().contains('\u{1b}'));
    }

    #[test]
    fn the_dashboard_topic_example_declares_the_actions_it_describes() {
        let decoded = decode(
            crate::topics::dashboard_plugin_example("toml"),
            Some("nvim"),
        )
        .unwrap();
        assert!(decoded.rejections.is_empty(), "{:?}", decoded.rejections);
        let actions: Vec<_> = decoded
            .manifest
            .actions
            .iter()
            .map(|action| {
                (
                    action.id.as_str(),
                    action.key.as_str(),
                    action.scopes.as_slice(),
                    action.mode,
                )
            })
            .collect();
        let background = Mode::Background;
        let open = [Scope::Worktree, Scope::Standalone];
        let diff = [Scope::Worktree];
        assert_eq!(
            actions,
            [
                ("open", "o", open.as_slice(), background),
                ("diff-env", "D", diff.as_slice(), background),
            ]
        );
    }

    #[test]
    fn the_dashboard_topic_gitlab_example_is_a_valid_linked_plugin() {
        let topic = crate::topics::find("dashboard").unwrap().text;
        let example = topic
            .split("### A GitLab-style observer and action")
            .nth(1)
            .unwrap();
        let declaration = example
            .split("```toml\n")
            .nth(1)
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        let decoded = decode(declaration, Some("gitlab")).unwrap();
        assert!(decoded.rejections.is_empty(), "{:?}", decoded.rejections);
        assert_eq!(decoded.manifest.observations.len(), 1);
        assert_eq!(decoded.manifest.actions.len(), 1);
        assert_eq!(decoded.manifest.observations[0].id, "mr");
        assert_eq!(decoded.manifest.actions[0].requires.as_deref(), Some("mr"));
        let reply = example
            .split("```json\n")
            .nth(1)
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(reply).unwrap();
        assert_eq!(
            reply["items"][1]["target"]["url"],
            "https://gitlab.example/team/api/-/merge_requests/482"
        );
    }
}
