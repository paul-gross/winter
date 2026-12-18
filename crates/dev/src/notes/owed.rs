//! `cargo dev notes owed <base> <head>`: the change notes the commits of a range owe.
//!
//! Notes are compared between the merge base of the two revisions and `head`, so only what the
//! range would land counts. The rules are documented for contributors in `changes/README.md`.

use super::{NOTES, UNRELEASED, frontmatter, is_stable_version, split};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};

/// One broken rule, attributed to a commit.
fn line(sha: &str, subject: &str, rule: &str) -> String {
    format!("notes-owed: {sha} {subject}: {rule}")
}

struct Repository<'a> {
    /// Builds each `git` command, with the directory and environment it runs in.
    command: &'a dyn Fn() -> Command,
}

impl Repository<'_> {
    fn git<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, String> {
        let mut cmd = (self.command)();
        cmd.arg("--literal-pathspecs").args(args);
        let output = cmd
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn commit(&self, revision: &OsStr) -> Result<String, String> {
        let mut spec = OsString::from(revision);
        spec.push("^{commit}");
        let args: [&OsStr; 4] = [
            "rev-parse".as_ref(),
            "--verify".as_ref(),
            "--end-of-options".as_ref(),
            &spec,
        ];
        Ok(self.git(&args)?.trim().to_owned())
    }

    /// The paths of the notes in a commit's tree.
    fn notes(&self, rev: &str) -> Result<Vec<String>, String> {
        let paths = self.git(&["ls-tree", "-r", "-z", "--name-only", rev, "--", NOTES])?;
        Ok(paths
            .split_terminator('\0')
            .filter(|path| note(path).is_some())
            .map(str::to_owned)
            .collect())
    }

    fn text(&self, rev: &str, path: &str) -> Result<String, String> {
        self.git(&["cat-file", "blob", &format!("{rev}:{path}")])
    }

    /// `None` when the commit has no file at `path`, else the file's frontmatter lines.
    fn state(&self, rev: &str, path: &str) -> Result<Option<Option<Vec<String>>>, String> {
        if self
            .git(&["ls-tree", "-z", "--name-only", rev, "--", path])?
            .is_empty()
        {
            return Ok(None);
        }
        let text = self.text(rev, path)?;
        Ok(Some(split(&text).map(|(lines, _)| {
            lines.into_iter().map(str::to_owned).collect()
        })))
    }
}

struct Note<'a> {
    id: &'a str,
    released: bool,
}

// `changes/unreleased/<id>.md` or `changes/<X.Y.Z>/<id>.md`.
fn note(path: &str) -> Option<Note<'_>> {
    let (dir, file) = path
        .strip_prefix(NOTES)?
        .strip_prefix('/')?
        .split_once('/')?;
    let id = file.strip_suffix(".md").filter(|id| !id.contains('/'))?;
    let released = is_stable_version(dir);
    (released || dir == UNRELEASED).then_some(Note { id, released })
}

fn is_breaking_note(text: &str) -> bool {
    split(text)
        .is_some_and(|(lines, _)| frontmatter(&lines, &mut Vec::new()).breaking == Some("true"))
}

struct Commit<'a> {
    sha: &'a str,
    subject: &'a str,
    /// The values of its `Change-Note` trailers, one per line.
    change_note: &'a str,
    body: &'a str,
}

impl Commit<'_> {
    /// The type of a conventional commit subject, and whether `!` marks it breaking.
    fn kind(&self) -> Option<(&str, bool)> {
        let (prefix, _) = self.subject.split_once(':')?;
        let (prefix, bang) = match prefix.strip_suffix('!') {
            Some(prefix) => (prefix, true),
            None => (prefix, false),
        };
        let kind = match prefix.split_once('(') {
            Some((kind, scope)) => scope.ends_with(')').then_some(kind)?,
            None => prefix,
        };
        (!kind.is_empty() && kind.bytes().all(|b| b.is_ascii_alphabetic())).then_some((kind, bang))
    }

    fn owes_note(&self) -> bool {
        let user_visible = self.kind().is_some_and(|(kind, _)| {
            ["feat", "fix", "perf"]
                .iter()
                .any(|k| kind.eq_ignore_ascii_case(k))
        });
        user_visible && !self.change_note.lines().any(|value| value.trim() == "none")
    }

    fn is_breaking(&self) -> bool {
        self.kind().is_some_and(|(_, bang)| bang) || has_breaking_footer(self.body)
    }
}

/// Whether a `BREAKING CHANGE:` line opens a paragraph or follows only footer lines in it, which
/// tells a footer from wrapped prose. Git's trailer parser rejects the space in the token.
fn has_breaking_footer(body: &str) -> bool {
    let mut only_footers = true;
    for line in body.lines() {
        if line.trim().is_empty() {
            only_footers = true;
            continue;
        }
        if only_footers
            && (line.starts_with("BREAKING CHANGE:") || line.starts_with("BREAKING-CHANGE:"))
        {
            return true;
        }
        only_footers &= is_footer_line(line);
    }
    false
}

// `Token: value`, `Token #value`, or the indented continuation of one.
fn is_footer_line(line: &str) -> bool {
    line.starts_with([' ', '\t'])
        || [": ", " #"].iter().any(|separator| {
            line.split_once(separator).is_some_and(|(token, _)| {
                !token.is_empty()
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        })
}

/// One line per commit and note rule it breaks; empty when nothing is owed.
pub fn owed(root: &Path, base: &OsStr, head: &OsStr) -> Result<Vec<String>, String> {
    let command = || {
        let mut cmd = Command::new("git");
        cmd.current_dir(root);
        cmd
    };
    let repo = Repository { command: &command };
    judge(&repo, base, head)
}

fn judge(repo: &Repository<'_>, base: &OsStr, head: &OsStr) -> Result<Vec<String>, String> {
    let (base, head) = (repo.commit(base)?, repo.commit(head)?);
    let fork = repo.git(&["merge-base", &base, &head])?.trim().to_owned();
    let range = format!("{base}..{head}");

    let before = repo.notes(&fork)?;
    let known: BTreeSet<&str> = before.iter().filter_map(|p| Some(note(p)?.id)).collect();
    let (mut added, mut added_breaking) = (false, false);
    for path in repo.notes(&head)? {
        if note(&path).is_some_and(|n| !known.contains(n.id)) {
            added = true;
            added_breaking |= is_breaking_note(&repo.text(&head, &path)?);
        }
    }

    let mut failures = Vec::new();
    let log = repo.git(&[
        "log",
        "--no-show-signature",
        "--reverse",
        "--topo-order",
        "-z",
        "--format=%h%x00%s%x00%(trailers:key=Change-Note,valueonly)%x00%b",
        &range,
    ])?;
    let fields: Vec<&str> = log.split('\0').collect();
    for &[sha, subject, change_note, body] in fields.as_chunks().0 {
        let commit = Commit {
            sha,
            subject,
            change_note,
            body,
        };
        if !added && commit.owes_note() {
            failures.push(line(
                commit.sha,
                commit.subject,
                "owes a change note: the range adds none; add changes/unreleased/<id>.md, or the \
                 trailer `Change-Note: none` in a last paragraph of only `Key: value` lines",
            ));
        }
        if !added_breaking && commit.is_breaking() {
            failures.push(line(
                commit.sha,
                commit.subject,
                "owes a `breaking: true` change note: the range adds none",
            ));
        }
    }

    for path in &before {
        if !note(path).is_some_and(|n| n.released) {
            continue;
        }
        let rule = match (repo.state(&fork, path)?, repo.state(&head, path)?) {
            (_, None) => format!("released note {path} is deleted, renamed or moved"),
            (before, after) if before != after => {
                format!("released note {path} has changed frontmatter")
            }
            _ => continue,
        };
        let (sha, subject) = culprit(repo, &range, &head, path)?;
        failures.push(line(&sha, &subject, &rule));
    }
    Ok(failures)
}

/// The newest commit of the range whose released note at `path` differs, in presence or
/// frontmatter, from that of every parent; `head` if none does.
fn culprit(
    repo: &Repository<'_>,
    range: &str,
    head: &str,
    path: &str,
) -> Result<(String, String), String> {
    let log = repo.git(&[
        "log",
        "--no-show-signature",
        "--full-history",
        "--topo-order",
        "-z",
        "--format=%h%x00%P%x00%s",
        range,
        "--",
        path,
    ])?;
    let fields: Vec<&str> = log.split('\0').collect();
    'commits: for &[sha, parents, subject] in fields.as_chunks().0 {
        let state = repo.state(sha, path)?;
        for parent in parents.split_whitespace() {
            if repo.state(parent, path)? == state {
                continue 'commits;
            }
        }
        return Ok((sha.to_owned(), subject.to_owned()));
    }
    let log = repo.git(&[
        "log",
        "--no-show-signature",
        "-1",
        "--format=%h%x00%s",
        head,
    ])?;
    let (sha, subject) = log
        .trim_end_matches('\n')
        .split_once('\0')
        .ok_or("unreadable git log")?;
    Ok((sha.to_owned(), subject.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const PLAIN: &str = "---\nkind: added\n---\n\n`winter sample` is new.\n";
    const NOT_BREAKING: &str = "---\nkind: changed\nbreaking: false\n---\n\n`winter` changed.\n";
    const BREAKING: &str =
        "---\nkind: changed\nbreaking: true\n---\n\n`winter` changed.\n\n## Upgrade\n\nAct.\n";
    const RELEASED: &str = "changes/0.1.0/first.md";
    const NEW: &str = "changes/unreleased/new.md";
    const NO_NOTE: &str = "owes a change note: the range adds none; add changes/unreleased/<id>.md, \
                           or the trailer `Change-Note: none` in a last paragraph of only \
                           `Key: value` lines";
    const NO_BREAKING: &str = "owes a `breaking: true` change note: the range adds none";

    /// A repository whose base commit holds one released note. Every `git` run against it, the
    /// subject's included, takes nothing but `PATH` from the test process, so neither a hook's
    /// `GIT_DIR` nor the operator's configuration reaches it.
    struct Fixture {
        dir: tempfile::TempDir,
        base: String,
    }

    impl Fixture {
        fn new() -> Self {
            let mut fixture = Fixture {
                dir: tempfile::tempdir().unwrap(),
                base: String::new(),
            };
            fs::create_dir(fixture.repo()).unwrap();
            fixture.git(&["init", "--quiet", "--template=", "--initial-branch=main"]);
            fixture.write(RELEASED, PLAIN);
            fixture.commit("chore: release 0.1.0");
            fixture.base = fixture.head();
            fixture
        }
        fn repo(&self) -> PathBuf {
            self.dir.path().join("repo")
        }
        fn command(&self) -> Command {
            let mut cmd = Command::new("git");
            cmd.current_dir(self.repo())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", self.dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Fixture")
                .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
                .env("GIT_COMMITTER_NAME", "Fixture")
                .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
            cmd
        }
        fn git(&self, args: &[&str]) -> String {
            let mut cmd = self.command();
            cmd.args(args);
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }
        fn judge(&self, base: &str) -> Result<Vec<String>, String> {
            let command = || self.command();
            let repo = Repository { command: &command };
            judge(&repo, base.as_ref(), "HEAD".as_ref())
        }
        fn write(&self, path: &str, text: &str) {
            let path = self.repo().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fn commit(&self, message: &str) -> String {
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "--allow-empty", "-m", message]);
            self.git(&["log", "-1", "--format=%h"])
        }
        fn head(&self) -> String {
            self.git(&["rev-parse", "HEAD"])
        }
        fn owed(&self) -> Vec<String> {
            self.judge(&self.base).unwrap()
        }
    }

    // The failures of a single commit that writes `files`.
    fn commit(message: &str, files: &[(&str, &str)]) -> (String, Vec<String>) {
        let fixture = Fixture::new();
        for (path, text) in files {
            fixture.write(path, text);
        }
        let sha = fixture.commit(message);
        (sha, fixture.owed())
    }

    #[test]
    fn feat_fix_and_perf_owe_a_note() {
        for subject in ["feat: a", "fix(cli): b", "perf: c", "Feat(cli): d"] {
            let (sha, failures) = commit(subject, &[]);
            assert_eq!(failures, [line(&sha, subject, NO_NOTE)]);
            let (_, failures) = commit(subject, &[(NEW, PLAIN)]);
            assert_eq!(failures, Vec::<String>::new(), "{subject}");
        }
    }

    #[test]
    fn the_change_note_none_trailer_waives_the_note() {
        for message in [
            "fix: a\n\nChange-Note: none",
            "fix: a\n\nBody.\n\nChange-Note: none\nCo-Authored-By: A <a@example.invalid>",
        ] {
            assert_eq!(commit(message, &[]).1, Vec::<String>::new(), "{message:?}");
        }
        for message in [
            "fix: a\n\nChange-Note: later",
            "fix: a\n\nChange-Note: none\n\nA closing paragraph.",
            "fix: a\n\nChange-Note: none\nCloses #1",
        ] {
            assert_eq!(commit(message, &[]).1.len(), 1, "{message:?}");
        }
    }

    #[test]
    fn a_breaking_commit_owes_a_breaking_note() {
        for message in [
            "feat!: a",
            "refactor(cli)!: a",
            "chore: a\n\nBREAKING CHANGE: gone",
            "chore: a\n\nBREAKING-CHANGE: gone",
        ] {
            let subject = message.lines().next().unwrap();
            let (sha, failures) = commit(message, &[(NEW, NOT_BREAKING)]);
            assert_eq!(failures, [line(&sha, subject, NO_BREAKING)], "{message:?}");
            let (_, failures) = commit(message, &[(NEW, BREAKING)]);
            assert_eq!(failures, Vec::<String>::new(), "{message:?}");
        }
        let (sha, failures) = commit("feat!: a\n\nChange-Note: none", &[]);
        assert_eq!(failures, [line(&sha, "feat!: a", NO_BREAKING)]);
    }

    #[test]
    fn a_breaking_change_footer_is_told_from_prose() {
        for body in [
            "BREAKING CHANGE: gone",
            "Body.\n\nBREAKING CHANGE: gone\nover two lines.",
            "Body.\n\nCloses #1\nReviewed-by: A\n  and B\nBREAKING CHANGE: gone",
            "BREAKING CHANGE: gone\n\nCloses #1\n\nCo-Authored-By: A <a@example.invalid>",
        ] {
            assert!(has_breaking_footer(body), "{body:?}");
        }
        for body in [
            "A commit is breaking when it has a\nBREAKING CHANGE: footer.",
            "Body.\n\n  BREAKING CHANGE: quoted",
            "Breaking change: lower case",
        ] {
            assert!(!has_breaking_footer(body), "{body:?}");
        }
        let prose = "docs: a\n\nA commit is breaking when it has a\nBREAKING CHANGE: footer.";
        assert_eq!(commit(prose, &[]).1, Vec::<String>::new());
    }

    #[test]
    fn other_commits_owe_nothing() {
        let fixture = Fixture::new();
        for subject in [
            "docs: a",
            "test(cli): b",
            "[RELEASE] Add a gate",
            "feature: c",
            "Merge branch 'main'",
        ] {
            fixture.commit(subject);
        }
        assert_eq!(fixture.owed(), Vec::<String>::new());
    }

    #[test]
    fn only_a_note_the_range_adds_counts() {
        // Editing a note the base already has adds none.
        let mut fixture = Fixture::new();
        fixture.write(NEW, PLAIN);
        fixture.commit("docs: a note");
        fixture.base = fixture.head();
        fixture.write(NEW, NOT_BREAKING);
        fixture.commit("fix: a");
        assert_eq!(fixture.owed().len(), 1);
        // Nor does releasing it, which keeps its id.
        fs::remove_file(fixture.repo().join(NEW)).unwrap();
        fixture.write("changes/0.2.0/new.md", NOT_BREAKING);
        fixture.commit("chore: release 0.2.0");
        assert_eq!(fixture.owed().len(), 1);
        // A note added and removed again lands nothing.
        fixture.write("changes/unreleased/brief.md", PLAIN);
        fixture.commit("docs: add");
        fs::remove_file(fixture.repo().join("changes/unreleased/brief.md")).unwrap();
        fixture.commit("docs: drop");
        assert_eq!(fixture.owed().len(), 1);
    }

    #[test]
    fn the_base_branch_moving_on_adds_nothing_to_the_range() {
        let mut fixture = Fixture::new();
        fixture.git(&["switch", "--quiet", "-c", "topic"]);
        let sha = fixture.commit("fix: a");
        fixture.git(&["switch", "--quiet", "main"]);
        fixture.write("changes/unreleased/other.md", PLAIN);
        fixture.write("changes/0.2.0/second.md", PLAIN);
        fixture.commit("feat: other");
        fixture.base = fixture.head();
        fixture.git(&["switch", "--quiet", "topic"]);
        assert_eq!(fixture.owed(), [line(&sha, "fix: a", NO_NOTE)]);
    }

    #[test]
    fn released_frontmatter_and_paths_are_frozen() {
        let changed = format!("released note {RELEASED} has changed frontmatter");
        let gone = format!("released note {RELEASED} is deleted, renamed or moved");
        let edited = PLAIN.replace("kind: added", "kind: fixed");
        let (sha, failures) = commit("docs: edit", &[(RELEASED, &edited)]);
        assert_eq!(failures, [line(&sha, "docs: edit", &changed)]);
        let (sha, failures) = commit("docs: strip", &[(RELEASED, "Text.\n")]);
        assert_eq!(failures, [line(&sha, "docs: strip", &changed)]);

        for target in [
            Some("changes/0.1.0/renamed.md"),
            Some("changes/0.2.0/first.md"),
            Some("changes/unreleased/first.md"),
            None,
        ] {
            let fixture = Fixture::new();
            fs::remove_file(fixture.repo().join(RELEASED)).unwrap();
            if let Some(target) = target {
                fixture.write(target, PLAIN);
            }
            let sha = fixture.commit("docs: move");
            fixture.commit("docs: later");
            assert_eq!(
                fixture.owed(),
                [line(&sha, "docs: move", &gone)],
                "{target:?}"
            );
        }
    }

    #[test]
    fn a_released_body_may_be_corrected() {
        let corrected = PLAIN.replace("is new", "is now available");
        let (_, failures) = commit("docs: correct", &[(RELEASED, &corrected)]);
        assert_eq!(failures, Vec::<String>::new());
    }

    #[test]
    fn the_commit_that_changed_the_frontmatter_is_named() {
        let fixture = Fixture::new();
        fixture.git(&["switch", "--quiet", "-c", "topic"]);
        let edited = PLAIN.replace("kind: added", "kind: fixed");
        fixture.write(RELEASED, &edited);
        let sha = fixture.commit("docs: edit");
        fixture.write(RELEASED, &edited.replace("is new", "is here"));
        fixture.commit("docs: body");
        fixture.git(&["switch", "--quiet", "main"]);
        fixture.write("unrelated", "x");
        fixture.commit("docs: unrelated");
        fixture.git(&["switch", "--quiet", "topic"]);
        fixture.git(&["merge", "--quiet", "--no-edit", "main"]);
        let rule = format!("released note {RELEASED} has changed frontmatter");
        assert_eq!(fixture.owed(), [line(&sha, "docs: edit", &rule)]);
    }

    #[test]
    fn an_unknown_revision_is_an_error_not_a_pass() {
        let fixture = Fixture::new();
        for revision in ["missing", "--all"] {
            let result = fixture.judge(revision);
            assert!(result.is_err(), "{revision}: {result:?}");
        }
    }
}
