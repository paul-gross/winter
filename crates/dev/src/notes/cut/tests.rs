use super::*;
use std::ffi::OsString;
use winter_workspace_test_support::{
    CommitSpec, Git as FixtureGit, TempTree, snapshot, snapshot_outside_git,
};

const ADDED: &str = "---\nkind: added\n---\n\n`sample` is new.\n";
const FIXED: &str = "---\nkind: fixed\n---\n\n`--help` lists every command.\n";
const REMOVED: &str = "---\nkind: removed\n---\n\n`--old` is gone.\n\n## Upgrade\n\nUse `--new`.\n";
const BREAKING: &str = "---\nkind: changed\nbreaking: true\n---\n\n\
    `--version` prints the full version.\n\n## Upgrade\n\nAccept a prerelease suffix.\n";

// A scratch repository with the driver's dispatcher run over it.
struct Repo(TempTree);
impl Repo {
    fn new() -> Self {
        let repo = Repo(TempTree::new().unwrap());
        let root = repo.0.workspace_dir();
        FixtureGit::new(&repo.0)
            .unwrap()
            .init(&root, "main")
            .unwrap();
        repo.git(&["config", "core.abbrev", "7"]);
        repo.write("changes/README.md", "# Workspace change notes\n");
        repo
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.0.workspace_dir().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn pending(&self, id: &str, text: &str) {
        self.write(&format!("changes/unreleased/{id}.md"), text);
    }
    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.0.workspace_dir().join(path)).unwrap()
    }
    fn exists(&self, path: &str) -> bool {
        self.0.workspace_dir().join(path).exists()
    }
    fn git(&self, args: &[&str]) -> String {
        FixtureGit::new(&self.0)
            .unwrap()
            .run(&self.0.workspace_dir(), args)
            .unwrap()
    }
    // A commit with the subject, returning its abbreviated id.
    fn commit(&self, subject: &str) -> String {
        let spec = CommitSpec {
            message: subject.into(),
            ..CommitSpec::default()
        };
        let id = FixtureGit::new(&self.0)
            .unwrap()
            .commit(&self.0.workspace_dir(), &spec)
            .unwrap();
        id[..7].to_owned()
    }
    fn dev(&self, args: &[&str]) -> (u8, String) {
        let pinned = self.0.env();
        let path = |key: &str| {
            let mut variables = pinned.variables();
            variables
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_owned())
        };
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        let mut err = Vec::new();
        let code = crate::main_to(&args, &path, &self.0.workspace_dir(), &mut err);
        (code, String::from_utf8(err).unwrap())
    }
    // Cuts the release and has the note validator accept the result.
    fn cut(&self, version: &str) {
        assert_eq!(self.dev(&["notes", "cut", version]), (0, String::new()));
        assert_eq!(self.dev(&["notes", "check"]), (0, String::new()));
    }
    // A cut that fails and changes nothing, `.git` included.
    fn refuse(&self, version: &str) -> String {
        let before = snapshot(&self.0.workspace_dir());
        let (code, report) = self.dev(&["notes", "cut", version]);
        assert_eq!(code, 1, "{version}: {report}");
        assert_eq!(snapshot(&self.0.workspace_dir()), before);
        report
    }
}

#[test]
fn a_section_orders_upgrades_and_kinds_and_lists_commits_since_the_previous_stable_tag() {
    let repo = Repo::new();
    repo.commit("feat: shipped before");
    repo.git(&["tag", "v0.0.9"]);
    // The stable tag sits on a release branch that `main` does not contain.
    repo.git(&["switch", "--quiet", "-c", "release/0.1.0"]);
    repo.commit("chore(release): v0.1.0");
    repo.git(&["tag", "v0.1.0"]);
    repo.git(&["switch", "--quiet", "main"]);
    let first = repo.commit("feat: since the release");
    // Neither a candidate nor a later release bounds the list.
    repo.git(&["tag", "v0.2.0-rc.1"]);
    repo.git(&["tag", "v0.3.0"]);
    let second = repo.commit("fix: through head");
    repo.pending("a-removed", REMOVED);
    repo.pending("b-fix", FIXED);
    repo.pending("c-feature", ADDED);
    repo.pending("z-breaking", BREAKING);
    repo.cut("0.2.0");

    assert_eq!(
        repo.read("CHANGELOG.md"),
        format!(
            "# Changelog\n\n## 0.2.0\n\n### Upgrade notes\n\nAccept a prerelease suffix.\n\n\
             <!-- -->\n\nUse `--new`.\n\n### Added\n\n- `sample` is new.\n\n### Changed\n\n\
             - `--version` prints the full version.\n\n### Removed\n\n- `--old` is gone.\n\n\
             ### Fixed\n\n- `--help` lists every command.\n\n### Installing\n\n\
             See [Installation](https://github.com/c5xlabs/winter-workspace#-installation).\n\n\
             <details><summary>Commits</summary>\n\n<!-- dprint-ignore -->\n\
             - `fix: through head` ({second})\n- `feat: since the release` ({first})\n\n\
             </details>\n"
        )
    );
    assert!(!repo.exists("changes/unreleased"));
    assert_eq!(repo.read("changes/0.2.0/c-feature.md"), ADDED);
    assert_eq!(repo.read("changes/0.2.0/z-breaking.md"), BREAKING);
}

#[test]
fn without_a_stable_tag_every_commit_is_listed_literally() {
    let repo = Repo::new();
    let cases = [
        ("initial", "`initial`"),
        ("docs: name </details>", "`docs: name </details>`"),
        ("`tick` leads", "`` `tick` leads ``"),
        ("fix: ends in ``two``", "` fix: ends in ``two`` `"),
    ];
    let ids = cases.map(|(subject, _)| repo.commit(subject));
    repo.git(&["tag", "v0.1.0-rc.1"]);
    repo.cut("0.1.0");

    let changelog = repo.read("CHANGELOG.md");
    for ((_, span), id) in cases.iter().zip(&ids) {
        let line = format!("\n- {span} ({id})\n");
        assert!(changelog.contains(&line), "{line}\n{changelog}");
    }
}

#[test]
fn a_second_cut_adds_new_notes_once_and_keeps_every_other_section() {
    let repo = Repo::new();
    repo.commit("initial");
    let newer = "## 0.3.0\n\nHand  written,   kept as it is.\n\n";
    let older = "## 0.0.1\n\n* not reformatted\n";
    repo.write("CHANGELOG.md", &format!("# Changelog\n\n{newer}{older}"));
    repo.write("changes/0.0.1/earlier.md", ADDED);
    repo.pending("a-removed", REMOVED);
    repo.pending("m-feature", ADDED);
    repo.cut("0.1.0");

    repo.commit("fix: landed after the first candidate");
    repo.pending("b-breaking", BREAKING);
    // Its id sorts before that of the note the first candidate carried.
    repo.pending("c-feature", &ADDED.replace("sample", "other"));
    repo.cut("0.1.0");
    let second = repo.read("CHANGELOG.md");
    assert!(second.starts_with(&format!(
        "# Changelog\n\n{newer}## 0.1.0\n\n### Upgrade notes\n\nAccept a prerelease suffix.\n\n\
         <!-- -->\n\nUse `--new`.\n\n"
    )));
    assert!(second.contains("### Added\n\n- `other` is new.\n- `sample` is new.\n\n"));
    assert!(second.ends_with(&format!("</details>\n\n{older}")));
    for once in [
        "## 0.1.0",
        "- `--old` is gone.",
        "- `--version` prints the full version.",
        "landed after the first candidate",
    ] {
        assert_eq!(second.matches(once).count(), 1, "{once}\n{second}");
    }
    assert_eq!(repo.read("changes/0.0.1/earlier.md"), ADDED);
    assert_eq!(repo.read("changes/0.1.0/a-removed.md"), REMOVED);
    assert_eq!(repo.read("changes/0.1.0/b-breaking.md"), BREAKING);

    repo.cut("0.1.0");
    assert_eq!(repo.read("CHANGELOG.md"), second);
}

#[test]
fn an_empty_cut_records_no_user_visible_change() {
    let repo = Repo::new();
    repo.commit("initial");
    repo.write("CHANGELOG.md", "# Changelog\n\nAn introduction.\n");
    let mut expected = snapshot_outside_git(&repo.0.workspace_dir());
    repo.cut("0.1.0");
    let changelog = repo.read("CHANGELOG.md");
    assert!(
        changelog.starts_with(&format!(
            "# Changelog\n\nAn introduction.\n\n## 0.1.0\n\n{NO_CHANGE}\n\n### Installing\n"
        )),
        "{changelog}"
    );
    let mut after = snapshot_outside_git(&repo.0.workspace_dir());
    let is_changelog = |path: &std::path::PathBuf| path.ends_with("CHANGELOG.md");
    expected.retain(|path, _| !is_changelog(path));
    after.retain(|path, _| !is_changelog(path));
    assert_eq!(after, expected);
}

#[test]
fn blocks_from_separate_notes_stay_apart() {
    let repo = Repo::new();
    repo.commit("initial");
    for (id, upgrade) in [("a", "1. Stop.\n2. Start."), ("b", "Run:\n\n```sh\nx\n```")] {
        repo.pending(
            id,
            &format!(
                "---\r\nkind: removed\r\n---\r\n`{id}` did:\n\n- one\n\n## Upgrade\n\n{upgrade}"
            ),
        );
    }
    repo.cut("0.1.0");
    let changelog = repo.read("CHANGELOG.md");
    for expected in [
        "\n1. Stop.\n2. Start.\n\n<!-- -->\n\nRun:\n\n```sh\nx\n```\n\n### Removed\n",
        "\n- `a` did:\n\n  - one\n\n- `b` did:\n\n  - one\n\n### Installing\n",
    ] {
        assert!(changelog.contains(expected), "{changelog}");
    }
}

#[test]
fn a_refused_cut_writes_nothing() {
    let repo = Repo::new();
    repo.commit("initial");
    repo.pending("a-feature", ADDED);
    for version in ["0.1.0-rc.1", "v0.1.0", "0.1", "01.0.0", "0.1.0+1", "../x"] {
        let report = repo.refuse(version);
        assert!(report.contains("is not a stable version"), "{report}");
    }

    let bad = "changes/unreleased/bad.md";
    for (note, rule) in [
        ("---\nkind: added\n---\n", "empty body"),
        (
            "---\nkind: removed\n---\nGone.\n\n## Upgrade\n\n```sh\nx\n",
            "an unclosed code fence",
        ),
    ] {
        repo.write(bad, note);
        let report = repo.refuse("0.1.0");
        assert!(
            report.starts_with(&format!("notes: {bad}: {rule}")),
            "{report}"
        );
    }
    fs::remove_file(repo.0.workspace_dir().join(bad)).unwrap();

    // Another release without its section is a fault; only the one being cut is exempt.
    repo.write("changes/0.0.1/earlier.md", FIXED);
    assert!(repo.refuse("0.1.0").contains("no `## 0.0.1` section"));
}

#[test]
fn a_cut_whose_commits_cannot_be_read_writes_nothing() {
    let repo = Repo::new();
    repo.pending("a-feature", ADDED);
    // The repository has no commit yet.
    assert!(repo.refuse("0.1.0").contains("git log"));
}

#[test]
fn a_cut_makes_no_commit_tag_or_staged_change() {
    let repo = Repo::new();
    let head = repo.commit("initial");
    repo.pending("a-feature", ADDED);
    repo.cut("0.1.0");
    assert_eq!(repo.git(&["log", "--format=%h"]).trim(), head);
    assert_eq!(repo.git(&["tag"]), "");
    assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
}

#[test]
fn releases_are_ordered_by_number() {
    assert!(release_key("10.0.0") > release_key("9.99.99"));
    assert_eq!(
        splice("## 0.9.0\n", "0.10.0", "## 0.10.0\n"),
        "## 0.10.0\n\n## 0.9.0\n"
    );
    assert_eq!(
        splice("# Changelog\n\n## 0.2.0\n", "0.1.1", "## 0.1.1\n"),
        "# Changelog\n\n## 0.2.0\n\n## 0.1.1\n"
    );
}
