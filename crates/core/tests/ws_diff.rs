//! `ws diff`: the changes each mode reads from the worktrees of a fixture workspace, and what is written of them.

use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, RepoMessage, SelectionError, Termination};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const CONFIG: &str = "\
env_aliases = [\"alpha\", \"beta\"]

[[project_repository]]
name = \"api\"

[[project_repository]]
name = \"web\"
";

const BINARY: &[u8] = b"\0\x01\x02";

/// A workspace of the projects of `CONFIG`, each with a clean worktree in `alpha` and in `beta` that holds the
/// files `a`, `b`, `two words`, and the binary `blob`.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let seed = CommitSpec {
            message: "seed".to_owned(),
            files: [
                ("a", &b"one\n"[..]),
                ("b", b"one\n"),
                ("two words", b"one\n"),
            ]
            .into_iter()
            .chain([("blob", BINARY)])
            .map(|(name, content)| (name.to_owned(), content.to_vec()))
            .collect(),
            ..CommitSpec::default()
        };
        let mut builder = WorkspaceBuilder::new(&tree).config(CONFIG);
        for project in ["api", "web"] {
            builder = builder
                .remote(project, vec![seed.clone()])
                .project(project)
                .env_worktree("alpha", project)
                .env_worktree("beta", project);
        }
        let root = builder.build().expect("a workspace").root;
        Self { tree, root }
    }

    fn diff(&self, args: &[&str]) -> Ended {
        InProcess::new(&[&["ws", "diff"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
            .run()
    }

    fn git(&self, directory: &str, args: &[&str]) -> String {
        let git = Git::new(&self.tree).expect("git");
        git.run(&self.root.join(directory), args)
            .expect("a git call")
    }

    fn write(&self, file: &str, content: &[u8]) {
        std::fs::write(self.root.join(file), content).expect("a written file");
    }

    fn commit(&self, worktree: &str, file: &str, content: &[u8]) {
        let git = Git::new(&self.tree).expect("git");
        let spec = CommitSpec {
            message: format!("change {file}"),
            files: vec![(file.to_owned(), content.to_vec())],
            ..CommitSpec::default()
        };
        git.commit(&self.root.join(worktree), &spec)
            .expect("a commit");
    }
}

#[track_caller]
fn written(ended: &Ended) -> &str {
    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}: {}",
        ended.termination,
        ended.stderr
    );
    assert_eq!(ended.stderr, "");
    &ended.stdout
}

fn counted(name: &str, files: u64, insertions: u64, deletions: u64) -> Value {
    json!({"name": name, "files_changed": files, "insertions": insertions, "deletions": deletions})
}

#[test]
fn each_change_appears_in_its_mode_alone_and_an_untracked_file_in_none() {
    let fixture = Fixture::new();
    fixture.commit("alpha/api", "a", b"committed\n");
    fixture.write("alpha/api/b", b"staged\n");
    fixture.git("alpha/api", &["add", "b"]);
    fixture.write("alpha/api/two words", b"unstaged\n");
    fixture.write("alpha/api/untracked", b"untracked\n");

    let cases: [(&[&str], &str, &str); 3] = [
        (&[], "two words", "+unstaged"),
        (&["--staged"], "b", "+staged"),
        (&["--branch"], "a", "+committed"),
    ];
    for (flags, file, added) in cases {
        let ended = fixture.diff(flags);
        let text = written(&ended);

        let header = if flags == ["--branch"] {
            "=== api (+1 commit) ===\n"
        } else {
            "=== api ===\n"
        };
        assert!(text.starts_with(header), "{flags:?}: {text}");
        assert!(
            text.contains(&format!("diff --git a/api/{file} b/api/{file}\n")),
            "{flags:?}: {text}"
        );
        assert!(text.contains(added), "{flags:?}: {text}");
        assert_eq!(text.matches("diff --git").count(), 1, "{flags:?}: {text}");
        assert!(!text.contains("untracked"), "{flags:?}: {text}");
    }
}

#[test]
fn nothing_changed_writes_nothing() {
    let fixture = Fixture::new();

    for flags in [&[][..], &["--staged"], &["--branch"]] {
        assert_eq!(written(&fixture.diff(flags)), "", "{flags:?}");
    }
}

#[test]
fn the_diffs_of_two_repositories_apply_from_the_environment_directory_of_a_clean_copy() {
    let fixture = Fixture::new();
    fixture.write("alpha/api/a", b"api\n");
    fixture.write("alpha/api/two words", b"spaced\n");
    fixture.write("alpha/web/b", b"web");

    let ended = fixture.diff(&["alpha", "--no-headers"]);
    let patch = written(&ended);

    assert!(patch.starts_with("diff --git a/api/a b/api/a\n"), "{patch}");
    assert!(!patch.contains("==="), "{patch}");
    fixture.write("alpha.patch", patch.as_bytes());
    fixture.git("beta", &["apply", "../alpha.patch"]);
    for (file, content) in [
        ("api/a", "api\n"),
        ("api/two words", "spaced\n"),
        ("web/b", "web"),
    ] {
        let applied = std::fs::read_to_string(fixture.root.join("beta").join(file));
        assert_eq!(applied.expect("a file"), content, "{file}");
    }
}

#[test]
fn a_name_with_a_space_is_counted_and_a_binary_change_counts_no_line() {
    let fixture = Fixture::new();
    fixture.write("alpha/api/two words", b"two\nthree\n");
    fixture.write("alpha/web/blob", b"\0\x03");

    let document = fixture.diff(&["alpha", "--json"]).document("ws diff");

    assert_eq!(
        document["results"],
        json!([{"env": "alpha", "repos": [counted("api", 1, 2, 1), counted("web", 1, 0, 0)]}])
    );
}

#[test]
fn the_document_names_the_patterns_the_mode_the_results_and_an_absent_worktree() {
    let fixture = Fixture::new();
    fixture.commit("alpha/web", "a", b"changed\n");
    fixture.commit("beta/web", "b", b"changed\n");
    std::fs::remove_dir_all(fixture.root.join("alpha/api")).expect("a removal");

    let ended = fixture.diff(&["--branch", "--json"]);

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    assert_eq!(
        ended.stderr,
        "warning: alpha/api — missing on disk (run `winter ws init alpha`)\n"
    );
    let document: Value = serde_json::from_str(&ended.stdout).expect("a document");
    assert_eq!(
        document,
        json!({
            "patterns": ["*/*"],
            "mode": "branch",
            "results": [
                {"env": "alpha", "repos": [counted("web", 1, 1, 1)]},
                {"env": "beta", "repos": [counted("web", 1, 1, 1)]},
            ],
            "missing": [{"env": "alpha", "repo": "api", "reason": "absent"}],
        })
    );
}

#[test]
fn more_than_one_environment_are_named_above_their_repositories() {
    let fixture = Fixture::new();
    fixture.write("alpha/api/a", b"changed\n");
    fixture.write("beta/web/a", b"changed\n");

    let ended = fixture.diff(&[]);
    let text = written(&ended);

    assert!(
        text.starts_with("alpha\n=== api ===\ndiff --git "),
        "{text}"
    );
    assert!(
        text.contains("+changed\n\nbeta\n=== web ===\ndiff --git "),
        "{text}"
    );
}

#[test]
fn a_branch_diff_with_no_main_of_origin_fails_with_nothing_on_stdout() {
    let fixture = Fixture::new();
    fixture.commit("alpha/api", "a", b"changed\n");
    fixture.git(
        "alpha/web",
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );

    let ended = fixture.diff(&["alpha", "--branch"]);

    assert_eq!(ended.stdout, "");
    assert_eq!(ended.termination.exit_code(), 1);
    let Termination::Repo(error) = ended.termination else {
        panic!("{:?}", ended.termination);
    };
    assert!(
        matches!(&error.message, RepoMessage::GitFailure { repo, .. } if repo == "web"),
        "{error}"
    );
    assert_eq!(error.to_string(), "diff failed for web");
}

#[test]
fn both_modes_or_an_unknown_environment_are_refused() {
    let fixture = Fixture::new();

    let both = fixture
        .diff(&["--staged", "--branch"])
        .wrote_nothing(1, "both modes");
    let unknown = fixture.diff(&["nope"]).wrote_nothing(1, "an unknown env");

    assert!(
        matches!(
            &both,
            Termination::Command(error)
                if matches!(**error, CommandError::Selection(SelectionError::StagedWithBranch))
        ),
        "{both:?}"
    );
    assert!(
        matches!(
            &unknown,
            Termination::Command(error)
                if matches!(**error, CommandError::Selection(SelectionError::UnknownEnv { .. }))
        ),
        "{unknown:?}"
    );
}
