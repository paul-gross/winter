//! The change notes under `changes/`: `cargo dev notes check` validates the shared Platform format documented in
//! `changes/README.md`, `cargo dev notes cut` assembles the notes into a release, and `cargo dev notes owed`
//! finds the notes a range of commits owes.
//!
//! Validation is read-only and checks structure only. Whether the prose is clear, names the right interface or gives
//! usable upgrade steps is for the reviewer of the note.

mod cut;
mod owed;
pub(super) use cut::cut;
pub(super) use owed::owed;

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use semver::Version;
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
    let failures = failures(root, None);
    for failure in &failures {
        let _ = writeln!(err, "{failure}");
    }
    u8::from(!failures.is_empty())
}

/// One line per broken rule, not asking for the `CHANGELOG.md` section of the release `cutting`.
fn failures(root: &Path, cutting: Option<&str>) -> Vec<String> {
    let mut report = Report::default();
    match fs::symlink_metadata(root.join(NOTES)) {
        Err(e) => report.add(NOTES, format!("cannot read the directory: {e}")),
        Ok(m) if !m.is_dir() => report.add(NOTES, "not a directory"),
        Ok(_) => walk(root, cutting, &mut report),
    }
    report.0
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

fn walk(root: &Path, cutting: Option<&str>, report: &mut Report) {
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
            if entry.name != UNRELEASED && Some(entry.name.as_str()) != cutting {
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
            for rule in note_rules(&text) {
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
fn note_rules(text: &str) -> Vec<String> {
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
    if runs_on(body) {
        rules.push(
            "an unclosed code fence, HTML comment or tag would swallow the text after the note"
                .into(),
        );
    }
    let body = Body::parse(body);
    if !body.description {
        rules.push("empty body".into());
    }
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

/// Whether a heading after `markdown` would be read as part of it, as after an unclosed code fence.
fn runs_on(markdown: &str) -> bool {
    let followed = format!("{markdown}\n\n## End\n");
    let (_, sections) = outline(&followed);
    !sections.iter().any(|section| section.heading == "## End")
}

struct Section<'a> {
    heading: &'a str,
    nested: bool,
    content: bool,
}

/// The headings of a Markdown document, and which of the text between them is not blank.
fn outline(markdown: &str) -> (bool, Vec<Section<'_>>) {
    let mut preamble = false;
    let mut sections = Vec::new();
    let mut open = false;
    let mut containers = 0usize;
    for (event, range) in Parser::new(markdown).into_offset_iter() {
        match event {
            Event::Start(Tag::BlockQuote(_) | Tag::List(_)) => containers += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_)) => {
                containers = containers.saturating_sub(1);
            }
            Event::Start(Tag::Heading { .. }) => {
                open = true;
                sections.push(Section {
                    heading: markdown[range].trim(),
                    nested: containers != 0,
                    content: false,
                });
            }
            Event::End(TagEnd::Heading(_)) => open = false,
            Event::Text(text) | Event::Code(text) if !open && !text.trim().is_empty() => {
                match sections.last_mut() {
                    Some(section) => section.content = true,
                    None => preamble = true,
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
    description: bool,
    /// Whether the `## Upgrade` section is present, and then whether it says anything.
    upgrade: Option<bool>,
    other_headings: Vec<String>,
}
impl Body {
    fn parse(markdown: &str) -> Self {
        let (description, sections) = outline(markdown);
        let mut body = Body {
            description,
            upgrade: None,
            other_headings: Vec::new(),
        };
        for section in sections {
            let is_upgrade = !section.nested && section.heading == "## Upgrade";
            if is_upgrade && body.upgrade.is_none() {
                body.upgrade = Some(section.content);
            } else {
                body.other_headings.push(section.heading.to_owned());
            }
        }
        body
    }
}

/// The text of `CHANGELOG.md`, empty when there is none. The error is the rule it breaks.
fn read_changelog(root: &Path) -> Result<String, String> {
    let path = root.join(CHANGELOG);
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err("expected a regular file".into());
    }
    match fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        read => read.map_err(|e| format!("cannot read the changelog: {e}")),
    }
}

fn check_sections(root: &Path, released: &[Entry], report: &mut Report) {
    if released.is_empty() {
        return;
    }
    let changelog = match read_changelog(root) {
        Ok(text) => text,
        Err(rule) => return report.add(CHANGELOG, rule),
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

/// Why the notes of the stable `version` are not cut: pending notes, or no `## X.Y.Z` changelog section that says
/// anything. An empty cut still writes its section.
pub(super) fn uncut(root: &Path, version: &str) -> Vec<String> {
    let mut report = Report::default();
    let pending = format!("{NOTES}/{UNRELEASED}");
    if !matches!(fs::symlink_metadata(root.join(&pending)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        for note in entries(root, &pending, &mut report) {
            report.add(&note.path, "still pending");
        }
    }
    let heading = format!("## {version}");
    match fs::read_to_string(root.join(CHANGELOG)) {
        Err(e) => report.add(CHANGELOG, format!("cannot read the changelog: {e}")),
        Ok(changelog) => {
            let (_, sections) = outline(&changelog);
            let mut section = sections
                .iter()
                .skip_while(|s| s.nested || s.heading != heading);
            match section.next() {
                None => report.add(CHANGELOG, format!("no `{heading}` section")),
                Some(first) => {
                    // Its subsections belong to it; the next release's section does not.
                    let filled = first.content
                        || section
                            .take_while(|s| s.heading.starts_with("###"))
                            .any(|s| s.content);
                    if !filled {
                        report.add(CHANGELOG, format!("empty `{heading}` section"));
                    }
                }
            }
        }
    }
    report.0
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
    fn the_wording_of_a_note_is_not_judged() {
        for note in [
            "---\nkind: fixed\n---\nThings changed.",
            "---\nkind: fixed\n---\nOne. Two. Three. Four.",
            "---\nkind: removed\n---\n`--old` is gone.\n\n## Upgrade\nOnce the file gets edited by hand, it works.",
        ] {
            assert_eq!(run(&[(PENDING, note)], 0), "");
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
    fn metadata_description_and_upgrade_are_checked_independently() {
        for (fields, body, rule) in [
            ("breaking: false", "Text.", "missing `kind`"),
            ("kind: other", "Text.", "`kind` must be"),
            (
                "kind: added\nextra: x",
                "Text.",
                "unknown frontmatter field `extra`",
            ),
            (
                "kind: fixed\nkind: fixed",
                "Text.",
                "repeated frontmatter field `kind`",
            ),
            (
                "kind: fixed\nbreaking: yes",
                "Text.",
                "`breaking` must be true or false",
            ),
            (
                "kind: added\nbreaking: true",
                "Text.\n## Upgrade\nAct.",
                "only allowed on changed or removed",
            ),
            ("kind: security", "<!-- TODO -->", "empty body"),
            ("kind: deprecated", "Text.\n## Other", "heading `## Other`"),
            (
                "kind: fixed",
                "Text.\n## Upgrade\nDo.\n## Upgrade\nAgain.",
                "heading `## Upgrade`",
            ),
            (
                "kind: changed\nbreaking: true",
                "Text.",
                "missing `## Upgrade`",
            ),
            ("kind: removed", "Text.", "missing `## Upgrade`"),
            (
                "kind: removed",
                "Text.\n## Upgrade\n<!-- TODO -->",
                "empty `## Upgrade`",
            ),
            ("kind: removed", "## Upgrade\nAct.", "empty body"),
            ("kind: fixed", "Text.\n\n```sh\nx", "an unclosed"),
            ("kind: fixed", "Text.\n\n<!-- TODO", "an unclosed"),
            (
                "kind: removed",
                "Text.\n## Upgrade\n```sh\nx",
                "an unclosed",
            ),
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
