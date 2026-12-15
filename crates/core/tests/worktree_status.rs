//! The probe of one worktree, run against the host's git in fixture repositories.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use winter_workspace_core::REPO_ATTRIBUTE;

use winter_workspace_core::{
    CommandTracer, GitFailure, GitOperation, HeadIdentity, OsFiles, OsPrograms, PinPorts, Probed,
    RepoMessage, WorktreeRow, probe,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/spans.rs"]
#[allow(dead_code)]
mod spans;
use spans::Spans;

#[path = "support/failures.rs"]
mod failures;
#[path = "support/programs.rs"]
mod programs;
use failures::failed_operation;
#[path = "support/failed_spans.rs"]
mod failed_spans;
use failed_spans::Failures;

struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    clone: PathBuf,
}

fn commit(message: &str, file: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(file.to_owned(), format!("{message}\n").into_bytes())],
        ..CommitSpec::default()
    }
}

/// A clone of a remote that has `main` alone, with `main` tracking `origin/main`.
fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let git = Git::new(&tree).expect("git");
    git.bare_remote("origin", "main", &[commit("one", "a.txt")])
        .expect("a remote");
    let clone = tree.root().join("clone");
    git.clone_remote("origin", &clone).expect("a clone");
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        programs,
        clone,
    }
}

impl Fixture {
    fn git(&self, args: &[&str]) -> String {
        let git = Git::new(&self.tree).expect("git");
        let output = git.run(&self.clone, args).expect("git output");
        output.trim_end().to_owned()
    }

    fn commit(&self, message: &str, file: &str) {
        let git = Git::new(&self.tree).expect("git");
        git.commit(&self.clone, &commit(message, file))
            .expect("a commit");
    }

    fn write(&self, file: &str, content: &str) {
        std::fs::write(self.clone.join(file), content).expect("a file");
    }

    fn probe_with(
        &self,
        main: &str,
        pinned: bool,
        tracer: &dyn CommandTracer,
    ) -> Result<Probed, GitFailure> {
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &self.programs,
            tracer,
        };
        probe(&ports, "api", &self.clone, main, pinned)
    }

    fn probe_against(&self, main: &str, spans: &Spans) -> Result<Probed, GitFailure> {
        self.probe_with(main, false, spans)
    }

    fn probed(&self) -> Probed {
        self.probe_against("main", &Spans::default())
            .expect("a probe")
    }

    fn row(&self) -> WorktreeRow {
        self.probed().row
    }
}

/// The staged, unstaged, untracked, and dirty counts of `row`.
fn changes(row: &WorktreeRow) -> (u64, u64, u64, u64) {
    (row.staged, row.unstaged, row.untracked, row.dirty)
}

/// The tracking counts of `row`, ahead then behind, and whether they were counted.
fn tracked(row: &WorktreeRow) -> (u64, u64, bool) {
    (
        row.tracking_ahead,
        row.tracking_behind,
        row.tracking_ref_present,
    )
}

#[test]
fn a_clean_worktree_at_its_main_branch_has_zeros_and_no_subject() {
    let f = fixture();

    let probed = f.probed();
    let head = f.git(&["rev-parse", "HEAD"]).trim().as_bytes().to_vec();

    assert_eq!(
        probed,
        Probed {
            unborn: false,
            identity: HeadIdentity {
                branch: Some(b"main".to_vec()),
                upstream: Some(b"origin/main".to_vec()),
                head: Some(head),
            },
            row: WorktreeRow {
                repo: "api".to_owned(),
                branch: Some("main".to_owned()),
                upstream: Some("origin/main".to_owned()),
                ahead: 0,
                behind: 0,
                tracking_ahead: 0,
                tracking_behind: 0,
                tracking_ref_present: true,
                staged: 0,
                unstaged: 0,
                untracked: 0,
                dirty: 0,
                last_commit_subject: None,
                pinned: false,
                main_branch: "main".to_owned(),
                nested: None,
            },
        }
    );
}

#[test]
fn a_file_name_with_a_space_a_newline_and_a_tab_is_counted_once() {
    let name = "a b\nc\td.txt";
    let f = fixture();
    f.write(name, "new\n");

    assert_eq!(changes(&f.row()), (0, 0, 1, 1), "untracked");

    f.git(&["add", "--all"]);
    assert_eq!(changes(&f.row()), (1, 0, 0, 1), "staged");
}

#[test]
fn a_rename_counts_one_staged_path() {
    let f = fixture();
    f.git(&["mv", "a.txt", "new name.txt"]);

    assert_eq!(changes(&f.row()), (1, 0, 0, 1));
}

#[test]
fn a_partly_staged_file_counts_once_in_staged_unstaged_and_dirty() {
    let f = fixture();
    f.write("a.txt", "staged\n");
    f.git(&["add", "a.txt"]);
    f.write("a.txt", "and then more\n");

    assert_eq!(changes(&f.row()), (1, 1, 0, 1));
}

#[test]
fn an_unmerged_path_counts_in_staged_and_unstaged() {
    let f = fixture();
    f.git(&["switch", "--quiet", "-c", "other"]);
    f.commit("theirs", "a.txt");
    f.git(&["switch", "--quiet", "main"]);
    f.commit("ours", "a.txt");
    let git = Git::new(&f.tree).expect("git");
    git.run(&f.clone, &["merge", "other"])
        .expect_err("a conflict");

    assert_eq!(changes(&f.row()), (1, 1, 0, 1));
}

#[test]
fn a_detached_worktree_has_no_branch() {
    let f = fixture();
    f.git(&["switch", "--quiet", "--detach"]);

    let row = f.row();

    assert_eq!(row.branch, None);
    assert_eq!(row.upstream, None);
    assert_eq!(tracked(&row), (0, 0, false));
}

#[test]
fn an_upstream_that_was_not_fetched_is_set_with_no_tracking_ref() {
    let f = fixture();
    f.git(&["switch", "--quiet", "--no-track", "-c", "topic"]);
    f.git(&["config", "branch.topic.remote", "origin"]);
    f.git(&["config", "branch.topic.merge", "refs/heads/topic"]);
    f.commit("two", "b.txt");

    let row = f.row();

    assert_eq!(row.upstream.as_deref(), Some("origin/topic"));
    assert_eq!(tracked(&row), (0, 0, false));
}

#[test]
fn a_fetched_upstream_has_its_counts_apart_from_those_of_the_main_branch() {
    let f = fixture();
    f.git(&["switch", "--quiet", "--no-track", "-c", "topic"]);
    f.commit("two", "b.txt");
    f.git(&["push", "--quiet", "--set-upstream", "origin", "topic"]);
    f.commit("three", "c.txt");
    f.commit("four", "d.txt");
    let git = Git::new(&f.tree).expect("git");
    git.push_to_remote(
        "origin",
        &CommitSpec {
            branch: Some("topic".to_owned()),
            ..commit("theirs", "e.txt")
        },
    )
    .expect("a commit made elsewhere");
    f.git(&["fetch", "--quiet", "origin"]);

    let row = f.row();

    assert_eq!(row.upstream.as_deref(), Some("origin/topic"));
    assert_eq!(tracked(&row), (2, 1, true));
    assert_eq!((row.ahead, row.behind), (3, 0));
}

#[test]
fn ahead_and_behind_are_those_of_the_main_branch_and_the_subject_is_of_the_tip() {
    let f = fixture();
    let git = Git::new(&f.tree).expect("git");
    git.push_to_remote("origin", &commit("theirs", "b.txt"))
        .expect("a commit made elsewhere");
    f.git(&["fetch", "--quiet", "origin"]);
    f.commit("two", "c.txt");
    f.commit("  three of them  ", "d.txt");

    let row = f.row();

    assert_eq!((row.ahead, row.behind), (2, 1));
    assert_eq!(row.last_commit_subject.as_deref(), Some("three of them"));
}

#[test]
fn a_worktree_that_is_only_behind_has_no_subject() {
    let f = fixture();
    let git = Git::new(&f.tree).expect("git");
    git.push_to_remote("origin", &commit("theirs", "b.txt"))
        .expect("a commit made elsewhere");
    f.git(&["fetch", "--quiet", "origin"]);

    let row = f.row();

    assert_eq!((row.ahead, row.behind), (0, 1));
    assert_eq!(row.last_commit_subject, None);
}

#[test]
fn a_main_branch_that_is_empty_or_does_not_resolve_gives_zeros() {
    let f = fixture();
    f.commit("two", "b.txt");

    for main in ["", "absent"] {
        let row = f
            .probe_against(main, &Spans::default())
            .expect("a probe")
            .row;

        assert_eq!((row.ahead, row.behind), (0, 0), "{main:?}");
        assert_eq!(row.last_commit_subject, None, "{main:?}");
        assert_eq!(row.main_branch, main);
    }
}

#[test]
fn a_count_that_fails_against_a_main_branch_that_resolves_is_a_repo_error() {
    let f = fixture();
    // A ref that resolves to a blob, which no history can be counted against.
    let blob = f.git(&["rev-parse", "HEAD:a.txt"]);
    f.git(&["update-ref", "refs/remotes/origin/broken", &blob]);

    let answer = f.probe_against("broken", &Spans::default());

    assert_eq!(failed_operation(answer), GitOperation::MainAheadBehindProbe);
}

#[test]
fn a_location_git_cannot_read_the_status_of_is_a_repo_error() {
    let f = fixture();
    std::fs::write(f.clone.join(".git/index"), b"not an index").expect("a broken index");

    match f.probe_against("main", &Spans::default()) {
        Err(GitFailure::Repo(error)) => assert_eq!(
            error.message,
            RepoMessage::GitFailure {
                operation: GitOperation::StatusProbe,
                repo: "api".to_owned(),
            }
        ),
        other => panic!("no repo error: {other:?}"),
    }
}

#[test]
fn an_unborn_worktree_is_marked_and_counts_nothing_against_the_main_branch() {
    let f = fixture();
    // `origin/main` resolves and `HEAD` does not: a count between them would fail.
    f.git(&["switch", "--quiet", "--orphan", "fresh"]);
    f.write("new.txt", "new\n");

    let probed = f.probed();

    assert!(probed.unborn);
    assert_eq!(probed.row.branch.as_deref(), Some("fresh"));
    assert_eq!((probed.row.ahead, probed.row.behind), (0, 0));
    assert_eq!(probed.row.last_commit_subject, None);
    assert_eq!(changes(&probed.row), (0, 0, 1, 1));
}

#[test]
fn one_status_span_covers_the_probe() {
    let f = fixture();
    f.commit("two", "b.txt");
    let spans = Spans::default();

    f.probe_against("main", &spans).expect("a probe");

    assert_eq!(
        *spans.0.lock().expect("the spans"),
        [(
            "git status".to_owned(),
            vec![(REPO_ATTRIBUTE.to_owned(), "api".to_owned())]
        )]
    );
}

#[test]
fn a_pinned_worktree_is_carried_into_the_row() {
    let f = fixture();

    let probed = f
        .probe_with("main", true, &Spans::default())
        .expect("a probe");

    assert!(probed.row.pinned);
}

#[test]
fn a_probe_that_ends_in_a_repo_error_marks_its_span() {
    let f = fixture();
    let failures = Failures::default();
    f.probe_with("main", false, &failures).expect("a probe");
    assert!(failures.0.lock().expect("the failures").is_empty());

    std::fs::write(f.clone.join(".git/index"), b"not an index").expect("a broken index");
    let answer = f.probe_with("main", false, &failures);

    assert_eq!(failed_operation(answer), GitOperation::StatusProbe);
    assert_eq!(
        *failures.0.lock().expect("the failures"),
        [("git status".to_owned(), "RepoError".to_owned())]
    );
}

#[test]
fn the_subject_holds_no_signature_text_where_git_shows_signatures() {
    let f = fixture();
    // Signs with a fixed block, and writes a line of its own when asked to verify one.
    let gpg = f.tree.root().join("bin/stub-gpg");
    let script = "#!/bin/sh\n\
        case \"$*\" in *--verify*) echo 'stub verification' >&2; exit 1 ;; esac\n\
        cat >/dev/null\n\
        printf '%s\\n' '-----BEGIN PGP SIGNATURE-----' '' 'stub' '-----END PGP SIGNATURE-----'\n\
        echo '[GNUPG:] SIG_CREATED ' >&2\n";
    std::fs::write(&gpg, script).expect("the stand-in");
    std::fs::set_permissions(&gpg, std::fs::Permissions::from_mode(0o755)).expect("a mode");
    f.git(&["config", "gpg.program", gpg.to_str().expect("a path")]);
    f.git(&["commit", "--quiet", "--allow-empty", "-S", "-m", "signed"]);
    f.git(&["config", "log.showSignature", "true"]);
    assert!(
        f.git(&["log", "-1", "--format=%s"])
            .contains("stub verification"),
        "git shows the signature unasked"
    );

    assert_eq!(f.row().last_commit_subject.as_deref(), Some("signed"));
}

#[test]
fn a_file_named_head_does_not_hide_the_subject() {
    let f = fixture();
    f.commit("two", "HEAD");

    assert_eq!(f.row().last_commit_subject.as_deref(), Some("two"));
}
