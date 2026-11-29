//! `integrate` against the host's git in fixture repositories.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use winter_workspace_core::{
    AutostashStep, Call, Diagnostics, Exit, Fallback, Finished, GitFailure, GitOperation,
    Integrated, Log, OsFiles, OsPrograms, PinPorts, RepoError, RepoMessage, RunPrograms, integrate,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/programs.rs"]
mod programs;
#[path = "support/spans.rs"]
mod spans;
use spans::Spans;

const REPO: &str = "api";
const TARGET: &str = "target";

/// A fault the programs of a test put in the way of one call.
#[derive(Default)]
enum Fault {
    #[default]
    None,
    /// The git directory loses its write access once the merge or rebase onto the target has returned.
    NoAbort(PathBuf),
    /// `git rev-list --count` of a range that starts as given exits non-zero.
    NoCount(&'static str),
}

/// The programs of the operating system under the pinned environment, with at most one fault.
struct Faulty {
    programs: OsPrograms,
    fault: Mutex<Fault>,
}

impl RunPrograms for Faulty {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<&str> = call
            .args
            .iter()
            .copied()
            .filter_map(OsStr::to_str)
            .collect();
        let fault = self.fault.lock().expect("the fault");
        if let Fault::NoCount(start) = *fault
            && let ["rev-list", "--count", range] = args[..]
            && range.starts_with(start)
        {
            return Ok(Finished {
                exit: Exit::Code(128),
                stdout: Vec::new(),
                stderr: b"fatal: no count\n".to_vec(),
            });
        }
        let finished = self.programs.run(call)?;
        if let Fault::NoAbort(git_dir) = &*fault
            && matches!(args[..], ["merge" | "rebase", TARGET])
        {
            fs::set_permissions(git_dir, fs::Permissions::from_mode(0o555))?;
        }
        Ok(finished)
    }
}

/// Gives a directory its write access back when dropped, so the tree can be removed.
struct Writable(PathBuf);

impl Drop for Writable {
    fn drop(&mut self) {
        // A directory that is gone needs nothing.
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

/// A repository on `main` at one commit holding `a.txt`, and the branch `target` at the same commit.
struct Fixture {
    tree: TempTree,
    repo: PathBuf,
    programs: Faulty,
    spans: Spans,
    ran: Cell<bool>,
}

fn commit(branch: &str, file: &str, content: &str) -> CommitSpec {
    CommitSpec {
        message: format!("{file} on {branch}"),
        files: vec![(file.to_owned(), content.as_bytes().to_vec())],
        branch: Some(branch.to_owned()),
        ..CommitSpec::default()
    }
}

fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let git = Git::new(&tree).expect("git");
    let repo = tree.root().join("repo");
    git.init(&repo, "main").expect("a repository");
    git.commit(&repo, &commit("main", "a.txt", "one\n"))
        .expect("a commit");
    git.run(&repo, &["branch", TARGET]).expect("a branch");
    let programs = Faulty {
        programs: programs::pinned(&tree),
        fault: Mutex::default(),
    };
    Fixture {
        tree,
        repo,
        programs,
        spans: Spans::default(),
        ran: Cell::new(false),
    }
}

impl Fixture {
    fn git(&self, args: &[&str]) -> String {
        Git::new(&self.tree)
            .expect("git")
            .run(&self.repo, args)
            .expect("git output")
            .trim()
            .to_owned()
    }

    /// Commits `content` to `file` on `branch`, and leaves `main` checked out.
    fn commit(&self, branch: &str, file: &str, content: &str) {
        Git::new(&self.tree)
            .expect("git")
            .commit(&self.repo, &commit(branch, file, content))
            .expect("a commit");
        self.git(&["checkout", "--quiet", "main"]);
    }

    /// `main` and `target` each one commit past their base, in files of their own.
    fn diverge(&self) {
        self.commit(TARGET, "theirs.txt", "theirs\n");
        self.commit("main", "ours.txt", "ours\n");
    }

    /// `main` and `target` each one commit past their base, in conflict over `a.txt`.
    fn conflict(&self) {
        self.commit(TARGET, "a.txt", "theirs\n");
        self.commit("main", "a.txt", "ours\n");
    }

    fn write(&self, file: &str, content: &str) {
        let path = self.repo.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        fs::write(path, content).expect("a file");
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.repo.join(file)).expect("a file")
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    fn fault(&self, fault: Fault) {
        *self.programs.fault.lock().expect("the fault") = fault;
    }

    /// The answer of integrating `target` into the checkout at `path`, and what was written to stderr.
    fn integrate_at(
        &self,
        path: &Path,
        target: &str,
        fallback: Fallback,
        autostash: bool,
    ) -> (Result<Integrated, GitFailure>, String) {
        assert!(!self.ran.replace(true), "one integration per fixture");
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &self.programs,
            tracer: &self.spans,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let answer = integrate(
            &ports,
            &mut diagnostics,
            REPO,
            path,
            target,
            fallback,
            autostash,
        );
        (answer, String::from_utf8(err).expect("UTF-8"))
    }

    /// The outcome of integrating `target`, which writes nothing to stderr.
    fn integrate(&self, fallback: Fallback, autostash: bool) -> Integrated {
        let (answer, err) = self.integrate_at(&self.repo, TARGET, fallback, autostash);
        assert_eq!(err, "");
        answer.expect("an outcome")
    }

    fn span_names(&self) -> Vec<String> {
        let spans = self.spans.0.lock().expect("the spans");
        spans.iter().map(|(name, _)| name.clone()).collect()
    }

    fn assert_nothing_in_progress(&self, path: &Path) {
        let git = Git::new(&self.tree).expect("git");
        for name in ["MERGE_HEAD", "rebase-merge", "rebase-apply"] {
            let at = git
                .run(path, &["rev-parse", "--git-path", name])
                .expect("a path");
            assert!(!path.join(at.trim()).exists(), "{name} is left");
        }
    }
}

fn assert_call(error: &RepoError, operation: GitOperation, subcommand: &str, args: &[&str]) {
    assert_eq!(
        error.message,
        RepoMessage::GitFailure {
            operation,
            repo: REPO.to_owned(),
        }
    );
    assert_eq!(error.subcommand.as_deref(), Some(subcommand));
    assert_eq!(error.args, args);
}

fn diverged(ahead: u64, behind: u64) -> Integrated {
    Integrated::Diverged { ahead, behind }
}

#[test]
fn a_checkout_that_is_behind_fast_forwards_with_its_commit_count() {
    for fallback in [Fallback::None, Fallback::Merge, Fallback::Rebase] {
        let f = fixture();
        f.commit(TARGET, "b.txt", "b\n");
        f.commit(TARGET, "c.txt", "c\n");

        let answer = f.integrate(fallback, false);

        assert_eq!(answer, Integrated::FastForwarded { commits: 2 });
        assert_eq!(f.head(), f.git(&["rev-parse", TARGET]), "{fallback:?}");
    }
}

#[test]
fn a_level_checkout_is_up_to_date() {
    for fallback in [Fallback::None, Fallback::Merge, Fallback::Rebase] {
        let f = fixture();

        assert_eq!(f.integrate(fallback, false), Integrated::UpToDate);
    }
}

#[test]
fn a_diverged_checkout_without_a_fallback_keeps_its_head_and_answers_its_counts() {
    let f = fixture();
    f.diverge();
    f.commit("main", "more.txt", "more\n");
    let before = f.head();

    assert_eq!(f.integrate(Fallback::None, false), diverged(2, 1));
    assert_eq!(f.head(), before);
}

#[test]
fn a_diverged_checkout_is_merged_or_rebased_as_the_fallback_says() {
    for (fallback, expected, parents) in [
        (Fallback::Merge, Integrated::Merged { commits: 1 }, 2),
        (Fallback::Rebase, Integrated::Rebased { commits: 1 }, 1),
        (Fallback::NoFf, Integrated::Merged { commits: 1 }, 2),
    ] {
        let f = fixture();
        f.diverge();

        assert_eq!(f.integrate(fallback, false), expected, "{fallback:?}");
        let line = f.git(&["rev-list", "--parents", "--max-count=1", "HEAD"]);
        assert_eq!(line.split(' ').count(), parents + 1, "{fallback:?}");
        assert_eq!(f.read("theirs.txt"), "theirs\n");
    }
}

#[test]
fn no_ff_with_nothing_to_integrate_runs_no_merge_and_is_up_to_date() {
    let f = fixture();

    assert_eq!(f.integrate(Fallback::NoFf, false), Integrated::UpToDate);
    assert_eq!(f.span_names(), ["git rev-parse", "git rev-list"]);
}

#[test]
fn no_ff_with_commits_behind_makes_a_merge_commit() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");

    let answer = f.integrate(Fallback::NoFf, false);

    assert_eq!(answer, Integrated::Merged { commits: 1 });
    assert_eq!(
        f.git(&["rev-parse", "HEAD^2"]),
        f.git(&["rev-parse", TARGET])
    );
}

#[test]
fn a_target_naming_no_commit_is_a_missing_ref_and_nothing_else_runs() {
    let f = fixture();

    let (answer, err) = f.integrate_at(&f.repo, "origin/nowhere", Fallback::Merge, true);

    assert_eq!(answer.expect("an outcome"), Integrated::MissingRef);
    assert_eq!(err, "");
    assert_eq!(f.span_names(), ["git rev-parse"]);
}

#[test]
fn each_call_runs_under_a_span_of_its_own_naming_the_repository() {
    for (fallback, name) in [
        (Fallback::Merge, "git merge"),
        (Fallback::Rebase, "git rebase"),
    ] {
        let f = fixture();
        f.diverge();

        f.integrate(fallback, false);

        let spans = f.spans.0.lock().expect("the spans");
        for expected in [name, "git merge", "git merge-base"] {
            assert!(spans.iter().any(|(span, _)| span == expected), "{expected}");
        }
        for (span, attributes) in spans.iter() {
            assert_eq!(
                attributes,
                &[("winter.repo".to_owned(), REPO.to_owned())],
                "{span}"
            );
        }
    }
}

#[test]
fn a_dirty_tree_blocking_the_fast_forward_is_dirty_blocked() {
    for fallback in [Fallback::None, Fallback::Merge] {
        let f = fixture();
        f.commit(TARGET, "a.txt", "theirs\n");
        f.write("a.txt", "mine\n");

        assert_eq!(f.integrate(fallback, false), Integrated::DirtyBlocked);
        assert_eq!(f.read("a.txt"), "mine\n");
    }
}

#[test]
fn an_untracked_file_in_the_way_is_dirty_blocked_at_every_step() {
    for (fallback, behind_only) in [
        (Fallback::None, true),
        (Fallback::Merge, false),
        (Fallback::Rebase, false),
        (Fallback::NoFf, true),
    ] {
        let f = fixture();
        f.commit(TARGET, "new.txt", "theirs\n");
        if !behind_only {
            f.commit("main", "ours.txt", "ours\n");
        }
        f.write("new.txt", "mine\n");

        let answer = f.integrate(fallback, false);

        assert_eq!(answer, Integrated::DirtyBlocked, "{fallback:?}");
        assert_eq!(f.read("new.txt"), "mine\n");
        f.assert_nothing_in_progress(&f.repo);
    }
}

#[test]
fn an_untracked_directory_where_the_target_has_a_file_is_dirty_blocked() {
    for (fallback, behind_only) in [
        (Fallback::None, true),
        (Fallback::Merge, false),
        (Fallback::Rebase, false),
    ] {
        let f = fixture();
        f.commit(TARGET, "d", "theirs\n");
        if !behind_only {
            f.commit("main", "ours.txt", "ours\n");
        }
        f.write("d/mine.txt", "mine\n");

        let answer = f.integrate(fallback, false);

        assert_eq!(answer, Integrated::DirtyBlocked, "{fallback:?}");
        assert_eq!(f.read("d/mine.txt"), "mine\n");
        f.assert_nothing_in_progress(&f.repo);
    }
}

#[test]
fn a_target_of_unrelated_history_is_diverged_under_a_merge() {
    let f = fixture();
    f.git(&["checkout", "--quiet", "--orphan", "other"]);
    f.git(&["commit", "--quiet", "-m", "unrelated"]);
    f.git(&["checkout", "--quiet", "main"]);

    let (answer, err) = f.integrate_at(&f.repo, "other", Fallback::Merge, false);

    assert_eq!(answer.expect("an outcome"), diverged(1, 1));
    assert_eq!(err, "");
}

#[test]
fn a_conflicting_merge_or_rebase_is_aborted_and_answers_diverged() {
    for fallback in [Fallback::Merge, Fallback::Rebase, Fallback::NoFf] {
        let f = fixture();
        f.conflict();
        let before = f.head();

        assert_eq!(f.integrate(fallback, false), diverged(1, 1), "{fallback:?}");
        f.assert_nothing_in_progress(&f.repo);
        assert_eq!(f.head(), before);
        assert_eq!(f.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn a_conflicting_rebase_in_a_linked_worktree_is_aborted() {
    let f = fixture();
    f.conflict();
    f.git(&["checkout", "--quiet", "--detach"]);
    let linked = f.tree.root().join("linked");
    f.git(&[
        "worktree",
        "add",
        "--quiet",
        linked.to_str().expect("UTF-8"),
        "main",
    ]);

    let (answer, _) = f.integrate_at(&linked, TARGET, Fallback::Rebase, false);

    assert_eq!(answer.expect("an outcome"), diverged(1, 1));
    f.assert_nothing_in_progress(&linked);
}

#[test]
fn an_autostash_that_reapplies_cleanly_leaves_the_outcome() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    f.write("a.txt", "mine\n");

    let answer = f.integrate(Fallback::None, true);

    assert_eq!(answer, Integrated::FastForwarded { commits: 1 });
    assert_eq!(f.read("a.txt"), "mine\n");
    assert_eq!(f.git(&["stash", "list"]), "");
}

#[test]
fn an_autostash_that_conflicts_on_reapply_fails_at_restore_and_keeps_the_stash() {
    for (fallback, behind_only, args) in [
        (
            Fallback::None,
            true,
            vec!["--autostash", "--ff-only", TARGET],
        ),
        (Fallback::Merge, false, vec!["--autostash", TARGET]),
        (Fallback::Rebase, false, vec!["--autostash", TARGET]),
    ] {
        let f = fixture();
        f.commit(TARGET, "a.txt", "theirs\n");
        if !behind_only {
            f.commit("main", "ours.txt", "ours\n");
        }
        f.write("a.txt", "mine\n");

        let answer = f.integrate(fallback, true);

        let Integrated::AutostashFailed { step, error } = answer else {
            panic!("{fallback:?}: {answer:?}");
        };
        assert_eq!(step, AutostashStep::Restore);
        let subcommand = if fallback == Fallback::Rebase {
            "rebase"
        } else {
            "merge"
        };
        assert_call(&error, GitOperation::Integrate, subcommand, &args);
        assert_ne!(f.git(&["stash", "list"]), "");
        assert_ne!(f.git(&["ls-files", "-u"]), "");
    }
}

#[test]
fn a_refused_call_under_autostash_fails_at_save() {
    for (fallback, behind_only) in [(Fallback::None, true), (Fallback::Merge, false)] {
        let f = fixture();
        f.commit(TARGET, "new.txt", "theirs\n");
        if !behind_only {
            f.commit("main", "ours.txt", "ours\n");
        }
        f.write("a.txt", "mine\n");
        f.write("new.txt", "untracked\n");

        let answer = f.integrate(fallback, true);

        let Integrated::AutostashFailed { step, error } = answer else {
            panic!("{fallback:?}: {answer:?}");
        };
        assert_eq!(step, AutostashStep::Save);
        assert_eq!(
            error.message,
            RepoMessage::GitFailure {
                operation: GitOperation::Integrate,
                repo: REPO.to_owned(),
            }
        );
        assert!(error.stderr.is_some());
        assert_eq!(f.read("a.txt"), "mine\n");
        assert_eq!(f.read("new.txt"), "untracked\n");
        assert_eq!(f.git(&["stash", "list"]), "");
    }
}

#[test]
fn an_abort_that_fails_answers_the_abort_error() {
    for (fallback, subcommand) in [(Fallback::Merge, "merge"), (Fallback::Rebase, "rebase")] {
        let f = fixture();
        f.conflict();
        let git_dir = f.repo.join(".git");
        f.fault(Fault::NoAbort(git_dir.clone()));
        let _writable = Writable(git_dir);

        let answer = f.integrate(fallback, false);

        let Integrated::AbortFailed { error } = answer else {
            panic!("{fallback:?}: {answer:?}");
        };
        assert_call(&error, GitOperation::Abort, subcommand, &["--abort"]);
        assert_eq!(error.exit, Some(128));
        assert!(error.stderr.is_some());
    }
}

#[test]
fn a_held_lock_is_a_repo_error_with_gits_cause_and_never_diverged() {
    for fallback in [Fallback::None, Fallback::NoFf] {
        let f = fixture();
        f.commit(TARGET, "b.txt", "b\n");
        let before = f.head();
        f.write(".git/index.lock", "");

        let (answer, _) = f.integrate_at(&f.repo, TARGET, fallback, false);

        let Err(GitFailure::Repo(error)) = answer else {
            panic!("{fallback:?}: {answer:?}");
        };
        assert_eq!(
            error.message,
            RepoMessage::GitFailure {
                operation: GitOperation::Integrate,
                repo: REPO.to_owned(),
            }
        );
        assert_eq!(error.subcommand.as_deref(), Some("merge"));
        let cause = error.stderr.expect("git's cause");
        assert!(cause.contains("index.lock': File exists"), "{cause}");
        assert_eq!(f.head(), before);
    }
}

/// Integrates under a lock on `lock`, which git meets only after it has started, and asserts that the lock is
/// the answer and that the checkout is as it was. Then lifts the lock and answers what a second try does.
fn stopped_midway(f: &Fixture, lock: &str, fallback: Fallback, autostash: bool) -> Integrated {
    f.commit("main", "kept.txt", "kept\n");
    if autostash {
        f.write("kept.txt", "mine\n");
    }
    let before = f.head();
    let status = f.git(&["status", "--porcelain"]);
    f.write(lock, "");

    let (answer, _) = f.integrate_at(&f.repo, TARGET, fallback, autostash);

    let case = format!("{lock} {fallback:?} autostash {autostash}");
    let Err(GitFailure::Repo(error)) = answer else {
        panic!("{case}: {answer:?}");
    };
    assert_eq!(
        error.message,
        RepoMessage::GitFailure {
            operation: GitOperation::Integrate,
            repo: REPO.to_owned(),
        }
    );
    let cause = error.stderr.expect("git's cause");
    assert!(cause.contains(".lock': File exists"), "{case}: {cause}");
    f.assert_nothing_in_progress(&f.repo);
    assert_eq!(
        f.git(&["symbolic-ref", "HEAD"]),
        "refs/heads/main",
        "{case}"
    );
    assert_eq!(f.head(), before, "{case}");
    assert_eq!(f.git(&["status", "--porcelain"]), status, "{case}");
    assert_eq!(f.git(&["stash", "list"]), "", "{case}");

    fs::remove_file(f.repo.join(lock)).expect("the lock");
    f.ran.set(false);
    f.integrate(fallback, autostash)
}

#[test]
fn a_ref_lock_met_midway_leaves_nothing_in_progress_and_a_second_try_integrates() {
    for (lock, fallback) in [
        (".git/refs/heads/main.lock", Fallback::Merge),
        (".git/refs/heads/main.lock", Fallback::NoFf),
        (".git/refs/heads/main.lock", Fallback::Rebase),
        (".git/HEAD.lock", Fallback::Merge),
        (".git/HEAD.lock", Fallback::NoFf),
    ] {
        for autostash in [false, true] {
            let f = fixture();
            f.diverge();

            let retried = stopped_midway(&f, lock, fallback, autostash);

            let expected = if fallback == Fallback::Rebase {
                Integrated::Rebased { commits: 1 }
            } else {
                Integrated::Merged { commits: 1 }
            };
            assert_eq!(retried, expected, "{lock} {fallback:?}");
            assert_eq!(f.read("theirs.txt"), "theirs\n");
        }
    }
}

#[test]
fn a_conflicting_rebase_under_a_branch_lock_ends_back_on_its_branch() {
    let f = fixture();
    f.conflict();
    let before = f.head();
    f.write(".git/refs/heads/main.lock", "");

    let answer = f.integrate(Fallback::Rebase, false);

    assert_eq!(answer, diverged(1, 1));
    f.assert_nothing_in_progress(&f.repo);
    assert_eq!(f.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(f.head(), before);
    assert_eq!(f.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_lock_does_not_abort_a_rebase_that_was_already_in_progress() {
    let f = fixture();
    f.diverge();
    let paused = Git::new(&f.tree)
        .expect("git")
        .run(&f.repo, &["rebase", "--exec", "false", TARGET]);
    assert!(paused.is_err(), "the rebase stops at the failing command");
    f.write(".git/index.lock", "");

    let (answer, _) = f.integrate_at(&f.repo, "main", Fallback::NoFf, false);

    assert!(matches!(answer, Err(GitFailure::Repo(_))), "{answer:?}");
    assert!(f.repo.join(".git/rebase-merge").exists());
}

/// A checkout one commit behind a target that adds `theirs.txt`, and changes `a.txt` too when `overlapping`,
/// with an uncommitted change to `a.txt`.
fn behind_and_dirty(overlapping: bool) -> Fixture {
    let f = fixture();
    f.commit(TARGET, "theirs.txt", "theirs\n");
    if overlapping {
        f.commit(TARGET, "a.txt", "theirs\n");
    }
    f.write("a.txt", "mine\n");
    f
}

impl Fixture {
    fn assert_nothing_saved_is_pending(&self) {
        assert!(!self.repo.join(".git/MERGE_AUTOSTASH").exists());
    }
}

const REF_LOCKS: [&str; 2] = [".git/refs/heads/main.lock", ".git/HEAD.lock"];

#[test]
fn a_ref_lock_on_a_fast_forward_puts_the_autostashed_changes_back() {
    for lock in REF_LOCKS {
        for fallback in [Fallback::None, Fallback::Merge, Fallback::Rebase] {
            let f = behind_and_dirty(false);
            let before = f.head();
            f.write(lock, "");

            let (answer, _) = f.integrate_at(&f.repo, TARGET, fallback, true);

            let case = format!("{lock} {fallback:?}");
            assert!(
                matches!(answer, Err(GitFailure::Repo(_))),
                "{case}: {answer:?}"
            );
            assert_eq!(f.read("a.txt"), "mine\n", "{case}");
            assert_eq!(f.head(), before, "{case}");
            assert_eq!(f.git(&["stash", "list"]), "", "{case}");
            f.assert_nothing_saved_is_pending();

            fs::remove_file(f.repo.join(lock)).expect("the lock");
            f.ran.set(false);
            let retried = f.integrate(fallback, true);
            assert_eq!(retried, Integrated::FastForwarded { commits: 1 }, "{case}");
            assert_eq!(f.read("a.txt"), "mine\n", "{case}");
        }
    }
}

#[test]
fn autostashed_changes_that_cannot_be_put_back_after_a_ref_lock_are_kept_in_the_stash() {
    for lock in REF_LOCKS {
        let f = behind_and_dirty(true);
        f.write(lock, "");

        let answer = f.integrate(Fallback::None, true);

        let Integrated::AutostashFailed { step, error } = answer else {
            panic!("{lock}: {answer:?}");
        };
        assert_eq!(step, AutostashStep::Restore);
        let cause = error.stderr.expect("git's cause");
        assert!(cause.contains(".lock': File exists"), "{lock}: {cause}");
        assert_eq!(f.git(&["show", "stash@{0}:a.txt"]), "mine", "{lock}");
        f.assert_nothing_saved_is_pending();
    }
}

#[test]
fn a_lock_on_the_packed_refs_leaves_the_changes_stashed_and_nothing_pending() {
    for conflicting in [false, true] {
        let f = fixture();
        f.commit("main", "kept.txt", "kept\n");
        f.git(&["branch", "--force", TARGET]);
        let fallback = if conflicting {
            f.conflict();
            Fallback::Merge
        } else {
            f.commit(TARGET, "theirs.txt", "theirs\n");
            Fallback::None
        };
        f.write("kept.txt", "mine\n");
        f.write(".git/packed-refs.lock", "");

        let answer = f.integrate(fallback, true);

        let Integrated::AutostashFailed { step, .. } = answer else {
            panic!("conflicting {conflicting}: {answer:?}");
        };
        assert_eq!(step, AutostashStep::Restore);
        assert_eq!(f.read("kept.txt"), "mine\n");
        assert_eq!(f.git(&["show", "stash@{0}:kept.txt"]), "mine");
        f.assert_nothing_saved_is_pending();
        f.assert_nothing_in_progress(&f.repo);
    }
}

#[test]
fn changes_saved_before_the_call_are_left_as_they_were() {
    let f = behind_and_dirty(false);
    f.git(&["update-ref", "MERGE_AUTOSTASH", "HEAD"]);

    let answer = f.integrate(Fallback::None, true);

    assert!(
        matches!(
            answer,
            Integrated::AutostashFailed {
                step: AutostashStep::Save,
                ..
            }
        ),
        "{answer:?}"
    );
    assert_eq!(f.git(&["rev-parse", "MERGE_AUTOSTASH"]), f.head());
    assert_eq!(f.read("a.txt"), "mine\n");
}

#[test]
fn a_failed_commit_count_is_a_warning_and_counts_zero() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    f.fault(Fault::NoCount("HEAD.."));

    let (answer, err) = f.integrate_at(&f.repo, TARGET, Fallback::None, false);

    assert_eq!(
        answer.expect("an outcome"),
        Integrated::FastForwarded { commits: 0 }
    );
    assert!(err.contains(REPO) && err.contains("HEAD..target"), "{err}");
}

#[test]
fn a_failed_divergence_count_is_a_warning_and_leaves_both_counts_zero() {
    let f = fixture();
    f.diverge();
    f.fault(Fault::NoCount("target.."));

    let (answer, err) = f.integrate_at(&f.repo, TARGET, Fallback::None, false);

    assert_eq!(answer.expect("an outcome"), diverged(0, 0));
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains(REPO) && err.contains(TARGET), "{err}");
}
