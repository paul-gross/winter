//! Read-only validation of the shared Platform format documented in `changes/README.md`.

use moult::VerbForm;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use semver::Version;
use sentencex::languages::{English, Language};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

const NOTES: &str = "changes";
const README: &str = "README.md";
const UNRELEASED: &str = "unreleased";
const CHANGELOG: &str = "CHANGELOG.md";
const ID_LIMIT: usize = 60;
const KINDS: [&str; 6] = [
    "added",
    "changed",
    "deprecated",
    "removed",
    "fixed",
    "security",
];
const UPGRADE: &str = "Upgrade";

pub(super) fn check(root: &Path, err: &mut dyn Write) -> u8 {
    let mut report = Report::default();
    match fs::symlink_metadata(root.join(NOTES)) {
        Err(e) => report.add(NOTES, format!("cannot read the directory: {e}")),
        Ok(m) if !m.is_dir() => report.add(NOTES, "not a directory"),
        Ok(_) => walk(root, &mut report),
    }
    for failure in &report.0 {
        let _ = writeln!(err, "{failure}");
    }
    u8::from(!report.0.is_empty())
}

#[derive(Default)]
struct Report(Vec<String>);

impl Report {
    fn add(&mut self, path: &str, rule: impl std::fmt::Display) {
        let message = format!("notes: {path}: {rule}");
        self.0
            .push(message.replace('\n', "\\n").replace('\r', "\\r"));
    }
}

/// An entry of a directory, never following a symlink.
struct Entry {
    name: String,
    path: String,
    kind: fs::FileType,
}

// Sorted by name, so failures are reported in a stable order.
fn entries(root: &Path, dir: &str, report: &mut Report) -> Vec<Entry> {
    let mut found = Vec::new();
    let read = fs::read_dir(root.join(dir)).and_then(|entries| {
        for entry in entries {
            let entry = entry?;
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(name) => {
                    report.add(&format!("{dir}/{name:?}"), "expected a UTF-8 file name");
                    continue;
                }
            };
            found.push(Entry {
                path: format!("{dir}/{name}"),
                kind: entry.file_type()?,
                name,
            });
        }
        Ok(())
    });
    if let Err(e) = read {
        report.add(dir, format!("cannot read the directory: {e}"));
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

fn walk(root: &Path, report: &mut Report) {
    let mut ids = BTreeMap::new();
    let mut released = Vec::new();
    for entry in entries(root, NOTES, report) {
        if entry.kind.is_dir() && (entry.name == UNRELEASED || is_stable_version(&entry.name)) {
            let notes = entries(root, &entry.path, report);
            if entry.name == UNRELEASED && notes.is_empty() {
                report.add(&entry.path, "remove the empty unreleased directory");
            }
            for note in notes {
                check_file(root, &note, &mut ids, report);
            }
            if entry.name != UNRELEASED {
                released.push(entry);
            }
        } else if entry.kind.is_dir() {
            outside(root, &entry.path, report);
        } else if !(entry.kind.is_file() && entry.name == README) {
            report.add(&entry.path, OUTSIDE);
        }
    }
    check_sections(root, &released, report);
}

const OUTSIDE: &str =
    "only README.md, unreleased/<id>.md and <X.Y.Z>/<id>.md belong under changes/";

// Names every file of a directory that holds no notes.
fn outside(root: &Path, dir: &str, report: &mut Report) {
    let misplaced = entries(root, dir, report);
    if misplaced.is_empty() {
        report.add(dir, OUTSIDE);
    }
    for entry in misplaced {
        if entry.kind.is_dir() {
            outside(root, &entry.path, report);
        } else {
            report.add(&entry.path, OUTSIDE);
        }
    }
}

fn check_file(root: &Path, file: &Entry, ids: &mut BTreeMap<String, String>, report: &mut Report) {
    if file.kind.is_dir() {
        return outside(root, &file.path, report);
    }
    let Some(id) = file
        .name
        .strip_suffix(".md")
        .filter(|_| file.kind.is_file())
    else {
        return report.add(&file.path, OUTSIDE);
    };
    if !is_id(id) {
        report.add(&file.path, "id must match ^[a-z0-9]+(-[a-z0-9]+)*$");
    }
    if id.len() > ID_LIMIT {
        report.add(
            &file.path,
            format!("id is longer than {ID_LIMIT} characters"),
        );
    }
    if let Some(first) = ids.get(id) {
        report.add(&file.path, format!("id repeats {first}"));
    } else {
        ids.insert(id.to_owned(), file.path.clone());
    }
    match fs::read_to_string(root.join(&file.path)) {
        Ok(text) => {
            let release = Path::new(&file.path)
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| Version::parse(name.to_str()?).ok());
            for rule in note_rules(&text, release.as_ref()) {
                report.add(&file.path, rule);
            }
        }
        Err(e) => report.add(&file.path, format!("cannot read the note: {e}")),
    }
}

fn is_id(id: &str) -> bool {
    id.split('-').all(|word| {
        !word.is_empty()
            && word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

// A release version without a prerelease part, which the grammar introduces with `-`.
fn is_stable_version(name: &str) -> bool {
    Version::parse(name).is_ok_and(|v| v.pre.is_empty() && v.build.is_empty())
}

#[derive(Default)]
struct Frontmatter<'a> {
    kind: Option<&'a str>,
    breaking: Option<&'a str>,
}

/// Splits a note into its frontmatter lines and its body.
fn split(text: &str) -> Option<(Vec<&str>, &str)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let mut offset = first.len();
    let mut fields = Vec::new();
    for line in lines {
        offset += line.len();
        if line.trim_end() == "---" {
            return Some((fields, &text[offset..]));
        }
        fields.push(line.trim_end());
    }
    None
}

// The two scalar fields of a note, one `name: value` per line with optional `#` comments.
fn frontmatter<'a>(lines: &[&'a str], rules: &mut Vec<String>) -> Frontmatter<'a> {
    let mut fields = Frontmatter::default();
    for line in lines {
        if line.is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let content = line.split_once(" #").map_or(*line, |(c, _)| c).trim_end();
        let Some((name, value)) = content.split_once(':').filter(|(name, value)| {
            !name.starts_with(char::is_whitespace)
                && (value.is_empty() || value.starts_with(char::is_whitespace))
        }) else {
            rules.push(format!("invalid frontmatter line `{line}`"));
            continue;
        };
        let slot = match name {
            "kind" => &mut fields.kind,
            "breaking" => &mut fields.breaking,
            _ => {
                rules.push(format!("unknown frontmatter field `{name}`"));
                continue;
            }
        };
        if slot.replace(value.trim()).is_some() {
            rules.push(format!("repeated frontmatter field `{name}`"));
        }
    }
    fields
}

/// Every rule the text of one note breaks.
fn note_rules(text: &str, release: Option<&Version>) -> Vec<String> {
    let Some((lines, body)) = split(text) else {
        return vec!["missing frontmatter between `---` lines".into()];
    };
    let mut rules = Vec::new();
    let fields = frontmatter(&lines, &mut rules);
    let kind = fields.kind.filter(|k| !k.is_empty());
    match kind {
        None => rules.push("missing `kind`".into()),
        Some(k) if !KINDS.contains(&k) => {
            rules.push(format!("`kind` must be one of {}", KINDS.join(", ")));
        }
        Some(_) => (),
    }
    let breaking = match fields.breaking {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            rules.push("`breaking` must be true or false".into());
            false
        }
    };
    if breaking && !matches!(kind, Some("changed" | "removed")) {
        rules.push("`breaking: true` is only allowed on changed or removed".into());
    }
    for tag in html_headings(body) {
        rules.push(format!(
            "HTML heading `<{tag}>` is not allowed; the only heading is one `## {UPGRADE}`"
        ));
    }
    let body = Body::parse(body, release);
    body.description.validate(&mut rules);
    for heading in &body.other_headings {
        rules.push(format!(
            "heading `{heading}` is not allowed; the only heading is one `## {UPGRADE}`"
        ));
    }
    match body.upgrade {
        None if breaking || kind == Some("removed") => rules.push(format!(
            "missing `## {UPGRADE}`, required on a breaking or removed note"
        )),
        Some(false) => rules.push(format!("empty `## {UPGRADE}` section")),
        _ => (),
    }
    rules
}

struct Section<'a> {
    heading: &'a str,
    nested: bool,
    prose: String,
    operands: BTreeMap<String, usize>,
}

#[derive(Default)]
struct Description {
    prose: String,
    inline_name: bool,
}

impl Description {
    fn validate(&self, rules: &mut Vec<String>) {
        if self.prose.trim().is_empty() {
            rules.push("empty body".into());
            return;
        }
        if !self.inline_name && !names_interface(&self.prose) {
            rules.push("description must name a command, flag or file".into());
        }
        // Markdown paragraph boundaries always separate independent runs of prose.
        let sentences: usize = self.prose.lines().map(sentence_count).sum();
        if !(1..=3).contains(&sentences) {
            rules.push("description must be one to three sentences".into());
        }
    }
}

const ENGLISH: English = English {};

fn sentence_count(paragraph: &str) -> usize {
    let mut sentences = 0;
    let mut unfinished = false;
    let mut words = paragraph.split_whitespace();
    while let Some(word) = words.next() {
        let word = word.trim_end_matches(['"', '\'', '”', '’', ')', ']']);
        unfinished |= word.contains(char::is_alphanumeric);
        if let Some(stem) = word.strip_suffix('.') {
            // Single letters can be arguments ("accepts A.").
            let initials = dotted_initials(word);
            if (initials || (stem.len() > 1 && ENGLISH.is_abbreviation_for(stem, ".")))
                && continues_abbreviation(words.clone(), stem)
            {
                continue;
            }
        }
        if unfinished && word.ends_with(['.', '!', '?']) {
            sentences += 1;
            unfinished = false;
        }
    }
    sentences + usize::from(unfinished)
}

// A title introduces a name, but other abbreviations can end sentences.
// Allow title-case names and locale qualifiers after dotted initials.
fn continues_abbreviation(mut rest: std::str::SplitWhitespace<'_>, stem: &str) -> bool {
    let Some(next) = rest.next() else {
        return false;
    };
    let next = next.trim_start_matches(['"', '\'', '“', '‘', '(']);
    if next.starts_with(char::is_lowercase) {
        return true;
    }
    if !stem.contains('.') {
        return next.starts_with(char::is_numeric)
            || matches!(
                stem.to_ascii_lowercase().as_str(),
                "mr" | "mrs"
                    | "ms"
                    | "dr"
                    | "prof"
                    | "rev"
                    | "hon"
                    | "gen"
                    | "col"
                    | "sgt"
                    | "capt"
                    | "lt"
                    | "gov"
                    | "sen"
                    | "rep"
                    | "pres"
                    | "st"
                    | "vs"
            );
    }
    if ENGLISH.next_word_is_sentence_starter(next) || next.starts_with('\u{fffc}') {
        return false;
    }
    // A capitalized phrase can be a place name or the subject of a new
    // clause. Look past the entire phrase for a predicate, not just at the
    // first two capitals ("Virgin Islands." vs "GitHub Actions verifies").
    let mut name = next;
    let mut compound = false;
    while !name.ends_with(['.', ',', ';', ':', '!', '?']) {
        let Some(word) = rest.next() else { return true };
        if word.starts_with(char::is_uppercase) {
            compound = true;
            name = word;
            continue;
        }
        let locale = isolang::Language::from_name(next).is_some();
        if !compound && !locale {
            return false;
        }
        return !predicate(word, rest.next());
    }
    true
}

fn predicate(word: &str, following: Option<&str>) -> bool {
    let word = word.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    if matches!(word, "will" | "can" | "must" | "should" | "now") {
        return true;
    }
    moult::verb_readings(word).any(|reading| {
        reading.forms.contains(VerbForm::Present)
            || reading.forms.contains(VerbForm::Past)
            || (reading.forms.contains(VerbForm::ThirdPersonSingular)
                && !matches!(
                    following,
                    Some("are" | "were" | "have" | "and" | "or" | "in" | "for" | "from" | "with")
                ))
    })
}

// Dotted initials like U.S., e.g. and i.e. are not filenames or necessarily sentence endings.
fn dotted_initials(word: &str) -> bool {
    let Some(stem) = word.strip_suffix('.') else {
        return false;
    };
    stem.contains('.')
        && stem
            .split('.')
            .all(|part| part.len() == 1 && part.starts_with(char::is_alphabetic))
}

const WORKSPACE_COMMANDS: &[&str] = &[
    "env",
    "repo",
    "service",
    "standalone",
    "inspect",
    "provision",
    "init",
    "context",
    "dashboard",
    "status",
    "pull",
    "doctor",
    "help",
    "setup",
    "lint",
    "workspace",
    "ws",
];

// Code formatting alone cannot distinguish a noun like "status" from a
// command. Recognize invocations and let surrounding prose qualify bare names.
fn inline_interface(code: &str) -> bool {
    let mut words = code.split_whitespace();
    let invocation = matches!(
        (words.next(), words.next()),
        (Some("winter" | "winter-workspace"), _)
            | (
                Some("env"),
                Some("clean" | "create" | "destroy" | "export" | "list" | "reset" | "show"),
            )
            | (Some("repo"), Some("add" | "list" | "remove"))
            | (
                Some("service"),
                Some("down" | "logs" | "restart" | "status" | "up")
            )
            | (Some("standalone"), Some("freeze" | "update"))
            | (
                Some("inspect"),
                Some("agents" | "dependencies" | "fingerprint" | "path" | "worktrees"),
            )
            | (Some("provision"), Some("clean"))
            | (Some("cargo" | "git"), Some(_))
    );
    invocation
        || names_interface(code)
        || (!code.contains(char::is_whitespace) && user_name(code, true))
}

// Also accept the program as the subject of a CLI action ("winter now
// reads ..."), but not a season as the subject of arbitrary prose.
fn cli_action<'a>(mut words: impl Iterator<Item = &'a str>) -> bool {
    matches!(
        words.find(|word| !matches!(*word, "now" | "also" | "still")),
        Some(
            "reads"
                | "writes"
                | "prints"
                | "shows"
                | "accepts"
                | "reports"
                | "returns"
                | "exits"
                | "loads"
                | "validates"
                | "supports"
                | "recognizes"
                | "rejects"
        )
    )
}

fn names_interface(prose: &str) -> bool {
    let mut words = prose
        .split_whitespace()
        .map(|word| {
            word.trim_matches(['"', '\'', '(', ')', '[', ']', ',', ':', ';', '!', '?', '.'])
        })
        .peekable();
    let mut previous = None;
    while let Some(word) = words.next() {
        if (word == "winter" || WORKSPACE_COMMANDS.contains(&word))
            && (previous.is_some_and(|prev: &str| {
                match prev.to_ascii_lowercase().as_str() {
                    "executable" | "command" | "binary" => true,
                    // A bare subcommand can instead modify a noun ("run status checks").
                    "run" | "running" | "invoke" | "invoking" => {
                        word == "winter"
                            || words.peek().is_none_or(|next| {
                                matches!(
                                    *next,
                                    "to" | "with"
                                        | "without"
                                        | "before"
                                        | "after"
                                        | "from"
                                        | "in"
                                        | "on"
                                        | "for"
                                        | "again"
                                        | "now"
                                        | "and"
                                        | "or"
                                )
                            })
                    }
                    _ => false,
                }
            }) || words.peek().is_some_and(|next| {
                (word == "winter" && WORKSPACE_COMMANDS.contains(next))
                    || matches!(*next, "command" | "executable" | "binary" | "CLI")
            }) || (word == "winter" && cli_action(words.clone())))
        {
            return true;
        }
        previous = Some(word);
    }
    let mut previous = "";
    prose.split_whitespace().any(|word| {
        let path_context = matches!(
            previous.to_ascii_lowercase().as_str(),
            "file" | "path" | "filename"
        );
        previous = word;
        user_name(word, path_context)
    })
}

fn user_name(word: &str, path_context: bool) -> bool {
    const FILES: &[&str] = &[
        "README",
        "LICENSE",
        "CHANGELOG",
        "CONTRIBUTING",
        "NOTICE",
        "Makefile",
        "Dockerfile",
        "Containerfile",
        "Justfile",
        "Gemfile",
        "Rakefile",
        "Procfile",
    ];
    let word = word.trim_matches(['"', '\'', '(', ')', '[', ']', ',', ':', ';', '!', '?']);
    if dotted_initials(word) || word.contains("://") {
        return false;
    }
    let name = word.trim_end_matches('.');
    name == "winter-workspace"
        || FILES.contains(&name)
        || file_path(name, path_context)
        || name
            .strip_prefix("--")
            .is_some_and(|flag| flag.starts_with(char::is_alphanumeric))
        || name
            .strip_prefix('-')
            .is_some_and(|flag| flag.len() == 1 && flag.starts_with(char::is_alphabetic))
        || file_name(name)
}

fn file_path(name: &str, path_context: bool) -> bool {
    let Some((first, rest)) = name.split_once('/') else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') || rest.ends_with('/') {
        return false;
    }
    if matches!(first, "" | "." | ".." | "~") {
        return true;
    }
    // Digits and punctuation also occur in alternatives such as UTF-8/UTF-16.
    // Require a filename, recognizable directory, or explicit path context.
    if !path_context
        && !matches!(
            first,
            "build" | "target" | "bin" | "src" | "dist" | "var" | "etc"
        )
        && !file_name(rest.rsplit('/').next().unwrap_or_default())
    {
        return false;
    }
    // A relative path needs no ./ prefix. Exclude bare hosts with a URL
    // path and common slash-separated prose.
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "and/or" | "n/a" | "i/o" | "a/b" | "yes/no" | "true/false" | "on/off"
    ) && first.contains(char::is_alphanumeric)
        && rest.contains(char::is_alphabetic)
        && (!first.contains('.') || file_name(first))
}

// Bare DNS names and filenames overlap. Prefer a known public suffix as a
// hostname, except for common source extensions that also happen to be TLDs.
fn file_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !ext.starts_with(char::is_alphabetic) || name.contains(['@', '/']) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    stem.is_empty()
        || matches!(
            ext.to_ascii_lowercase().as_str(),
            "md" | "rs" | "sh" | "py" | "js" | "ts" | "go" | "java" | "zip"
        )
        || !psl::suffix(lower.as_bytes()).is_some_and(|suffix| suffix.is_known())
}

// Require a direction and its target, rather than accepting arbitrary prose
// that happens not to include a known placeholder. Inline examples supply
// targets but never supply the instruction itself.
fn operand_id(operands: &mut BTreeMap<String, usize>, value: &str) -> usize {
    let next = operands.len();
    *operands.entry(value.to_owned()).or_insert(next)
}

fn has_instructions(section: Section<'_>, release: Option<&Version>) -> bool {
    // Split only at the ends of words: a period inside a filename or
    // version is part of the target. Check for unresolved placeholders
    // before a parenthetical colon can separate them from the action.
    let mut operands = section.operands;
    let mut sentences = String::with_capacity(section.prose.len());
    for line in section.prose.lines() {
        for word in line.split_whitespace() {
            // Plain interface names and code spans share identity. Preserve
            // case and leading dots in paths, but not sentence punctuation.
            let name = word
                .trim_end_matches('.')
                .trim_matches(['"', '\'', '(', ')', '[', ']', ',', ':', ';', '!', '?'])
                .trim_end_matches('.');
            if user_name(name, true) && Version::parse(name.trim_start_matches('v')).is_err() {
                let (before, after) = word.split_once(name).unwrap();
                let id = operand_id(&mut operands, name);
                sentences.push_str(&format!("{before}codeid{id}{after}"));
                sentences.push(if word.ends_with(['.', '!', '?']) {
                    '\n'
                } else {
                    ' '
                });
                continue;
            }
            let lower = word.to_ascii_lowercase();
            let word = lower.as_str();
            // Keep the version's relation to the destination until the
            // clause tells us whether it is a source, limit or target.
            let token = word.trim_matches(|c: char| !c.is_alphanumeric());
            if let Ok(version) = Version::parse(token.trim_start_matches('v')) {
                // Replace only the version, preserving clause delimiters.
                let (before, after) = word.split_once(token).unwrap();
                sentences.push_str(before);
                sentences.push_str(match release {
                    Some(current) if &version < current => "prior version ",
                    Some(current) if &version > current => "future version ",
                    Some(_) => "current version ",
                    None => "numbered version ",
                });
                sentences.push_str("argument");
                sentences.push_str(after);
            } else if let Some(label) = word.strip_suffix(':')
                && (imperative(label) || matches!(label, "with" | "to" | "into"))
            {
                sentences.push_str(label);
            } else {
                sentences.push_str(word);
            }
            sentences.push(if word.ends_with(['.', '!', '?']) {
                '\n'
            } else {
                ' '
            });
        }
        sentences.push('\n');
    }
    let clauses = sentences
        .lines()
        .filter(|sentence| {
            !sentence
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| matches!(word, "todo" | "tbd" | "fixme" | "placeholder"))
        })
        .flat_map(|sentence| sentence.split(';'))
        .filter(|instruction| destination_applies(instruction))
        .flat_map(|instruction| instruction.split([',', ':', '—']));
    let releases: std::collections::HashSet<_> = operands
        .iter()
        .filter(|(value, _)| release_label(value))
        .map(|(_, id)| format!("codeid{id}"))
        .collect();
    actionable_clauses(clauses, &releases, &operands).any(|(clause, explicit_only)| {
        let mut words: Vec<_> = clause
            .split_whitespace()
            .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'))
            .filter(|word| !word.is_empty())
            .collect();
        if unchanged_substitution(&words) {
            return false;
        }
        for word in &mut words {
            if inline_operand(word) {
                *word = "argument";
            }
        }
        // A conditional describes who is affected, not what to do.
        // Test the independent clause following its comma separately.
        if matches!(
            words.first(),
            Some(
                &"if"
                    | &"unless"
                    | &"when"
                    | &"whenever"
                    | &"while"
                    | &"before"
                    | &"after"
                    | &"where"
            )
        ) {
            return false;
        }
        // A concrete requirement or old-to-new mapping can state the
        // migration directly without an imperative verb.
        if !explicit_only && stated_migration(&words) {
            return true;
        }
        let modifier = |word: &str| {
            matches!(
                word,
                "not" | "first" | "then" | "now" | "also" | "always" | "never" | "still" | "next"
            ) || (word.ends_with("ly") && !imperative(word))
        };
        words.iter().enumerate().any(|(index, &verb)| {
            if modifier(verb) {
                return false;
            }
            let mut prefix = &words[..index];
            while let [rest @ .., last] = prefix {
                if !modifier(last) {
                    break;
                }
                prefix = rest;
            }
            // An infinitive alone expresses neither obligation nor advice.
            let directive = match prefix {
                [] | ["please"] => true,
                ["do"] => words.get(1) == Some(&"not"),
                [subject @ .., "must" | "should"]
                | [subject @ .., "need" | "needs" | "have" | "has", "to"] => {
                    (!explicit_only || migration_subject(subject))
                        && !subject.iter().any(|word| {
                            matches!(*word, "no" | "not" | "never" | "don't" | "doesn't")
                        })
                        && directed_migration(subject, &words[prefix.len()..])
                }
                _ => false,
            };
            directive
                && current_requirement(&words[index + 1..])
                && migration_action(verb)
                && imperative(verb)
                && verb != "be"
                && concrete_target(verb, &words[index + 1..])
        })
    })
}

// Short display versions and product-qualified versions still identify
// the release, even when they aren't complete semantic versions.
fn release_label(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let product = [
        "winter workspace",
        "winter-workspace",
        "winter cli",
        "winter",
        "cli",
        "command-line interface",
        "command line interface",
    ];
    if product.contains(&lower.as_str()) {
        return true;
    }
    let version = product
        .iter()
        .find_map(|name| lower.strip_prefix(name)?.strip_prefix(' '))
        .unwrap_or(&lower)
        .trim_start_matches('v');
    Version::parse(version).is_ok()
        || version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

// Resolve disclaimers over the upgrade section, independent of punctuation.
// Keep operand identities until after matching scoped exceptions. A named
// task ("for cleanup") likewise doesn't cancel an unrelated instruction.
fn actionable_clauses<'a>(
    clauses: impl Iterator<Item = &'a str> + Clone,
    releases: &std::collections::HashSet<String>,
    interfaces: &BTreeMap<String, usize>,
) -> impl Iterator<Item = (&'a str, bool)> {
    let mut explicit_only = false;
    let mut prerequisites = std::collections::HashSet::new();
    let mut excluded = std::collections::HashSet::new();
    let mut global = false;
    let separator = |c: char| !c.is_alphanumeric() && c != '-';
    for clause in clauses.clone() {
        let words: Vec<_> = clause
            .split(separator)
            .map(|word| {
                if releases.contains(word) || release_label(word) {
                    "version"
                } else {
                    word
                }
            })
            .filter(|word| !word.is_empty())
            .collect();
        if let Some(subject) = automatic_subject(&words) {
            if let Some(task) = task_object(subject) {
                excluded.insert(task);
            } else if let Some(condition) = prerequisite_condition(&words) {
                // Match a named prerequisite by identity, or resolve a
                // reference like "this flag" by interface type. A file
                // operation does not supply a flag merely because it also
                // has a concrete operand.
                explicit_only = true;
                let named = condition
                    .iter()
                    .copied()
                    .filter(|word| inline_operand(word));
                if named.clone().next().is_some() {
                    prerequisites.extend(named.map(str::to_owned));
                } else {
                    for (value, id) in interfaces {
                        let kind = if value.starts_with('-') {
                            &["flag", "option", "argument", "switch", "parameter"][..]
                        } else if value.starts_with("winter ") {
                            &["command"][..]
                        } else {
                            &["file", "configuration"][..]
                        };
                        if condition.iter().any(|word| kind.contains(word)) {
                            prerequisites.insert(format!("codeid{id}"));
                        }
                    }
                }
            } else {
                global = true;
            }
        } else if disclaims_intervention(&words) {
            // An exemption in the other branch does not negate the
            // instruction, even when both branches name the same flag.
            if words.contains(&"otherwise") || words.starts_with(&["else"]) {
                continue;
            }
            let mut operands = words
                .iter()
                .copied()
                .filter(|word| inline_operand(word))
                .peekable();
            if operands.peek().is_none() {
                if let Some(task) = exempt_task(&words) {
                    excluded.insert(task);
                } else {
                    global = true;
                }
            }
            excluded.extend(operands);
        }
    }
    clauses
        .filter(move |clause| {
            !global && !clause.split(separator).any(|word| excluded.contains(word))
        })
        .map(move |clause| {
            let linked = clause
                .split(separator)
                .any(|word| prerequisites.contains(word));
            (clause, explicit_only && !linked)
        })
}

// A temporal clause identifies a prerequisite through its actor and
// action, not through a shared filename. An instrumental phrase can
// refer directly to a flag, but default inputs require no intervention.
fn prerequisite_condition<'a, 'b>(words: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let marker = words.iter().position(|word| {
        matches!(
            *word,
            "with" | "using" | "via" | "after" | "once" | "if" | "when" | "provided"
        )
    })?;
    let condition = &words[marker + 1..];
    // In a passive prerequisite the affected interface precedes the
    // auxiliary. A stated software agent still owns its own work.
    if let Some(aux) = condition.iter().position(|word| {
        moult::verb_readings(word).any(|reading| matches!(reading.lemma, "be" | "get"))
    }) {
        let predicate = &condition[aux + 1..];
        // "By hand" and "by editing ..." describe a method, not an
        // agent. Check any remaining by-phrases for the actual actor.
        let non_consumer = predicate.iter().enumerate().any(|(i, word)| {
            let Some(head) = predicate.get(i + 1) else {
                return false;
            };
            *word == "by"
                && *head != "hand"
                && !moult::verb_readings(head)
                    .any(|reading| reading.forms.contains(VerbForm::PresentParticiple))
                && !migration_subject(&predicate[i + 1..])
        });
        if predicate.contains(&"automatically") || non_consumer {
            return Some(&[]);
        }
        if predicate.iter().any(|word| {
            moult::verb_readings(word).any(|reading| {
                reading.forms.contains(VerbForm::PastParticiple)
                    && migration_action(reading.lemma)
                    && !matches!(reading.lemma, "be" | "read" | "load" | "detect")
            })
        }) {
            return Some(&condition[..aux]);
        }
    }
    let action = condition.iter().enumerate().find(|(index, word)| {
        moult::verb_readings(word).any(|reading| {
            migration_action(reading.lemma)
                && !matches!(reading.lemma, "be" | "have" | "exist")
                && (migration_subject(&condition[..*index])
                    || (*index == 0 && reading.forms.contains(VerbForm::PresentParticiple)))
        })
    });
    if let Some((index, _)) = action {
        return Some(&condition[index + 1..]);
    }
    if !matches!(words[marker], "using" | "with" | "via")
        || condition.iter().any(|word| {
            matches!(
                *word,
                "default"
                    | "existing"
                    | "current"
                    | "built-in"
                    | "bundled"
                    | "preinstalled"
                    | "unchanged"
            )
        })
    {
        return Some(&[]);
    }
    Some(condition)
}

// An automatic upgrade disclaims a consumer step just as explicitly as
// "no action required". Scope the assertion to its grammatical subject,
// so automatic cache maintenance doesn't suppress an unrelated direction.
fn automatic_subject<'a, 'b>(words: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let verb = words.iter().position(|word| {
        matches!(
            *word,
            "is" | "are" | "will" | "happens" | "occurs" | "runs" | "takes" | "requires" | "needs"
        )
    })?;
    let predicate = &words[verb + 1..];
    if verb > 0
        && matches!(words[verb], "requires" | "needs" | "takes")
        && disclaims_intervention(predicate)
    {
        return Some(&words[..verb]);
    }
    if verb == 0
        || predicate.iter().any(|word| {
            matches!(
                *word,
                "not" | "never" | "partly" | "partially" | "mostly" | "almost" | "to"
            )
        })
    {
        return None;
    }
    predicate
        .iter()
        .any(|word| {
            matches!(
                *word,
                "automatic" | "automated" | "automatically" | "unattended"
            )
        })
        .then_some(&words[..verb])
}

// Use the head of the task phrase, not its article or first modifier.
// A reference to the audience or the upgrade as a whole is not a task.
fn exempt_task<'a>(words: &[&'a str]) -> Option<&'a str> {
    let start = words
        .iter()
        .position(|word| matches!(*word, "for" | "to"))?;
    // Manner adverbs can precede the verb or follow it. Neither position
    // supplies a direct object or changes the transition's endpoints.
    let scope: Vec<_> = words[start + 1..]
        .iter()
        .copied()
        .filter(|word| !word.ends_with("ly") || imperative(word))
        .collect();
    let scope = scope.as_slice();
    let first = *scope.first()?;
    // Prefer the affected object ("update the cache") or, for an
    // intransitive transition, its destination ("move to this release").
    // Only a bare activity like "upgrading" needs the verb as its scope.
    let activity = words[start] == "to"
        || moult::verb_readings(first)
            .any(|reading| reading.forms.contains(VerbForm::PresentParticiple));
    let object = if activity { &scope[1..] } else { scope };
    task_object(if object.is_empty() { scope } else { object })
}

fn task_object<'a>(object: &[&'a str]) -> Option<&'a str> {
    let first = *object.first()?;
    // Directional particles belong to a path ("straight back to v1"),
    // not its object. Strip them only immediately before a path boundary:
    // "the cache straight from v1" must retain "the cache".
    let object = if let Some(path) = object
        .iter()
        .position(|word| matches!(*word, "from" | "to" | "into" | "between"))
    {
        let mut head = path;
        while head > 0
            && matches!(
                object[head - 1],
                "straight"
                    | "and"
                    | "or"
                    | "right"
                    | "back"
                    | "forward"
                    | "ahead"
                    | "on"
                    | "up"
                    | "down"
                    | "over"
                    | "across"
                    | "through"
                    | "direct"
                    | "all"
                    | "the"
                    | "way"
            )
        {
            head -= 1;
        }
        if head > 0 {
            &object[..head]
        } else if object[path..].contains(&"version") {
            // The transfer itself is exempt. Once a version endpoint is
            // identified, trailing details about the method or environment
            // cannot turn it into a task on a different object.
            return None;
        } else {
            &object[path..]
        }
    } else {
        object
    };
    // With no direct object, a leading source introduces a transition,
    // not a trailing qualifier. Prefer its destination, then its source.
    let object = match object {
        ["from", source @ ..] => source
            .iter()
            .position(|word| matches!(*word, "to" | "into"))
            .map_or(source, |index| &source[index + 1..]),
        ["to" | "into" | "between", destination @ ..] => destination,
        _ => object,
    };
    // A source, destination or timing qualifier describes the transfer,
    // not the object being transferred. Bound the phrase before looking
    // for nested objects so a qualifier cannot replace the direct object.
    let boundary = object.iter().position(|word| {
        matches!(
            *word,
            "is" | "are"
                | "was"
                | "will"
                | "during"
                | "to"
                | "from"
                | "into"
                | "before"
                | "after"
                | "between"
                | "across"
                | "under"
                | "on"
                | "in"
                | "with"
        )
    });
    let object = &object[..boundary.unwrap_or(object.len())];
    // A nominalized activity can name its object on either side:
    // "cache update" and "update of the cache" have the same scope.
    let object = object
        .windows(2)
        .position(|pair| {
            matches!(
                pair[0],
                "migration" | "update" | "upgrade" | "change" | "installation"
            ) && pair[1] == "of"
        })
        .map_or(object, |index| &object[index + 2..]);
    let mut terms = object
        .iter()
        .copied()
        .take_while(|word| *word != "of")
        .filter(|word| {
            !matches!(
                *word,
                "a" | "an"
                    | "the"
                    | "any"
                    | "argument"
                    | "current"
                    | "numbered"
                    | "future"
                    | "prior"
                    | "new"
                    | "latest"
                    | "winter"
                    | "workspace"
            )
        });
    // A qualified migration names its subject (e.g. cache migration).
    let mut task = terms.next().unwrap_or(first);
    for term in terms {
        if !matches!(term, "migration" | "update" | "upgrade" | "change") {
            task = term;
        }
    }
    let general = |word: &str| {
        matches!(
            word,
            "you"
                | "user"
                | "operator"
                | "anyone"
                | "everyone"
                | "anything"
                | "action"
                | "version"
                | "interface"
                | "executable"
                | "binary"
                | "product"
                | "software"
                | "application"
                | "this"
                | "that"
                | "it"
                | "upgrade"
                | "migrate"
                | "migration"
                | "update"
                | "change"
                | "release"
                | "do"
                | "take"
                | "be"
        )
    };
    if general(moult::singularize(task).as_ref())
        || moult::verb_readings(task).any(|reading| general(reading.lemma))
    {
        return None;
    }
    Some(task)
}

fn disclaims_intervention(words: &[&str]) -> bool {
    words.iter().enumerate().any(|(index, word)| {
        // "No further action" limits the remaining work; it doesn't
        // cancel the step just given. The same applies to "nothing else".
        let rest = &words[index..];
        if matches!(
            rest,
            ["nobody" | "nothing", "needs" | "has" | "must" | "is", ..]
                | [
                    "no",
                    "one" | "user" | "operator",
                    "needs" | "has" | "must",
                    ..
                ]
                | ["no", "users" | "operators", "need" | "have" | "must", ..]
        ) {
            return true;
        }
        if let ["need", "not", task @ ..]
        | ["not" | "t", "need" | "have" | "required", "to", task @ ..] = rest
            && matches!(
                task,
                ["do", "anything", ..] | ["take", "action", ..] | ["take", "any", "action", ..]
            )
        {
            return true;
        }
        matches!(*word, "without" | "no" | "zero")
            && words[index + 1..]
                .iter()
                .copied()
                .find(|word| {
                    !matches!(
                        *word,
                        "any"
                            | "requiring"
                            | "needing"
                            | "manual"
                            | "human"
                            | "user"
                            | "operator"
                            | "administrator"
                            | "your"
                    )
                })
                .is_some_and(|noun| {
                    matches!(
                        noun,
                        "intervention"
                            | "step"
                            | "steps"
                            | "work"
                            | "effort"
                            | "action"
                            | "actions"
                            | "interaction"
                            | "input"
                            | "involvement"
                    )
                })
    })
}

fn inline_operand(word: &str) -> bool {
    word.strip_prefix("codeid")
        .is_some_and(|id| id.parse::<usize>().is_ok())
}

// Compare operands before reducing them to their grammatical role. In a
// passive replacement the source precedes the verb rather than following it.
fn unchanged_substitution(words: &[&str]) -> bool {
    let Some(index) = words.iter().position(|word| {
        matches!(
            *word,
            "replace"
                | "replaced"
                | "replacing"
                | "replacement"
                | "rename"
                | "renamed"
                | "renaming"
                | "swap"
                | "swapped"
                | "swapping"
        )
    }) else {
        return false;
    };
    let Some(separator) = words
        .iter()
        .enumerate()
        .skip(index + 1)
        .find_map(|(i, word)| matches!(*word, "with" | "by" | "to" | "as" | "is").then_some(i))
    else {
        return false;
    };
    let source = words[..separator]
        .iter()
        .rev()
        .find(|word| inline_operand(word));
    let target = words[separator + 1..]
        .iter()
        .find(|word| inline_operand(word));
    source.is_some() && source == target
}

// For substitutions the source cannot stand in for the destination.
fn concrete_target(verb: &str, targets: &[&str]) -> bool {
    const FUNCTION_WORDS: &str =
        "a an the your their this these those it to from into for of on in with by
        at and or as instead now please not only something anything stuff things
        some another new different command commands flag flags option options step steps";
    let contains = |list: &str, word: &str| list.split_whitespace().any(|entry| entry == word);
    let destination = match verb {
        "replace" | "swap" | "rename" | "convert" => {
            let Some(index) = targets.iter().position(|word| match verb {
                "replace" => matches!(*word, "with" | "by"),
                "swap" => matches!(*word, "with" | "for"),
                _ => matches!(*word, "to" | "into" | "as"),
            }) else {
                return false;
            };
            &targets[index + 1..]
        }
        _ => targets,
    };
    destination
        .iter()
        .any(|word| !contains(FUNCTION_WORDS, word))
}

// Keep the guard attached to its action until we have checked the destination.
// In "upgrading from A through B to C" only C is the destination.
fn destination_applies(instruction: &str) -> bool {
    let guard = instruction
        .split([',', ':', '—'])
        .next()
        .unwrap_or_default();
    let words: Vec<_> = guard
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    // Negate the destination comparison, not the action that follows it.
    // An outer "unless" and a negated predicate cancel each other.
    let mut negated = words.first() == Some(&"unless");
    let mut upgrading = false;
    for (index, word) in words.iter().enumerate() {
        match *word {
            "not" if words.get(index + 1) != Some(&"only") => negated = !negated,
            auxiliary if auxiliary.ends_with("n't") || auxiliary.ends_with("n’t") => {
                negated = !negated;
            }
            "upgrading" | "migrating" | "updating" => upgrading = true,
            "upgrade" | "migrate" | "update" if index > 0 => upgrading = true,
            "to" if upgrading => match &words[index + 1..] {
                [age, "version", "argument", ..]
                | ["version" | "release", age, "version", "argument", ..] => {
                    return *age == "numbered" || requirement_bound(&words[index..]) != negated;
                }
                _ => (),
            },
            _ => (),
        }
    }
    true
}

// Perceiving a result is not a migration step, regardless of verb form.
fn migration_action(verb: &str) -> bool {
    !matches!(
        verb,
        "see"
            | "notice"
            | "experience"
            | "enjoy"
            | "benefit"
            | "feel"
            | "expect"
            | "observe"
            | "encounter"
    )
}

fn stated_migration(words: &[&str]) -> bool {
    // An available migration must describe the means, not just assert
    // that the user can migrate.
    if let Some(index) = words.iter().position(|word| *word == "can")
        && let [
            "migrate" | "upgrade" | "transition" | "switch",
            "by",
            action,
            targets @ ..,
        ] = &words[index + 1..]
    {
        return directed_migration(&words[..index], &words[index + 1..])
            && current_requirement(targets)
            && moult::verb_readings(action).any(|reading| {
                reading.forms.contains(VerbForm::PresentParticiple)
                    && migration_action(reading.lemma)
                    && concrete_target(reading.lemma, targets)
            });
    }
    if let Some(index) = words
        .iter()
        .position(|word| matches!(*word, "must" | "should"))
        && index > 0
        && let ["be", participle, targets @ ..] = &words[index + 1..]
    {
        let subject = &words[..index];
        return current_requirement(targets)
            && moult::verb_readings(participle).any(|reading| {
                reading.forms.contains(VerbForm::PastParticiple)
                    && migration_action(reading.lemma)
                    // In a passive removal the subject is the entire object.
                    // A transformation still needs a distinct destination.
                    && match reading.lemma {
                        "remove" | "delete" | "drop" | "omit" | "disable" | "uninstall" => {
                            subject.contains(&"argument") || subject.iter().any(|word| user_name(word, false))
                        }
                        _ => targets.contains(&"argument") && concrete_target(reading.lemma, targets),
                    }
            });
    }
    let Some(index) = words.iter().position(|word| matches!(*word, "is" | "are")) else {
        return false;
    };
    let subject = &words[..index];
    let predicate = &words[index + 1..];
    let predicate = predicate.strip_prefix(&["now"]).unwrap_or(predicate);
    match predicate {
        [
            "required" | "mandatory" | "necessary",
            "to",
            action,
            targets @ ..,
        ] => {
            (subject == ["it"] || directed_migration(subject, predicate))
                && migration_action(action)
                && imperative(action)
                && concrete_target(action, targets)
                && targets.contains(&"argument")
                && current_requirement(targets)
        }
        ["required" | "mandatory" | "necessary", scope @ ..] => {
            // "Passing --new" names an action; an implementation dependency
            // can also be required but tells the reader nothing to do.
            current_requirement(scope)
                && subject.contains(&"argument")
                && subject.first().is_some_and(|action| {
                    moult::verb_readings(action).any(|reading| {
                        reading.forms.contains(VerbForm::PresentParticiple)
                            && migration_action(reading.lemma)
                    })
                })
        }
        ["argument"] => subject.contains(&"replacement") && subject.contains(&"argument"),
        ["replaced" | "superseded", "by" | "with", "argument"] => subject.contains(&"argument"),
        _ => false,
    }
}

// The version normalizer records each endpoint relative to the destination.
// Match a complete range before interpreting a standalone preposition.
fn bounded_requirement(scope: &[&str]) -> Option<bool> {
    let mut endpoints = scope
        .windows(3)
        .enumerate()
        .filter_map(|(index, words)| match words {
            [
                age @ ("prior" | "current" | "future" | "numbered"),
                "version",
                "argument",
            ] => Some((index, *age)),
            _ => None,
        });
    let (start, lower) = endpoints.next()?;
    let (end, upper) = endpoints.next()?;
    let prefix = &scope[..start];
    let between = prefix.contains(&"between");
    let connector = scope.get(start + 3..end)?.first()?;
    let inclusive = match *connector {
        "and" if between => true,
        "through" | "to" | "-" | "–" => true,
        "until" | "before" => false,
        _ => return None,
    };
    let lower_ok = lower == "prior" || (lower == "current" && !prefix.contains(&"after"));
    let upper_ok = upper == "future" || (upper == "current" && inclusive);
    Some(lower_ok && upper_ok)
}

// An explicit agent overrides the implied reader of a passive requirement.
fn current_requirement(scope: &[&str]) -> bool {
    // Only a restriction on the obligation itself limits its applicability.
    // A migration source or the age of affected scripts does not.
    let only = scope.iter().position(|word| *word == "only");
    let scope = only.map_or(scope, |index| &scope[index..]);
    if let Some(applies) = bounded_requirement(scope) {
        return applies;
    }
    // "Between A and B" was handled as one range above. Independent
    // comparisons joined by "and" must all hold, in either order.
    scope.split(|word| *word == "and").all(requirement_bound)
}

fn requirement_bound(scope: &[&str]) -> bool {
    let only = scope.first() == Some(&"only");
    let scope = scope.strip_prefix(&["only"]).unwrap_or(scope);
    match scope {
        ["by", agent @ ..] => migration_subject(agent),
        [relation @ "as", "of", context @ ..]
        | [
            relation @ ("starting" | "beginning"),
            "in" | "with" | "from",
            context @ ..,
        ]
        | [
            relation @ ("to" | "on" | "in" | "for" | "under" | "before" | "until" | "after"
            | "since" | "from" | "through" | "starting" | "beginning"),
            context @ ..,
        ] => {
            let context = context.strip_prefix(&["the"]).unwrap_or(context);
            let context = match context {
                ["release" | "version", rest @ ..] => rest,
                _ => context,
            };
            let [age, "release" | "releases" | "version" | "versions", ..] = context else {
                return true;
            };
            let past = matches!(
                *age,
                "old" | "previous" | "older" | "earlier" | "legacy" | "prior"
            );
            // Compare the destination with the interval, not just its past
            // boundary. "Until" excludes the endpoint; "from" includes it.
            match *relation {
                "before" | "until" => *age == "future",
                "through" => matches!(*age, "current" | "future"),
                "after" => past,
                "since" | "from" | "as" | "starting" | "beginning" => past || *age == "current",
                _ if context
                    .iter()
                    .any(|word| matches!(*word, "earlier" | "older" | "below")) =>
                {
                    matches!(*age, "current" | "future")
                }
                _ if context
                    .iter()
                    .any(|word| matches!(*word, "onward" | "onwards" | "later" | "newer")) =>
                {
                    past || *age == "current"
                }
                _ => !past && *age != "future" && !(only && *age == "numbered"),
            }
        }
        _ => true,
    }
}

// Preserve the whole predicate: a modifier can qualify the action on
// either side of the verb. File operations are not inherently manual or
// automatic. Distinguish reader-owned automation from runtime behavior.
fn directed_migration(subject: &[&str], predicate: &[&str]) -> bool {
    if migration_subject(subject) {
        return true;
    }
    if !predicate.contains(&"argument")
        || subject.contains(&"bundled")
        || subject.contains(&"internal")
        || predicate.contains(&"internal")
    {
        return false;
    }
    let Some(noun) = subject.last() else {
        return false;
    };
    let manual =
        predicate.contains(&"manually") || predicate.windows(2).any(|pair| pair == ["by", "hand"]);
    // Launch timing can qualify an invocation just as it can qualify
    // runtime I/O. It is not itself evidence of automatic behavior.
    let runtime_io = predicate.iter().any(|word| {
        matches!(
            *word,
            "write" | "read" | "load" | "save" | "generate" | "fetch" | "store"
        )
    }) && predicate.windows(2).any(|pair| {
        matches!(
            pair,
            ["at" | "on" | "during", "startup" | "runtime" | "shutdown"]
        )
    });
    let runtime = runtime_io || predicate.contains(&"automatically") || predicate.contains(&"its");
    match moult::singularize(noun).as_ref() {
        "application" | "plugin" | "client" => {
            manual || (!runtime && subject.contains(&"existing"))
        }
        "installation" | "deployment" | "agent" | "environment" | "workspace" | "project"
        | "repository" | "instance" | "cluster" => manual || !runtime,
        _ => false,
    }
}

// Modal predictions about the release are not instructions. Look for the
// reader or something they maintain, including qualified script subjects.
fn reader_subject(subject: &[&str]) -> bool {
    subject.iter().any(|word| {
        matches!(
            moult::singularize(word).as_ref(),
            "you"
                | "your"
                | "user"
                | "operator"
                | "admin"
                | "administrator"
                | "maintainer"
                | "developer"
                | "caller"
                | "consumer"
        )
    })
}

fn migration_subject(subject: &[&str]) -> bool {
    reader_subject(subject)
        || (!subject.contains(&"bundled")
            && !subject.contains(&"internal")
            && subject.iter().any(|word| {
                matches!(
                    moult::singularize(word).as_ref(),
                    "script"
                        | "automation"
                        | "integration"
                        | "workflow"
                        | "pipeline"
                        | "job"
                        | "runner"
                        | "configuration"
                )
            }))
}

// Use base-form readings rather than a closed list of migration verbs.
// Productive re- compounds need not have their own dictionary entry.
fn imperative(word: &str) -> bool {
    let base = |word: &str| {
        moult::verb_readings(word).any(|reading| reading.forms.contains(VerbForm::Base))
    };
    base(word)
        || word
            .strip_prefix("re")
            .is_some_and(|suffix| base(suffix.trim_start_matches('-')))
}

/// Collect visible description prose before the first heading and track content under each heading.
fn outline(markdown: &str) -> (Description, Vec<Section<'_>>) {
    let mut preamble = Description::default();
    let mut sections = Vec::new();
    let mut open = false;
    let mut code_block = false;
    let mut images = 0;
    let mut containers = 0usize;
    for (event, range) in Parser::new(markdown).into_offset_iter() {
        match event {
            // The parser emits alt text (including inline code) as ordinary
            // events. It describes the image, not the change or upgrade.
            Event::Start(Tag::Image { .. }) => images += 1,
            Event::End(TagEnd::Image) => images -= 1,
            _ if images > 0 => continue,
            Event::Start(Tag::BlockQuote(_) | Tag::List(_)) => containers += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_)) => {
                containers = containers.saturating_sub(1);
            }
            Event::Start(Tag::Heading { .. }) => {
                open = true;
                sections.push(Section {
                    heading: markdown[range].trim(),
                    nested: containers != 0,
                    prose: String::new(),
                    operands: BTreeMap::new(),
                });
            }
            Event::End(TagEnd::Heading(_)) => open = false,
            Event::Start(Tag::CodeBlock(_)) => code_block = true,
            Event::End(TagEnd::CodeBlock) => code_block = false,
            Event::End(TagEnd::Paragraph | TagEnd::Item) if sections.is_empty() => {
                preamble.prose.push('\n')
            }
            Event::SoftBreak | Event::HardBreak if sections.is_empty() => {
                preamble.prose.push(' ');
            }
            Event::Text(text) if sections.is_empty() && !code_block => {
                preamble.prose.push_str(&text)
            }
            Event::Code(name) if sections.is_empty() => {
                // Preserve the boundary without counting an example alone as a sentence.
                preamble.inline_name |= inline_interface(&name);
                if WORKSPACE_COMMANDS.contains(&name.as_ref())
                    || Version::parse(name.trim_start_matches('v')).is_ok()
                {
                    preamble.prose.push_str(&name);
                } else {
                    preamble.prose.push('\u{fffc}');
                }
            }
            Event::Text(_)
            | Event::Code(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Paragraph | TagEnd::Item)
                if !open
                    && !code_block
                    && let Some(section) = sections.last_mut()
                    && section.heading == "## Upgrade" =>
            {
                match event {
                    Event::Text(text) => section.prose.push_str(&text),
                    Event::Code(code)
                        if Version::parse(code.trim().trim_start_matches('v')).is_ok() =>
                    {
                        section.prose.push(' ');
                        section.prose.push_str(code.trim());
                        section.prose.push(' ');
                    }
                    Event::Code(code) if code.contains(char::is_alphanumeric) => {
                        if (code.trim().starts_with('<') && code.trim().ends_with('>'))
                            || matches!(
                                code.trim().to_ascii_lowercase().as_str(),
                                "todo" | "tbd" | "fixme" | "placeholder"
                            )
                        {
                            section.prose.push_str(" TODO ");
                        } else {
                            let id = operand_id(&mut section.operands, code.trim());
                            section.prose.push_str(&format!(" codeid{id} "));
                        }
                    }
                    Event::End(TagEnd::Paragraph | TagEnd::Item) => section.prose.push('\n'),
                    _ => section.prose.push(' '),
                }
            }
            _ => (),
        }
    }
    (preamble, sections)
}

/// The `<h1>` to `<h6>` tags in a Markdown document's raw HTML, outside comments.
fn html_headings(markdown: &str) -> Vec<String> {
    let html: String = Parser::new(markdown)
        .filter_map(|event| match event {
            Event::Html(html) | Event::InlineHtml(html) => Some(html.into_string()),
            _ => None,
        })
        .collect();
    let mut rest = html.to_ascii_lowercase();
    while let Some(start) = rest.find("<!--") {
        let end = rest[start + 2..]
            .find("-->")
            .map_or(rest.len(), |i| start + 2 + i + 3);
        rest.replace_range(start..end, " ");
    }
    rest.split('<')
        .skip(1)
        .filter_map(|tag| {
            let name = tag
                .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
                .next()?;
            matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6").then(|| name.to_owned())
        })
        .collect()
}

struct Body {
    description: Description,
    /// Whether the `## Upgrade` section is present, and then whether it says anything.
    upgrade: Option<bool>,
    other_headings: Vec<String>,
}
impl Body {
    fn parse(markdown: &str, release: Option<&Version>) -> Self {
        let (description, sections) = outline(markdown);
        // Pending notes can state their destination before they are cut.
        // Do not treat an upgrade source ("from 1.2.2") as that release.
        let mut destination = None;
        let mut cue = false;
        let mut sentence_start = true;
        for word in description.prose.split_whitespace() {
            let lower = word.to_ascii_lowercase();
            let token = lower.trim_matches(|c: char| !c.is_alphanumeric());
            if (cue || sentence_start)
                && let Ok(version) = Version::parse(token.trim_start_matches('v'))
            {
                destination = Some(version);
            }
            cue = matches!(token, "in" | "since" | "to" | "starting")
                || ((cue || sentence_start) && matches!(token, "version" | "release" | "with"));
            sentence_start = word.ends_with(['.', '!', '?']);
        }
        let release = release.or(destination.as_ref());
        let mut body = Body {
            description,
            upgrade: None,
            other_headings: Vec::new(),
        };
        for section in sections {
            let is_upgrade = !section.nested && section.heading == "## Upgrade";
            if is_upgrade && body.upgrade.is_none() {
                body.upgrade = Some(has_instructions(section, release));
            } else {
                body.other_headings.push(section.heading.to_owned());
            }
        }
        body
    }
}

fn check_sections(root: &Path, released: &[Entry], report: &mut Report) {
    if released.is_empty() {
        return;
    }
    if let Ok(meta) = fs::symlink_metadata(root.join(CHANGELOG))
        && !meta.is_file()
    {
        return report.add(CHANGELOG, "expected a regular file");
    }
    let changelog = match fs::read_to_string(root.join(CHANGELOG)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return report.add(CHANGELOG, format!("cannot read the changelog: {e}")),
    };
    let (_, sections) = outline(&changelog);
    for dir in released {
        let expected = format!("## {}", dir.name);
        let present = sections
            .iter()
            .any(|section| !section.nested && section.heading == expected);
        if !present {
            report.add(
                &dir.path,
                format!("no `## {}` section in {CHANGELOG}", dir.name),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PENDING: &str = "changes/unreleased/new-flag.md";
    const ADDED: &str = "---\nkind: added\n---\n`winter` accepts `--new`.\n";

    // Check the dispatcher, exit status, diagnostics and the complete tree after either outcome.
    fn run(files: &[(&str, &str)], expected: u8) -> String {
        let tree = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = tree.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut err = Vec::new();
        let code = crate::main_to(
            &["notes".into(), "check".into()],
            &|_| None,
            tree.path(),
            &mut err,
        );
        let report = String::from_utf8(err).unwrap();
        assert_eq!(code, expected, "{files:?}: {report}");
        for (name, text) in files {
            assert_eq!(fs::read_to_string(tree.path().join(name)).unwrap(), *text);
        }
        fn count(dir: &Path) -> usize {
            fs::read_dir(dir)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    if path.is_dir() { count(&path) } else { 1 }
                })
                .sum()
        }
        assert_eq!(count(tree.path()), files.len());
        report
    }

    #[test]
    fn pending_and_released_notes_pass_together() {
        let report = run(
            &[
                ("changes/README.md", "# Change notes"),
                (PENDING, ADDED),
                (
                    "changes/1.2.3/old.md",
                    "---\nkind: removed\n---\n`--old` is gone.\n\n## Upgrade\nUse `--new`.",
                ),
                (
                    "changes/2.0.0/rename.md",
                    "---\r\nkind: changed # rename\r\nbreaking: true\r\n---\r\n`winter` renamed a flag.\r\n\r\n## Upgrade\r\nUse `--new`.",
                ),
                (CHANGELOG, "# Changes\n\n## 2.0.0\n\n## 1.2.3\n"),
            ],
            0,
        );
        assert_eq!(report, "");
    }

    #[test]
    fn file_migrations_do_not_depend_on_code_formatting() {
        for path in [PENDING, "changes/1.3.0/probe.md"] {
            for source in ["old.toml", "`old.toml`"] {
                for (target, valid) in [
                    ("old.toml", false),
                    ("`old.toml`", false),
                    ("new.toml", true),
                    ("`new.toml`", true),
                ] {
                    for action in [
                        format!("Replace {source} with {target}."),
                        format!("The {source} file must be renamed to {target}."),
                    ] {
                        let note = format!(
                            "---\nkind: removed\n---\n`winter env` no longer reads `old.toml`.\n\n## Upgrade\n\n{action}"
                        );
                        let report = run(
                            &[(path, &note), (CHANGELOG, "## 1.3.0\n")],
                            u8::from(!valid),
                        );
                        if valid {
                            assert_eq!(report, "");
                        } else {
                            assert_eq!(
                                report,
                                format!("notes: {path}: empty `## Upgrade` section\n")
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn implementation_requirements_are_not_consumer_directions() {
        for (action, valid) in [
            ("The CLI must read `cache.json`.", false),
            ("The next version must write `cache.json`.", false),
            ("The parser needs to read cache.json.", false),
            ("The CLI must switch to `--new`.", false),
            ("Existing installations must switch to `--new`.", true),
            ("Your scripts must read `cache.json`.", true),
            ("Switch to `--new`.", true),
        ] {
            let note = format!(
                "---\nkind: changed\nbreaking: true\n---\n\n`winter status` uses `--new`.\n\n## Upgrade\n\n{action}"
            );
            let report = run(&[(PENDING, &note)], u8::from(!valid));
            if valid {
                assert_eq!(report, "");
            } else {
                assert_eq!(
                    report,
                    format!("notes: {PENDING}: empty `## Upgrade` section\n")
                );
            }
        }
    }

    #[test]
    fn migration_targets_and_open_ended_guards_survive_cutting() {
        for path in [PENDING, "changes/1.3.0/probe.md"] {
            for (action, valid) in [
                ("The `--old` flag must be removed.", true),
                ("The --old flag should be removed.", true),
                ("The `legacy.toml` file must be deleted.", true),
                ("The flag must be removed.", false),
                ("The `--old` flag must be replaced.", false),
                (
                    "The `--old` flag must be replaced with the new flag.",
                    false,
                ),
                ("The `--old` flag must be replaced with `--new`.", true),
                ("Replace `--old` with the new flag.", false),
                ("Replace `--old` with `--old`.", false),
                ("Replace --old with --old.", false),
                ("Replace `--old` with --old.", false),
                ("Replace --old with `--old`.", false),
                ("Replace --old with --new.", true),
                ("Replace -v with -V.", true),
                ("Existing installations must switch to `--new`.", true),
                ("A deployment must switch to --new.", true),
                (
                    "The bundled plugin must write its own `cache.json` at startup.",
                    false,
                ),
                ("The bundled application must write `cache.json`.", false),
                (
                    "Existing installations must write `cache.json` at startup.",
                    false,
                ),
                (
                    "You must automatically pass `--new` from your deployment script.",
                    true,
                ),
                (
                    "Operators must automatically pass `--new` in scripts.",
                    true,
                ),
                ("Deployment scripts must pass `--new` at launch.", true),
                ("CI jobs must automatically pass `--new` on startup.", true),
                (
                    "The application must create `cache.json` before opening the dashboard.",
                    false,
                ),
                ("The plugin must write `cache.json`.", false),
                (
                    "Your application must create `config.toml` before launch.",
                    true,
                ),
                (
                    "The application must automatically delete its temporary `cache.json` after exiting.",
                    false,
                ),
                (
                    "Existing installations must create `config.toml` manually before upgrading.",
                    true,
                ),
                (
                    "Existing deployments must manually create `config.toml`.",
                    true,
                ),
                (
                    "Existing installations must automatically delete `cache.json`.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json` automatically.",
                    false,
                ),
                (
                    "Pass `--new` when starting the dashboard; nothing needs to be changed in `config.toml`.",
                    true,
                ),
                (
                    "Nothing needs to be changed in config.toml; pass --new at startup.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`; users do not need to take any action.",
                    false,
                ),
                (
                    "Existing installations must delete cache.json; you don't have to do anything.",
                    false,
                ),
                (
                    "Existing installations must delete cache.json; no action is required for `cache.json`.",
                    false,
                ),
                (
                    "Pass `--new` when starting the dashboard, but nothing needs to be changed in `config.toml`.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required.",
                    false,
                ),
                (
                    "No user action is required. Existing installations must delete `cache.json`.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required for `config.toml`.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required to clean the cache.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required for cleaning the cache.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required for upgrading.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to upgrade.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required for migrating to this release.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required to perform the cache migration.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required for the database update.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to switch to v2.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move to `winter 2.0`.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move to `2.0.0`.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. The upgrade is automatic with the default option.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. The upgrade is automatic with this flag.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. Upgrading with `--new` is automatic.",
                    false,
                ),
                (
                    "You must pass `--new`. Upgrading with this option is automatic.",
                    true,
                ),
                (
                    "Deployment scripts must pass `--new`. Upgrading with this flag is automatic.",
                    true,
                ),
                (
                    "Existing installations must pass `--new`. Upgrading with this flag is automatic.",
                    true,
                ),
                (
                    "Existing installations must use --new. Upgrading with `--new` is automatic.",
                    true,
                ),
                (
                    "Existing installations must pass `--old`. Upgrading with `--new` is automatic.",
                    false,
                ),
                (
                    "Existing installations must run `winter upgrade`. Upgrading with this command is automatic.",
                    true,
                ),
                (
                    "Existing installations must pass `--new`. Upgrading with this switch is automatic.",
                    true,
                ),
                (
                    "Existing installations must pass --new. Upgrading with this parameter is automatic.",
                    true,
                ),
                (
                    "Existing installations must read `config.toml`. The upgrade runs automatically using the existing `config.toml`.",
                    false,
                ),
                (
                    "Existing installations must read config.toml. The upgrade runs automatically using the default configuration.",
                    false,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically after existing users update `config.toml`.",
                    true,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically once current operators edit the existing `config.toml`.",
                    true,
                ),
                (
                    "Existing installations must read `config.toml`. The upgrade runs automatically after the application reads `config.toml`.",
                    false,
                ),
                (
                    "Existing installations must read `config.toml`. The upgrade runs automatically when the daemon loads `config.toml`.",
                    false,
                ),
                ("Existing installations must use `--new`.", true),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically once `config.toml` is edited by hand.",
                    true,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically once `config.toml` gets edited.",
                    true,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically once `config.toml` gets edited by the application.",
                    false,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically once `config.toml` has been edited.",
                    true,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically after config.toml is edited by operators.",
                    true,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically once `other.toml` has been edited.",
                    false,
                ),
                (
                    "Existing installations must read `config.toml`. The upgrade runs automatically once `config.toml` is read by the application.",
                    false,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically after you update the existing `config.toml`.",
                    true,
                ),
                (
                    "Existing installations must edit `config.toml`. The upgrade runs automatically after editing the current `config.toml`.",
                    true,
                ),
                (
                    "Existing installations must update `config.toml`. The upgrade runs automatically once operators edit the default `config.toml`.",
                    true,
                ),
                (
                    "Existing installations must read `config.toml`. The upgrade runs automatically with the current `config.toml`.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. The upgrade requires no manual steps.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No manual steps are needed.",
                    false,
                ),
                ("Pass `--new`. Upgrading with this flag is automatic.", true),
                (
                    "Pass `--new`. The upgrade is automatic once you pass `--new`.",
                    true,
                ),
                (
                    "Pass `--new`. Cache cleanup requires no manual steps.",
                    true,
                ),
                ("Upgrading with this flag is automatic.", false),
                (
                    "Existing installations must delete `cache.json`. The upgrade is fully automatic.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. Migration happens automatically.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. The upgrade will be completely automated.",
                    false,
                ),
                (
                    "Pass `--new`. The cache migration is fully automatic.",
                    true,
                ),
                ("Pass `--new`. The upgrade is not automatic.", true),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move from v1 to v2 using default settings.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move safely and directly from v1 to v2.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to switch to v2 via the installer.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required to move the cache safely and directly from v1 to v2 using default settings.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move straight from v1 to v2.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move right up to v2.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required to move the cache straight from v1 to v2.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move directly from v1 to v2.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to safely move directly to v2.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required for seamlessly migrating from v1 to v2.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required to migrate caches directly from v1 to v2.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move from v1 to v2.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to switch from `winter 1.0` to `winter 2.0`.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required to update on-disk caches.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required to migrate in-memory caches from v1 to v2.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required for the CLI upgrade.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to upgrade the command-line interface.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required to move the cache from the old version.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required to move the cache between versions.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required for the cache migration during the upgrade of the CLI.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required for the update of the cache.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required for migration of the local database.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required for the Winter Workspace upgrade.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required for the upgrade of `winter-workspace`.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move to `Winter Workspace v2`.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required to update the cache.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required for updating the local cache.",
                    true,
                ),
                (
                    "Pass `--new`. No user action is required to migrate the cache to this release.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required to move to this release.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`. No user action is required for switching to the new version.",
                    false,
                ),
                (
                    "Pass `--new`. No user action is required for the cache cleanup.",
                    true,
                ),
                (
                    "No action for the automatic cache cleanup is needed. Pass `--new`.",
                    true,
                ),
                (
                    "If your deployment uses a wrapper script, add `--new` to that script. No user action is required otherwise.",
                    true,
                ),
                (
                    "If you use the dashboard, pass `--new`; otherwise no user action is required.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`. No action is required for this upgrade.",
                    false,
                ),
                (
                    "Add `--new` to your deployment script; no further action is required.",
                    true,
                ),
                (
                    "Add `--new` to your deployment script; no additional user action is needed.",
                    true,
                ),
                (
                    "Add `--new` to your deployment script; nothing else is required.",
                    true,
                ),
                (
                    "Existing installations must delete `cache.json`; nobody needs to do anything.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`; no one has to do anything.",
                    false,
                ),
                (
                    "Existing installations must delete `cache.json`; nothing is required of you.",
                    false,
                ),
                ("Existing installations must pass `--new` at startup.", true),
                (
                    "Existing installations must delete `cache.json` without user intervention.",
                    false,
                ),
                (
                    "Deployment scripts must delete `cache.json`, without any manual intervention.",
                    false,
                ),
                (
                    "Existing installations must switch to `--new`; no user action is required.",
                    false,
                ),
                (
                    "No user intervention is required for cleanup. Pass `--new` at startup.",
                    true,
                ),
                (
                    "Existing repositories must set `new.toml` as the configuration file.",
                    true,
                ),
                (
                    "The bundled plugin must automatically write `cache.json` at startup.",
                    false,
                ),
                (
                    "Existing installations must automatically write `cache.json` at startup.",
                    false,
                ),
                (
                    "Existing installations must write `cache.json` automatically.",
                    false,
                ),
                (
                    "You must configure the plugin to automatically write `cache.json`.",
                    true,
                ),
                ("Existing deployments need to pass --new.", true),
                (
                    "The daemon must switch to `cache.json` automatically.",
                    false,
                ),
                ("The parser must switch to `cache.json`.", false),
                ("The tool must automatically switch to `cache.json`.", false),
                ("The parser can migrate by reading `cache.json`.", false),
                ("Existing installations need to switch to `--new`.", true),
                ("Existing installations must switch to the new flag.", false),
                ("Existing installations should see `--new` in help.", false),
                ("The CLI needs to read its internal `cache.json`.", false),
                ("Users can migrate by running `winter doctor`.", true),
                ("Users can migrate by replacing --old with --new.", true),
                ("Users can migrate by replacing --old with --old.", false),
                ("Users can migrate by running a command.", false),
                ("Users can migrate.", false),
                ("The `--old` flag must be replaced with `--old`.", false),
                ("Rename `old.toml` to `old.toml`.", false),
                ("Run: `winter doctor`.", true),
                ("Run `winter doctor`.", true),
                ("Remove: `--old` from your scripts.", true),
                ("Remove `--old` from your scripts.", true),
                ("Replace `--old` with `--new`.", true),
                (
                    "Existing profiles must be converted to `profiles.toml`.",
                    true,
                ),
                ("Existing profiles must be converted to.", false),
                ("When upgrading to `1.2.0` or later, use `--new`.", true),
                ("When upgrading to `2.0.0` or earlier, use `--new`.", true),
            ] {
                let note = format!(
                    "---\nkind: removed\n---\n`winter env` no longer accepts `--old`.\n\n## Upgrade\n\n{action}"
                );
                let report = run(
                    &[(path, &note), (CHANGELOG, "## 1.3.0\n")],
                    u8::from(!valid),
                );
                if valid {
                    assert_eq!(report, "");
                } else {
                    assert_eq!(
                        report,
                        format!("notes: {path}: empty `## Upgrade` section\n")
                    );
                }
            }
        }
    }

    #[test]
    fn negated_destination_guards_reverse_the_version_match() {
        for path in [PENDING, "changes/1.2.3/probe.md"] {
            for (guard, negated) in [
                ("When you are", false),
                ("Unless you are", true),
                ("If you are not", true),
                ("If you aren't", true),
                ("Unless you are not", false),
            ] {
                for version in ["1.2.2", "1.2.3", "2.0.0"] {
                    let valid = (version == "1.2.3") != negated;
                    let note = format!(
                        "---\nkind: removed\n---\n\nVersion 1.2.3 removes `--old`.\n\n## Upgrade\n\n{guard} upgrading to {version}, replace `--old` with `--new`."
                    );
                    let report = run(
                        &[(path, &note), (CHANGELOG, "## 1.2.3\n")],
                        u8::from(!valid),
                    );
                    if valid {
                        assert_eq!(report, "");
                    } else {
                        assert_eq!(
                            report,
                            format!("notes: {path}: empty `## Upgrade` section\n")
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn version_conditions_preserve_actions_and_require_all_bounds() {
        for path in [PENDING, "changes/1.2.3/probe.md"] {
            for (action, valid) in [
                (
                    "When upgrading to 2.0.0, replace `--old` with `--new`.",
                    false,
                ),
                (
                    "When upgrading to 1.2.2, replace `--old` with `--new`.",
                    false,
                ),
                (
                    "When upgrading from 1.2.0 to version `2.0.0`, replace `--old` with `--new`.",
                    false,
                ),
                (
                    "When upgrading to 2.0.0, use `--later`. When upgrading to 1.2.3, use `--new`.",
                    true,
                ),
                (
                    "When upgrading to 1.2.3, replace `--old` with `--new`.",
                    true,
                ),
                (
                    "If you are upgrading from versions 1.0.0 through 1.2.2, replace `--old` with `--new`.",
                    true,
                ),
                (
                    "When upgrading to `1.2.3`, replace `--old` with `--new`.",
                    true,
                ),
                (
                    "Passing `--new` is required after version 1.2.2 and before version 1.2.3.",
                    false,
                ),
                (
                    "Passing `--new` is required before version 2.0.0 and after version 1.2.3.",
                    false,
                ),
                (
                    "Passing `--new` is required before version 2.0.0 and after version 1.2.2.",
                    true,
                ),
            ] {
                let note = format!(
                    "---\nkind: removed\n---\nVersion 1.2.3 removes `--old`.\n\n## Upgrade\n\n{action}"
                );
                let report = run(
                    &[(path, &note), (CHANGELOG, "## 1.2.3\n")],
                    u8::from(!valid),
                );
                if valid {
                    assert_eq!(report, "");
                } else {
                    assert_eq!(
                        report,
                        format!("notes: {path}: empty `## Upgrade` section\n")
                    );
                }
            }
        }
    }

    #[test]
    fn bounded_upgrade_requirements_check_both_endpoints() {
        for path in [PENDING, "changes/1.2.3/probe.md"] {
            for (lower, upper, inclusive, exclusive) in [
                ("1.2.0", "1.2.2", false, false),
                ("1.2.0", "1.2.3", true, false),
                ("1.2.3", "2.0.0", true, true),
                ("1.2.4", "2.0.0", false, false),
            ] {
                let flag = if inclusive { "--new" } else { "--old" };
                for (action, valid) in [
                    (
                        format!(
                            "Using `{flag}` is required only from version {lower} through version {upper}."
                        ),
                        inclusive,
                    ),
                    (
                        format!("Use `{flag}` only between versions {lower} and {upper}."),
                        inclusive,
                    ),
                    (
                        format!(
                            "Passing `--new` is required from version `{lower}` until version `{upper}`."
                        ),
                        exclusive,
                    ),
                ] {
                    let note = format!(
                        "---\nkind: removed\n---\nVersion 1.2.3 removes `--old`.\n\n## Upgrade\n\n{action}"
                    );
                    let report = run(
                        &[(path, &note), (CHANGELOG, "## 1.2.3\n")],
                        u8::from(!valid),
                    );
                    if valid {
                        assert_eq!(report, "");
                    } else {
                        assert_eq!(
                            report,
                            format!("notes: {path}: empty `## Upgrade` section\n")
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn upgrade_intervals_include_the_destination_before_and_after_cutting() {
        for path in [PENDING, "changes/1.2.3/extra.md"] {
            for (relation, applies) in [
                ("until version", [false, false, true]),
                ("only in version", [false, true, false]),
                ("only from version", [true, true, false]),
            ] {
                for (version, valid) in ["1.2.2", "1.2.3", "2.0.0"].into_iter().zip(applies) {
                    let suffix = if relation.contains("from") {
                        " onward"
                    } else {
                        ""
                    };
                    let note = format!(
                        "---\nkind: removed\n---\nVersion 1.2.3 removes `--old`.\n\n## Upgrade\n\nPassing `--new` is required {relation} {version}{suffix}."
                    );
                    let report = run(
                        &[(path, &note), (CHANGELOG, "## 1.2.3\n")],
                        u8::from(!valid),
                    );
                    if valid {
                        assert_eq!(report, "");
                    } else {
                        assert_eq!(
                            report,
                            format!("notes: {path}: empty `## Upgrade` section\n")
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn numbered_release_limits_are_not_migration_sources() {
        for path in [PENDING, "changes/1.2.3/test.md"] {
            for version in ["1.2.3", "version `1.2.3`"] {
                let prefix = "---\nkind: removed\n---\n`--old` is no longer accepted in 1.2.3.\n\n## Upgrade\n\n";
                let current = format!("{prefix}Passing `--new` is required in {version}.");
                let expired = format!("{prefix}Using `--old` is required only before {version}.");
                let changelog = (CHANGELOG, "## 1.2.3\n");
                assert_eq!(run(&[(path, &current), changelog], 0), "");
                assert_eq!(
                    run(&[(path, &expired), changelog], 1),
                    format!("notes: {path}: empty `## Upgrade` section\n")
                );
            }
            for version in ["1.2.2", "`1.2.2`", "version `1.2.2`"] {
                let prefix = "---\nkind: removed\n---\n`--old` is no longer accepted in 1.2.3.\n\n## Upgrade\n\n";
                let limited = format!("{prefix}Using `--old` is required only in {version}.");
                let source =
                    format!("{prefix}Passing `--new` is required when upgrading from {version}.");
                let changelog = (CHANGELOG, "## 1.2.3\n");
                assert_eq!(
                    run(&[(path, &limited), changelog], 1),
                    format!("notes: {path}: empty `## Upgrade` section\n")
                );
                assert_eq!(run(&[(path, &source), changelog], 0), "");
            }
        }
    }

    #[test]
    fn released_requirements_must_identify_a_migration_action() {
        let path = "changes/1.2.3/released.md";
        for (text, exit) in [
            (
                "The internal `cache.json` file is required for the new implementation.",
                1,
            ),
            ("The `--old` flag is required only by the old release.", 1),
            ("Using `--old` is required only on the old release.", 1),
            (
                "Parsing `cache.json` is required by the new internal loader.",
                1,
            ),
            ("Parsing `cache.json` is required by the loader.", 1),
            ("Users are required to see `--new` in the help output.", 1),
            ("Seeing `--new` is mandatory.", 1),
            ("It is now required to pass `--new`.", 0),
            ("It is now mandatory to pass `--new`.", 0),
            ("Passing `--new` is required by CI jobs.", 0),
            (
                "Passing `--new` is required when migrating from the previous release.",
                0,
            ),
            (
                "It is required to replace `--old` with `--new` in scripts written for earlier versions.",
                0,
            ),
            (
                "It is now required to add `--new` to your internal CI scripts.",
                0,
            ),
            ("Using `--old` is required only in `1.2.2`.", 1),
            ("Using `--new` is required only in `1.2.3`.", 0),
            ("Passing `--new` is now required.", 0),
            ("Users are required to pass `--new`.", 0),
        ] {
            let note = format!(
                "---\nkind: removed\n---\n`--old` is no longer accepted.\n\n## Upgrade\n\n{text}"
            );
            let report = run(&[(path, &note), (CHANGELOG, "## 1.2.3\n")], exit);
            if exit == 0 {
                assert_eq!(report, "");
            } else {
                assert_eq!(
                    report,
                    format!("notes: {path}: empty `## Upgrade` section\n")
                );
            }
        }
    }

    #[test]
    fn all_layout_and_identity_failures_name_the_path_and_rule() {
        let long = format!("changes/unreleased/{}.md", "a".repeat(61));
        let report = run(
            &[
                ("changes/1.0.0/new-flag.md", ADDED),
                (PENDING, ADDED),
                ("changes/unreleased/a--b.md", ADDED),
                (&long, ADDED),
                ("changes/other.md", ADDED),
                ("changes/1.0.0-rc.1/a.md", ADDED),
                ("changes/unreleased/sub/a.md", ADDED),
                ("changes/unreleased/a.txt", ADDED),
                (
                    CHANGELOG,
                    "## 1.0.0-rc.1\n\n### 1.0.0\n\n```\n## 1.0.0\n```\n\n> ## 1.0.0\n",
                ),
            ],
            1,
        );
        let expected = [
            (PENDING, "id repeats changes/1.0.0/new-flag.md"),
            ("changes/unreleased/a--b.md", "id must match"),
            (&long, "id is longer than 60"),
            ("changes/other.md", "only README.md"),
            ("changes/1.0.0-rc.1/a.md", "only README.md"),
            ("changes/unreleased/sub/a.md", "only README.md"),
            ("changes/unreleased/a.txt", "only README.md"),
            ("changes/1.0.0", "no `## 1.0.0` section in CHANGELOG.md"),
        ];
        assert_eq!(report.lines().count(), expected.len(), "{report}");
        for (path, rule) in expected {
            assert!(
                report
                    .lines()
                    .any(|line| line.starts_with(&format!("notes: {path}: {rule}"))),
                "{report}"
            );
        }
    }

    #[test]
    fn a_fourth_sentence_fails_even_when_the_first_ends_in_initials() {
        for (separator, second) in [
            (" ", "Configuration is validated."),
            ("\n", "Configuration is validated."),
            ("\n\n", "Configuration is validated."),
            ("\n\n", "configuration is validated."),
            (" ", "Validation runs automatically."),
            (" ", "English is the default."),
            (" ", "English defaults to UTF-8."),
            (" ", "GitHub Actions verifies the output."),
            (" ", "GitHub Actions reports the result."),
            (" ", "Spanish falls back to English."),
            (" ", "Spanish remains available."),
        ] {
            let three = format!(
                "---\nkind: added\n---\n\n`winter` now accepts profile names for the U.S.{separator}{second} Existing profiles still work."
            );
            assert_eq!(run(&[(PENDING, &three)], 0), "");
            let four = format!("{three} Exit codes remain unchanged.");
            assert_eq!(
                run(&[(PENDING, &four)], 1),
                format!("notes: {PENDING}: description must be one to three sentences\n")
            );
        }
    }

    #[test]
    fn list_items_separate_sentences_even_without_paragraph_events() {
        for gap in ["\n", "\n\n"] {
            let note = format!(
                "---\nkind: fixed\n---\n- `winter` prints JSON.{gap}- It exits zero.{gap}- It preserves overrides."
            );
            assert_eq!(run(&[(PENDING, &note)], 0), "");
            let four = format!("{note}{gap}- It respects profiles.");
            assert_eq!(
                run(&[(PENDING, &four)], 1),
                format!("notes: {PENDING}: description must be one to three sentences\n")
            );
        }
    }

    #[test]
    fn abbreviations_can_end_a_sentence_or_continue_inside_it() {
        for body in [
            "`winter` accepts CSV, JSON, etc. Custom formats are also supported. Errors include a path.",
            "`winter` accepts CSV, JSON, etc. as inputs. Custom formats are also supported. Errors include a path.",
        ] {
            let note = format!("---\nkind: added\n---\n{body}");
            assert_eq!(run(&[(PENDING, &note)], 0), "");
            let four = format!("{note} Exit codes are unchanged.");
            assert_eq!(
                run(&[(PENDING, &four)], 1),
                format!("notes: {PENDING}: description must be one to three sentences\n")
            );
        }
    }

    #[test]
    fn dotted_initials_can_continue_a_name_or_end_a_sentence() {
        for body in [
            "`winter` supports the U.S. Logs remain available. Existing profiles still work.",
            "`winter` supports the U.S. Files retain their timestamps. Existing profiles still work.",
            "`winter` supports U.S. Spanish locale names. It validates entries. It reports errors.",
            "`winter` now recognizes Dr. Smith in profile names. Existing names still work. Exit codes stay the same.",
            "`winter` accepts Prof. Jones in profile names. Existing names still work. Exit codes stay the same.",
            "`winter` supports the U.S. All data remains available. Old profiles still work.",
            "`winter` now recognizes U.S. English locale names. It preserves existing overrides. It reports unsupported locales.",
            "`winter` reads U.K. English configuration files. It validates entries. It reports errors.",
            "`winter` supports U.S. English locales. It validates entries. It reports errors.",
            "`winter` accepts U.S. English locale names. It validates entries. It reports errors.",
            "`winter` now accepts profile names for the U.S. Virgin Islands. It also validates their configuration. It keeps the same exit code.",
            "`winter` now accepts profile names for the U.S. It also validates their configuration. It keeps the same exit code.",
            "`winter` recognizes U.K. English. It selects the locale. It preserves overrides.",
        ] {
            let note = format!("---\nkind: added\n---\n\n{body}");
            assert_eq!(run(&[(PENDING, &note)], 0), "");
            let fourth = format!("{note} It also prints a summary.");
            assert_eq!(
                run(&[(PENDING, &fourth)], 1),
                format!("notes: {PENDING}: description must be one to three sentences\n")
            );
        }
    }

    #[test]
    fn hostnames_are_not_files_and_image_descriptions_are_not_instructions() {
        for host in [
            "example.com",
            "api.example.co.uk",
            "`example.org`",
            "EXAMPLE.NET",
        ] {
            let note = format!(
                "---\nkind: changed\n---\nThe service is faster for users in {host}. Results stay the same."
            );
            assert_eq!(
                run(&[(PENDING, &note)], 1),
                format!("notes: {PENDING}: description must name a command, flag or file\n")
            );
        }
        for file in [
            "config.toml",
            "README.md",
            "lib.rs",
            "check.sh",
            "./example.com",
        ] {
            let note = format!("---\nkind: changed\n---\nThe service reads {file}.");
            assert_eq!(run(&[(PENDING, &note)], 0), "");
        }
        for image in [
            "![TODO](placeholder.png)",
            "![`winter` **example**](example.png)",
        ] {
            let note = format!(
                "---\nkind: removed\n---\n`winter` no longer supports legacy profiles.\n\n## Upgrade\n\n{image}"
            );
            assert_eq!(
                run(&[(PENDING, &note)], 1),
                format!("notes: {PENDING}: empty `## Upgrade` section\n")
            );
            let instructions = format!("{note}\n\nConvert legacy profiles to the new format.");
            assert_eq!(run(&[(PENDING, &instructions)], 0), "");
        }
    }

    #[test]
    fn a_conditional_upgrade_needs_an_action_and_target_after_the_condition() {
        let prefix =
            "---\nkind: removed\nbreaking: true\n---\n\n`--old` is gone.\n\n## Upgrade\n\n";
        for instructions in [
            "If your scripts pass `--old`, replace it with `--new`.",
            "If your scripts can use `--old`, replace it with `--new`.",
            "If your scripts use `--old`, replace it with `--new`.",
            "Each caller must replace `--old` with `--new`.",
            "Passing `--new` is now required.",
            "The replacement for `--old` is `--new`.",
            "`--old` is replaced by `--new`.",
            "CI jobs must replace `--old` with `--new`.",
            "CI jobs need to use `--new`.",
            "Build agents must replace `--old` with `--new`.",
            "Callers must replace `--old` with `--new`.",
            "An administrator should update the configuration.",
            "You should replace `--old` with `--new`.",
            "You must first update your scripts to use `--new`.",
            "Users should carefully migrate existing profiles.",
            "Migrate existing profiles with `--new`.",
            "You need to migrate existing profiles with `--new`.",
            "Bump the minimum version to `2.0.0`.",
            "Reconfigure your environment.",
            "When upgrading from version 1,\nuse `--new` instead.",
            "For existing scripts: switch to `--new`.",
            "Before upgrading, **remove** the old flag.",
        ] {
            let note = format!("{prefix}{instructions}");
            assert_eq!(run(&[(PENDING, &note)], 0), "");
        }
        for instructions in [
            "If your scripts pass `--old`,",
            "If your scripts can use `--old`, they will fail.",
            "When users must pass `--old`, the command fails.",
            "If your scripts pass `--old`, replace it with.",
            "When upgrading, TODO.",
        ] {
            let note = format!("{prefix}{instructions}");
            assert_eq!(
                run(&[(PENDING, &note)], 1),
                format!("notes: {PENDING}: empty `## Upgrade` section\n")
            );
        }
    }

    #[test]
    fn upgrade_targets_preserve_paths_and_reject_unresolved_replacements() {
        let prefix = "---\nkind: removed\n---\n`--old` is gone.\n\n## Upgrade\n\n";
        for instruction in [
            "Delete the .winter/state.toml file.",
            "Delete the `.winter/state.toml` file.",
            "Remove ../config/settings.json.",
            "Use the new flag `--new`.",
        ] {
            let note = format!("{prefix}{instruction}");
            assert_eq!(run(&[(PENDING, &note)], 0), "");
        }
        for instruction in [
            "Use the new flag (TODO: identify it).",
            "Use the new flag (**TBD**).",
            "Use the new flag (`TODO`: identify it).",
        ] {
            let note = format!("{prefix}{instruction}");
            assert_eq!(
                run(&[(PENDING, &note)], 1),
                format!("notes: {PENDING}: empty `## Upgrade` section\n")
            );
        }
    }

    #[test]
    fn only_written_instructions_satisfy_an_upgrade() {
        for example in [
            "```text\nTODO\n```",
            "```sh\nwinter env export\n```",
            "...",
            "…",
            "TODO",
            "**TBD**",
            "`TODO`",
            "You can still use `--old`.",
            "Users can use `--old`.",
            "You should see faster startup.",
            "Run a command.",
            "Do something.",
            "Use another flag.",
            "Passing `--new` is not required.",
            "The CLI now needs to read its internal metadata.",
            "The parser has to read its internal metadata.",
            "Switch to `<replacement>`.",
            "Replace `--old` with `<new-flag>`.",
            "Users should notice lower latency.",
            "You should experience fewer errors.",
            "This change should improve performance.",
            "The release should now reduce latency.",
            "There is no way to migrate existing profiles.",
            "It is impossible to migrate existing profiles.",
            "You do not need to migrate existing profiles.",
            "N/A",
            "Instructions forthcoming.",
            "Coming soon.",
            "No action required.",
            "No instructions provided.",
            "No **instructions**\nprovided.",
            "Migration steps will follow.",
            "This section intentionally left blank.",
            "Upgrade to.",
            "Upgrade to `TODO`.",
            "Switch to `...`.",
            "Use.",
        ] {
            let note =
                format!("---\nkind: removed\n---\n`--old` is gone.\n\n## Upgrade\n\n{example}");
            assert_eq!(
                run(&[(PENDING, &note)], 1),
                format!("notes: {PENDING}: empty `## Upgrade` section\n")
            );
        }
        let written = "---\nkind: removed\n---\n`--old` is gone.\n\n## Upgrade\n\nUse `--new` instead:\n\n```sh\nwinter env --new\n```";
        assert_eq!(run(&[(PENDING, written)], 0), "");
        let switch =
            "---\nkind: removed\n---\n`--old` is gone.\n\n## Upgrade\n\nSwitch to `--new`.";
        assert_eq!(run(&[(PENDING, switch)], 0), "");
        let version = switch.replace("Switch to `--new`", "Upgrade to `2.0.0`");
        assert_eq!(run(&[(PENDING, &version)], 0), "");
        let modal = switch.replace(
            "Switch to `--new`",
            "Scripts that compare the version string to `X.Y.Z` must accept a prerelease suffix",
        );
        assert_eq!(run(&[(PENDING, &modal)], 0), "");
    }

    #[test]
    fn only_the_description_counts_towards_the_sentence_and_name_rules() {
        let example = "---\nkind: added\n---\n`winter --help`";
        assert_eq!(
            run(&[(PENDING, example)], 1),
            format!("notes: {PENDING}: description must be one to three sentences\n")
        );
        for body in [
            "Things changed.",
            "The winter release is faster.",
            "The winter season is shorter.",
            "winter now feels warmer.",
            "Read yes/no answers more quickly.",
            "The tool supports UTF-8/UTF-16 text.",
            "The tool supports IPv4/IPv6 connections.",
            "Run status checks more often.",
            "The tool supports input/output/error streams.",
            "The tool reports errors in read/write operations.",
            "The tool reports errors from pass/fail checks.",
            "Accept pass/fail results.",
            "Read and/or write operations are faster.",
            "The service at example.com/status is faster.",
            "Things are `better`.",
            "We improved the `status` of the project.",
            "The `service` is faster.",
            "The U.S. and Canada have improved results.",
            "Things changed. <!-- `winter` -->\n\n## Upgrade\nRun `winter`.",
            "Things changed.\n\n```\nwinter --help\n```",
        ] {
            let note = format!("---\nkind: added\n---\n{body}");
            assert_eq!(
                run(&[(PENDING, &note)], 1),
                format!("notes: {PENDING}: description must name a command, flag or file\n")
            );
        }
        let four = "---\nkind: added\n---\n`winter` accepts A. `winter` accepts B.\n`winter` accepts C. `winter` accepts D.";
        assert_eq!(
            run(&[(PENDING, four)], 1),
            format!("notes: {PENDING}: description must be one to three sentences\n")
        );
        for body in [
            "winter now reads a new setting.",
            "The winter executable now reads a new setting.",
            "Run winter to see the new defaults.",
            "The tool supports UTF-8/UTF-16 text in config.toml.",
            "The tool reads profiles/v2/settings.toml.",
            "Run winter status more often.",
            "The winter env command shows the active workspace.",
            "winter env prints the current environment.",
            "`winter status` shows the current workspace.",
            "`winter pull` now preserves local commits.",
            "`winter-workspace pull` now preserves local commits.",
            "`cargo fetch` now downloads the locked dependencies.",
            "`cargo metadata` lists all workspace packages.",
            "`git restore` no longer changes the index.",
            "Run `status` to check the current workspace.",
            "Use --verbose to see details.",
            "The format of config.toml changed.",
            "The Makefile now checks that the toolchain is installed.",
            "`env export` prints secrets only when requested.",
            "Run ./tools/check before committing.",
            "The default output is written to build/report.",
            "The file reports/latest now includes timings.",
            "build/report now includes timings.",
            "The log is written to `var/log/workspace`.",
            "`Dockerfile` uses a new base image.",
            "`winter` now shows results for the U.S. and Canada. It also prints totals. It keeps the same exit code.",
            "Use `--all` in the U.K. and Ireland. It prints totals. It includes taxes.",
            "`winter env` accepts 1.2.3. It reads `config.toml`.\nIt also accepts `a. b.`!\n\n## Upgrade\nRun it again.",
        ] {
            let note = format!("---\nkind: changed\n---\n{body}");
            assert_eq!(run(&[(PENDING, &note)], 0), "");
        }
    }

    #[test]
    fn metadata_description_and_upgrade_are_checked_independently() {
        for (fields, body, rule) in [
            ("breaking: false", "`winter` changed.", "missing `kind`"),
            ("kind: other", "`winter` changed.", "`kind` must be"),
            (
                "kind: added\nextra: x",
                "`winter` changed.",
                "unknown frontmatter field `extra`",
            ),
            (
                "kind: fixed\nkind: fixed",
                "`winter` changed.",
                "repeated frontmatter field `kind`",
            ),
            (
                "kind: fixed\nbreaking: yes",
                "`winter` changed.",
                "`breaking` must be true or false",
            ),
            (
                "kind: added\nbreaking: true",
                "`winter` changed.\n## Upgrade\nUse `--new`.",
                "only allowed on changed or removed",
            ),
            ("kind: security", "<!-- TODO -->", "empty body"),
            (
                "kind: deprecated",
                "`winter` changed.\n## Other",
                "heading `## Other`",
            ),
            (
                "kind: fixed",
                "`winter` changed.\n## Upgrade\nUse `--new`.\n## Upgrade\nRun it again.",
                "heading `## Upgrade`",
            ),
            (
                "kind: changed\nbreaking: true",
                "`winter` changed.",
                "missing `## Upgrade`",
            ),
            ("kind: removed", "`winter` changed.", "missing `## Upgrade`"),
            (
                "kind: removed",
                "`winter` changed.\n## Upgrade\n<!-- TODO -->",
                "empty `## Upgrade`",
            ),
            ("kind: removed", "## Upgrade\nUse `--new`.", "empty body"),
        ] {
            let note = format!("---\n{fields}\n---\n{body}");
            let report = run(&[(PENDING, &note)], 1);
            assert_eq!(report.lines().count(), 1, "{report}");
            assert!(
                report.starts_with(&format!("notes: {PENDING}: ")) && report.contains(rule),
                "{report}"
            );
        }
    }
}
