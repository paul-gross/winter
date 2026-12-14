//! `integrate` against the host's git in fixture repositories.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use winter_workspace_core::REPO_ATTRIBUTE;

use winter_workspace_core::{
    AutostashStep, Call, CommandTracer, Diagnostics, Exit, Fallback, Finished, GitFailure,
    GitOperation, Integrated, Log, OsFiles, OsPrograms, PinPorts, ProcessGroup, Program, RepoError,
    RepoMessage, RunPrograms, Stdin, integrate,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/failed_spans.rs"]
mod failed_spans;
use failed_spans::Failures;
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
    /// Every call whose arguments start with these exits non-zero without running.
    Fail(&'static [&'static str]),
    /// The effect happens before the first call with exactly these arguments runs.
    Before(&'static [&'static str], Box<dyn Fn() + Send>),
    /// As [`Fault::Instead`], at every such call.
    Always(&'static [&'static str], &'static str, Box<dyn Fn() + Send>),
    /// The effect happens once the call with exactly these arguments has returned.
    After(&'static [&'static str], Box<dyn Fn() + Send>),
    /// The first call with exactly these arguments does not run: the effect happens in its place, and it exits
    /// non-zero with this stderr.
    Instead(&'static [&'static str], &'static str, Box<dyn Fn() + Send>),
}

fn refusal(stderr: &str) -> Finished {
    Finished {
        exit: Exit::Code(128),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    }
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
        let mut fault = self.fault.lock().expect("the fault");
        if let Fault::Instead(wanted, stderr, effect) = &*fault
            && args == *wanted
        {
            effect();
            let finished = refusal(stderr);
            *fault = Fault::None;
            return Ok(finished);
        }
        if let Fault::Always(wanted, stderr, effect) = &*fault
            && args == *wanted
        {
            effect();
            return Ok(refusal(stderr));
        }
        if let Fault::Before(wanted, effect) = &*fault
            && args == *wanted
        {
            effect();
            *fault = Fault::None;
        }
        if let Fault::NoCount(start) = *fault
            && let ["rev-list", "--count", range] = args[..]
            && range.starts_with(start)
        {
            return Ok(refusal("fatal: no count\n"));
        }
        if let Fault::Fail(start) = *fault
            && args.starts_with(start)
        {
            return Ok(refusal("fatal: refused by the test\n"));
        }
        let finished = self.programs.run(call)?;
        if let Fault::NoAbort(git_dir) = &*fault
            && matches!(args[..], ["merge" | "rebase", "--no-autostash", TARGET])
        {
            fs::set_permissions(git_dir, fs::Permissions::from_mode(0o555))?;
        }
        if let Fault::After(wanted, effect) = &*fault
            && args == *wanted
        {
            effect();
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

    /// Git in the checkout, for the effect of a [`Fault::After`], which outlives no borrow of the fixture.
    fn effect_git(&self) -> impl Fn(&[&str]) -> String + Send + 'static {
        let (programs, repo) = (programs::pinned(&self.tree), self.repo.clone());
        move |args| {
            let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            let finished = programs
                .run(&Call {
                    program: Program::Git,
                    args: &args,
                    cwd: &repo,
                    timeout: None,
                    env: &[],
                    remove: &[],
                    stdin: Stdin::Null,
                    group: ProcessGroup::Inherit,
                    interrupts: None,
                })
                .expect("git");
            assert_eq!(finished.exit, Exit::Code(0), "{args:?}");
            String::from_utf8(finished.stdout).expect("UTF-8")
        }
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
        self.integrate_through(&self.spans, path, target, fallback, autostash)
    }

    /// [`Fixture::integrate_at`] with a tracer of the test's own.
    fn integrate_through(
        &self,
        tracer: &dyn CommandTracer,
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
            tracer,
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
                &[(REPO_ATTRIBUTE.to_owned(), REPO.to_owned())],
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

const FAST_FORWARD: &[&str] = &["merge", "--no-autostash", "--ff-only", TARGET];

const IN_THE_WAY: &str =
    "error: The following untracked working tree files would be overwritten by merge:\n";

#[test]
fn a_call_refused_while_another_process_moved_the_checkout_is_tried_again() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    let git = f.effect_git();
    // The other process integrates the target before git answers this one.
    f.fault(Fault::Instead(
        FAST_FORWARD,
        IN_THE_WAY,
        Box::new(move || {
            git(&["merge", "--quiet", "--ff-only", TARGET]);
        }),
    ));

    assert_eq!(f.integrate(Fallback::None, false), Integrated::UpToDate);
}

#[test]
fn a_call_refused_in_a_checkout_that_did_not_move_is_not_tried_again() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    f.fault(Fault::Instead(FAST_FORWARD, IN_THE_WAY, Box::new(|| {})));

    assert_eq!(f.integrate(Fallback::None, false), Integrated::DirtyBlocked);
}

const INDEX_LOCKED: &str = "fatal: Unable to create '/repo/.git/index.lock': File exists.\n";

#[test]
fn a_lock_taken_just_before_the_call_is_a_repo_error_and_nothing_is_restored() {
    for fallback in [Fallback::None, Fallback::NoFf] {
        let f = fixture();
        f.commit(TARGET, "b.txt", "b\n");
        let before = f.head();
        let lock = f.repo.join(".git/index.lock");
        let step = if fallback == Fallback::NoFf {
            &["merge", "--no-autostash", "--no-ff", TARGET]
        } else {
            FAST_FORWARD
        };
        f.fault(Fault::Before(
            step,
            Box::new(move || fs::write(&lock, "").expect("a lock")),
        ));

        let (answer, _) = f.integrate_at(&f.repo, TARGET, fallback, false);

        let Err(GitFailure::Repo(error)) = answer else {
            panic!("{fallback:?}: {answer:?}");
        };
        let cause = error.stderr.expect("git's cause");
        assert!(cause.contains("index.lock': File exists"), "{cause}");
        assert_eq!(f.head(), before);
        assert!(!f.span_names().contains(&"git read-tree".to_owned()));
    }
}

#[test]
fn the_checkout_of_the_index_locks_holder_is_not_taken_back() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    let git = f.effect_git();
    // The other process has written its index and released the lock, and has not moved `HEAD` yet.
    f.fault(Fault::Instead(
        FAST_FORWARD,
        INDEX_LOCKED,
        Box::new(move || {
            git(&["read-tree", "-m", "-u", "HEAD", TARGET]);
        }),
    ));

    let (answer, _) = f.integrate_at(&f.repo, TARGET, Fallback::None, false);

    assert!(matches!(answer, Err(GitFailure::Repo(_))), "{answer:?}");
    assert_eq!(f.read("b.txt"), "b\n");
    assert_eq!(
        f.git(&["write-tree"]),
        f.git(&["rev-parse", "target^{tree}"])
    );
}

#[test]
fn a_lock_on_the_ref_of_a_branch_named_like_the_index_is_no_index_lock() {
    for autostash in [false, true] {
        let f = behind_and_dirty(false);
        f.git(&["checkout", "--quiet", "-b", "search-index"]);
        let before = f.head();
        let status = f.git(&["status", "--porcelain"]);
        f.write(".git/refs/heads/search-index.lock", "");

        let (answer, _) = f.integrate_at(&f.repo, TARGET, Fallback::None, autostash);

        let Err(GitFailure::Repo(error)) = answer else {
            panic!("{autostash}: {answer:?}");
        };
        let cause = error.stderr.expect("git's cause");
        assert!(cause.contains("search-index.lock': File exists"), "{cause}");
        assert_eq!(f.git(&["status", "--porcelain"]), status, "{autostash}");
        assert!(!f.repo.join("theirs.txt").exists(), "{autostash}");
        assert_eq!(f.head(), before);
    }
}

/// Stages a file of a new name at each call, which changes the index and leaves `HEAD`.
fn stages(f: &Fixture) -> Box<dyn Fn() + Send> {
    let git = f.effect_git();
    let repo = f.repo.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    Box::new(move || {
        let name = format!(
            "staged-{}",
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        fs::write(repo.join(&name), "staged\n").expect("a file");
        git(&["add", &name]);
    })
}

#[test]
fn a_change_of_the_index_alone_has_the_call_tried_again() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    f.fault(Fault::Instead(FAST_FORWARD, IN_THE_WAY, stages(&f)));

    assert_eq!(
        f.integrate(Fallback::None, false),
        Integrated::FastForwarded { commits: 1 }
    );
}

#[test]
fn a_checkout_that_keeps_moving_is_tried_three_times() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    f.fault(Fault::Always(FAST_FORWARD, IN_THE_WAY, stages(&f)));

    assert_eq!(f.integrate(Fallback::None, false), Integrated::DirtyBlocked);
    let names = f.span_names();
    // The refused call is the test's own, so each attempt shows as the check of the target.
    let counts = names.iter().filter(|name| *name == "git rev-list").count();
    assert_eq!(counts, 3, "{names:?}");
}

#[test]
fn an_overtaken_merge_or_rebase_is_tried_again() {
    for (fallback, step, expected) in [
        (
            Fallback::Merge,
            &["merge", "--no-autostash", TARGET],
            Integrated::Merged { commits: 1 },
        ),
        (
            Fallback::Rebase,
            &["rebase", "--no-autostash", TARGET],
            Integrated::Rebased { commits: 1 },
        ),
    ] {
        let f = fixture();
        f.diverge();
        let git = f.effect_git();
        f.fault(Fault::Instead(
            step,
            IN_THE_WAY,
            Box::new(move || {
                git(&["commit", "--quiet", "--allow-empty", "-m", "theirs"]);
            }),
        ));

        assert_eq!(f.integrate(fallback, false), expected);
    }
}

#[test]
fn a_refused_call_that_saved_changes_is_not_tried_again() {
    let f = behind_and_dirty(false);
    f.fault(Fault::Instead(
        &["merge", "--autostash", "--ff-only", TARGET],
        "Created autostash: 0000000\n",
        stages(&f),
    ));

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
}

#[test]
fn a_refused_call_with_a_merge_in_progress_is_not_tried_again() {
    let f = fixture();
    f.diverge();
    let git = f.effect_git();
    f.fault(Fault::Instead(
        &["merge", "--no-autostash", TARGET],
        IN_THE_WAY,
        Box::new(move || {
            git(&["merge", "--quiet", "--no-commit", TARGET]);
        }),
    ));

    assert_eq!(f.integrate(Fallback::Merge, false), diverged(1, 1));
}

#[test]
fn a_ref_that_no_longer_holds_what_git_read_is_a_held_lock_and_never_diverged() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    let git = f.effect_git();
    let cause =
        "fatal: update_ref failed for ref 'HEAD': cannot lock ref 'HEAD': is at 1 but expected 2\n";
    f.fault(Fault::Instead(
        FAST_FORWARD,
        cause,
        Box::new(move || {
            git(&["merge", "--quiet", "--ff-only", TARGET]);
        }),
    ));

    let (answer, _) = f.integrate_at(&f.repo, TARGET, Fallback::None, false);

    let Err(GitFailure::Repo(error)) = answer else {
        panic!("{answer:?}");
    };
    assert!(
        error
            .stderr
            .as_deref()
            .is_some_and(|stderr| stderr.contains("cannot lock ref")),
        "{error:?}"
    );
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
        (".git/HEAD.lock", Fallback::Rebase),
    ] {
        for autostash in [false, true] {
            // That pair has a test of its own: git applies the saved changes to the tree it moved to.
            if autostash && (lock, fallback) == (".git/HEAD.lock", Fallback::Rebase) {
                continue;
            }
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
fn a_rebase_stopped_by_a_lock_on_head_leaves_the_checkout_as_it_was() {
    // `a.txt` is in both trees and applies on either; `ours.txt` is of a commit of `main` alone, so saved
    // changes to it conflict with the tree the rebase moved to, and git stashes them.
    for (file, stashed) in [("a.txt", false), ("ours.txt", true)] {
        let f = fixture();
        f.diverge();
        f.write(file, "mine\n");
        let before = f.head();
        let status = f.git(&["status", "--porcelain"]);
        f.write(".git/HEAD.lock", "");

        let (answer, _) = f.integrate_at(&f.repo, TARGET, Fallback::Rebase, true);

        if stashed {
            assert!(
                matches!(
                    answer,
                    Ok(Integrated::AutostashFailed {
                        step: AutostashStep::Restore,
                        ..
                    })
                ),
                "{answer:?}"
            );
            assert_eq!(f.git(&["show", &format!("stash@{{0}}:{file}")]), "mine");
        } else {
            assert!(matches!(answer, Err(GitFailure::Repo(_))), "{answer:?}");
            assert_eq!(f.git(&["stash", "list"]), "");
        }
        assert_eq!(f.git(&["status", "--porcelain"]), status, "{file}");
        assert_eq!(f.read(file), "mine\n");
        assert_eq!(f.head(), before);
        f.assert_nothing_saved_is_pending();
        f.assert_nothing_in_progress(&f.repo);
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
fn a_ref_lock_on_a_fast_forward_leaves_the_checkout_as_it_was() {
    for lock in REF_LOCKS {
        for fallback in [Fallback::None, Fallback::Merge, Fallback::Rebase] {
            for (autostash, overlapping) in [(true, false), (true, true), (false, false)] {
                let f = behind_and_dirty(overlapping);
                f.write("mine.txt", "staged\n");
                f.git(&["add", "mine.txt"]);
                let before = f.head();
                let status = f.git(&["status", "--porcelain"]);
                f.write(lock, "");

                let (answer, _) = f.integrate_at(&f.repo, TARGET, fallback, autostash);

                let case = format!("{lock} {fallback:?} {autostash} {overlapping}");
                assert!(
                    matches!(answer, Err(GitFailure::Repo(_))),
                    "{case}: {answer:?}"
                );
                assert_eq!(f.git(&["status", "--porcelain"]), status, "{case}");
                assert_eq!(f.read("a.txt"), "mine\n", "{case}");
                assert_eq!(f.read("mine.txt"), "staged\n", "{case}");
                assert!(!f.repo.join("theirs.txt").exists(), "{case}");
                assert_eq!(f.head(), before, "{case}");
                assert_eq!(f.git(&["stash", "list"]), "", "{case}");
                f.assert_nothing_saved_is_pending();
            }
        }
    }
}

#[test]
fn autostashed_changes_that_cannot_be_put_back_after_a_ref_lock_are_kept_in_the_stash() {
    let f = behind_and_dirty(false);
    f.write(".git/refs/heads/main.lock", "");
    f.fault(Fault::Fail(&["stash", "apply"]));

    let answer = f.integrate(Fallback::None, true);

    let Integrated::AutostashFailed { step, error } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(step, AutostashStep::Restore);
    let cause = error.stderr.expect("git's cause");
    assert!(cause.contains(".lock': File exists"), "{cause}");
    assert_eq!(f.git(&["show", "stash@{0}:a.txt"]), "mine");
    f.assert_nothing_saved_is_pending();
}

#[test]
fn a_tree_that_cannot_be_taken_back_after_a_lock_answers_the_error_of_that_step() {
    let f = behind_and_dirty(false);
    f.write(".git/refs/heads/main.lock", "");
    f.fault(Fault::Fail(&["read-tree"]));

    let answer = f.integrate(Fallback::None, false);

    let Integrated::AbortFailed { error } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(error.subcommand.as_deref(), Some("read-tree"));
}

#[test]
fn an_abort_or_a_reattach_that_fails_after_a_lock_is_an_abort_failure() {
    for (fallback, fail, subcommand) in [
        (Fallback::Merge, &["merge", "--abort"][..], "merge"),
        (Fallback::Rebase, &["rebase", "--abort"][..], "rebase"),
        (
            Fallback::Rebase,
            &["symbolic-ref", "HEAD"][..],
            "symbolic-ref",
        ),
    ] {
        let f = fixture();
        f.diverge();
        f.write(".git/refs/heads/main.lock", "");
        f.fault(Fault::Fail(fail));

        let answer = f.integrate(fallback, false);

        let Integrated::AbortFailed { error } = answer else {
            panic!("{fail:?}: {answer:?}");
        };
        assert_eq!(error.subcommand.as_deref(), Some(subcommand));
        assert_eq!(
            error.message,
            RepoMessage::GitFailure {
                operation: GitOperation::Abort,
                repo: REPO.to_owned(),
            }
        );
    }
}

#[test]
fn a_reattach_that_fails_after_a_conflict_is_an_abort_failure() {
    let f = fixture();
    f.conflict();
    f.write(".git/refs/heads/main.lock", "");
    f.fault(Fault::Fail(&["symbolic-ref", "HEAD"]));

    let answer = f.integrate(Fallback::Rebase, false);

    let Integrated::AbortFailed { error } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(error.subcommand.as_deref(), Some("symbolic-ref"));
}

/// Every way of integrating: each fallback, without and with autostash.
const EVERY_WAY: [(Fallback, bool); 8] = [
    (Fallback::None, false),
    (Fallback::None, true),
    (Fallback::Merge, false),
    (Fallback::Merge, true),
    (Fallback::Rebase, false),
    (Fallback::Rebase, true),
    (Fallback::NoFf, false),
    (Fallback::NoFf, true),
];

/// Integrates `target` every way into a checkout `start` has left with an operation in progress, which the file
/// `marker` of the git directory shows, and asserts that no merge or rebase ran and nothing changed.
fn assert_left_alone(marker: &str, target: &str, start: impl Fn(&Fixture)) {
    for (fallback, autostash) in EVERY_WAY {
        let f = fixture();
        start(&f);
        let state = || {
            [
                f.head(),
                f.git(&["status", "--porcelain"]),
                f.git(&["ls-files", "--stage"]),
                f.git(&["stash", "list"]),
                f.read("a.txt"),
            ]
        };
        let before = state();

        let (answer, err) = f.integrate_at(&f.repo, target, fallback, autostash);

        let way = format!("{marker}: {fallback:?}, autostash {autostash}");
        assert_eq!(
            answer.expect("an outcome"),
            Integrated::DirtyBlocked,
            "{way}"
        );
        assert_eq!(err, "", "{way}");
        assert!(f.repo.join(".git").join(marker).exists(), "{way}");
        assert_eq!(state(), before, "{way}");
        let moves = ["git merge", "git rebase"];
        assert!(
            !f.span_names().iter().any(|name| moves.contains(&&**name)),
            "{way}"
        );
    }
}

/// Runs git in the checkout, for a command that is to stop with a non-zero exit.
fn stops(f: &Fixture, args: &[&str]) {
    let ran = Git::new(&f.tree).expect("git").run(&f.repo, args);
    assert!(ran.is_err(), "{args:?} stops");
}

fn resolve(f: &Fixture) {
    f.write("a.txt", "resolved\n");
    f.git(&["add", "a.txt"]);
}

#[test]
fn a_merge_already_in_progress_is_left_alone() {
    assert_left_alone("MERGE_HEAD", TARGET, |f| {
        f.conflict();
        stops(f, &["merge", TARGET]);
    });
    assert_left_alone("MERGE_HEAD", TARGET, |f| {
        f.conflict();
        stops(f, &["merge", TARGET]);
        resolve(f);
    });
    assert_left_alone("MERGE_HEAD", TARGET, |f| {
        f.diverge();
        f.git(&["merge", "--no-commit", TARGET]);
    });
}

#[test]
fn a_rebase_already_in_progress_is_left_alone() {
    assert_left_alone("rebase-merge", "main", |f| {
        f.conflict();
        stops(f, &["rebase", TARGET]);
    });
    assert_left_alone("rebase-merge", "main", |f| {
        f.conflict();
        stops(f, &["rebase", TARGET]);
        resolve(f);
    });
    // Stopped with nothing conflicted, onto a target that conflicts with `HEAD`.
    assert_left_alone("rebase-merge", TARGET, |f| {
        f.conflict();
        stops(
            f,
            &["rebase", "--force-rebase", "--exec", "false", "HEAD~1"],
        );
    });
}

#[test]
fn a_cherry_pick_or_a_revert_already_in_progress_is_left_alone() {
    assert_left_alone("CHERRY_PICK_HEAD", TARGET, |f| {
        f.conflict();
        stops(f, &["cherry-pick", TARGET]);
        resolve(f);
    });
    // A sequence of two picks, its first resolved and committed.
    assert_left_alone("sequencer", TARGET, |f| {
        f.conflict();
        f.commit(TARGET, "b.txt", "b\n");
        stops(f, &["cherry-pick", "target~1", TARGET]);
        resolve(f);
        f.git(&["commit", "--quiet", "--no-edit"]);
    });
    assert_left_alone("REVERT_HEAD", TARGET, |f| {
        f.commit(TARGET, "b.txt", "b\n");
        f.commit("main", "a.txt", "two\n");
        f.git(&["revert", "--no-commit", "HEAD"]);
    });
}

#[test]
fn a_stash_another_worktree_makes_during_the_call_is_not_this_calls() {
    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    f.write("a.txt", "elsewhere\n");
    let foreign = f.git(&["stash", "create"]);
    f.git(&["checkout", "--quiet", "--", "a.txt"]);
    let git = f.effect_git();
    f.fault(Fault::After(
        &["merge", "--autostash", "--ff-only", TARGET],
        Box::new(move || {
            git(&["stash", "store", &foreign]);
        }),
    ));

    let answer = f.integrate(Fallback::None, true);

    assert_eq!(answer, Integrated::FastForwarded { commits: 1 });
    assert_ne!(f.git(&["stash", "list"]), "");
}

#[test]
fn changes_a_refused_call_leaves_stashed_fail_at_restore() {
    let f = fixture();
    f.commit(TARGET, "new.txt", "theirs\n");
    f.write("a.txt", "mine\n");
    f.write("new.txt", "untracked\n");
    // Git puts the changes back itself here; the test then stashes them as git does when it cannot.
    let git = f.effect_git();
    f.fault(Fault::After(
        &["merge", "--autostash", "--ff-only", TARGET],
        Box::new(move || {
            for line in git(&["fsck", "--unreachable", "--no-reflogs"]).lines() {
                if let Some(id) = line.strip_prefix("unreachable commit ")
                    && git(&["log", "-1", "--format=%s", id]).starts_with("On main: autostash")
                {
                    git(&["stash", "store", id]);
                }
            }
        }),
    ));

    let answer = f.integrate(Fallback::None, true);

    assert!(
        matches!(
            answer,
            Integrated::AutostashFailed {
                step: AutostashStep::Restore,
                ..
            }
        ),
        "{answer:?}"
    );
}

#[test]
fn a_status_git_cannot_give_reads_as_not_dirty() {
    let f = fixture();
    f.commit(TARGET, "a.txt", "theirs\n");
    f.write("a.txt", "mine\n");
    f.fault(Fault::Fail(&["status"]));

    assert_eq!(f.integrate(Fallback::None, false), diverged(0, 1));
}

#[test]
fn saved_changes_that_cannot_be_forgotten_are_a_warning() {
    let f = behind_and_dirty(false);
    f.write(".git/packed-refs.lock", "");

    f.fault(Fault::Fail(&["rev-parse", "--git-path", "MERGE_AUTOSTASH"]));

    let (answer, err) = f.integrate_at(&f.repo, TARGET, Fallback::None, true);

    assert!(
        matches!(answer, Ok(Integrated::AutostashFailed { .. })),
        "{answer:?}"
    );
    assert!(
        err.contains(REPO) && err.contains("MERGE_AUTOSTASH"),
        "{err}"
    );
}

#[test]
fn a_span_is_marked_failed_for_a_refusal_that_is_an_error_and_for_no_other() {
    let marked = |f: &Fixture, fallback| {
        let failures = Failures::default();
        let (_, _) = f.integrate_through(&failures, &f.repo, TARGET, fallback, false);
        failures.0.into_inner().expect("the failures")
    };
    let merge = ("git merge".to_owned(), "RepoError".to_owned());

    for fallback in [Fallback::Merge, Fallback::Rebase] {
        let f = fixture();
        f.conflict();
        assert_eq!(marked(&f, fallback), [], "{fallback:?}");
    }

    let f = fixture();
    f.commit(TARGET, "b.txt", "b\n");
    f.write(".git/index.lock", "");
    assert_eq!(marked(&f, Fallback::None), std::slice::from_ref(&merge));

    let f = fixture();
    f.diverge();
    f.write(".git/HEAD.lock", "");
    assert_eq!(marked(&f, Fallback::NoFf).first(), Some(&merge));

    let f = fixture();
    f.conflict();
    let git_dir = f.repo.join(".git");
    f.fault(Fault::NoAbort(git_dir.clone()));
    let _writable = Writable(git_dir);
    assert_eq!(marked(&f, Fallback::Merge), [merge]);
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

/// Has git save changes of its own accord, as a user's configuration can.
fn configure_autostash(f: &Fixture) {
    f.git(&["config", "merge.autoStash", "true"]);
    f.git(&["config", "rebase.autoStash", "true"]);
}

#[test]
fn without_autostash_git_saves_nothing_whatever_its_configuration_says() {
    for (fallback, diverged) in [
        (Fallback::None, false),
        (Fallback::Merge, true),
        (Fallback::Rebase, true),
        (Fallback::NoFf, false),
    ] {
        let f = fixture();
        configure_autostash(&f);
        f.commit(TARGET, "a.txt", "theirs\n");
        if diverged {
            f.commit("main", "ours.txt", "ours\n");
        }
        f.write("a.txt", "mine\n");
        let before = f.head();

        let answer = f.integrate(fallback, false);

        assert_eq!(answer, Integrated::DirtyBlocked, "{fallback:?}");
        assert_eq!(f.head(), before, "{fallback:?}");
        assert_eq!(f.read("a.txt"), "mine\n", "{fallback:?}");
        assert_eq!(f.git(&["stash", "list"]), "", "{fallback:?}");
    }
}

#[test]
fn a_ref_lock_under_a_configured_autostash_leaves_the_changes_in_place() {
    for lock in REF_LOCKS {
        for fallback in [Fallback::None, Fallback::Rebase] {
            for overlapping in [false, true] {
                let f = behind_and_dirty(overlapping);
                configure_autostash(&f);
                let before = f.head();
                let status = f.git(&["status", "--porcelain"]);
                f.write(lock, "");

                let (answer, _) = f.integrate_at(&f.repo, TARGET, fallback, false);

                let case = format!("{lock} {fallback:?} {overlapping}");
                // Git refuses an overlapping change before it meets the lock.
                match answer {
                    Err(GitFailure::Repo(_)) => {}
                    Ok(Integrated::DirtyBlocked) if overlapping => {}
                    other => panic!("{case}: {other:?}"),
                }
                assert_eq!(f.head(), before, "{case}");
                assert_eq!(f.git(&["status", "--porcelain"]), status, "{case}");
                assert_eq!(f.read("a.txt"), "mine\n", "{case}");
                f.assert_nothing_saved_is_pending();
            }
        }
    }
}

#[test]
fn a_held_lock_on_the_merge_result_fails_before_any_file_is_written() {
    for fallback in [Fallback::Merge, Fallback::Rebase, Fallback::NoFf] {
        for autostash in [false, true] {
            let f = fixture();
            f.diverge();
            if autostash {
                f.write("a.txt", "mine\n");
            }
            let before = f.head();
            let status = f.git(&["status", "--porcelain"]);
            f.write(".git/AUTO_MERGE.lock", "");

            let (answer, _) = f.integrate_at(&f.repo, TARGET, fallback, autostash);

            let case = format!("{fallback:?} autostash {autostash}");
            let Err(GitFailure::Repo(error)) = answer else {
                panic!("{case}: {answer:?}");
            };
            let cause = error.stderr.expect("git's cause");
            assert!(
                cause.contains("AUTO_MERGE.lock': File exists"),
                "{case}: {cause}"
            );
            assert_eq!(f.head(), before, "{case}");
            assert_eq!(f.git(&["status", "--porcelain"]), status, "{case}");
            assert_eq!(f.git(&["stash", "list"]), "", "{case}");
            f.assert_nothing_in_progress(&f.repo);
            f.assert_nothing_saved_is_pending();
        }
    }
}
