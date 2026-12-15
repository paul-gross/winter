//! The listing and removal of untracked content, run against the host's git in fixture repositories.

use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use winter_workspace_core::{
    Call, CommandTracer, Exit, Finished, GitFailure, GitOperation, NoTrace, OsFiles, OsPrograms,
    PinPorts, ProcessEnv, Removed, RepoError, RepoMessage, RunPrograms, Selected, list, remove,
};
use winter_workspace_test_support::{
    CommitSpec, Exit as ChildExit, Git, PinnedEnv, TempTree, invoke,
};

#[path = "support/failed_spans.rs"]
mod failed_spans;
#[path = "support/programs.rs"]
mod programs;
use failed_spans::Failures;

/// A worktree with a committed `tracked.txt` and a committed `.gitignore` that ignores `*.log`.
struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    path: PathBuf,
}

fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let git = Git::new(&tree).expect("git");
    let path = tree.root().join("workspace/alpha/api");
    git.init(&path, "main").expect("a repository");
    let first = CommitSpec {
        message: "one".to_owned(),
        files: vec![
            (".gitignore".to_owned(), b"*.log\n".to_vec()),
            ("tracked.txt".to_owned(), b"one\n".to_vec()),
        ],
        ..CommitSpec::default()
    };
    git.commit(&path, &first).expect("a commit");
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        programs,
        path,
    }
}

fn selected(path: &Path) -> Selected {
    Selected {
        env: "alpha".to_owned(),
        repo: "api".to_owned(),
        path: path.to_path_buf(),
        main_branch: "main".to_owned(),
        pinned: false,
        nested: false,
    }
}

fn ports<'p>(programs: &'p OsPrograms, tracer: &'p dyn CommandTracer) -> PinPorts<'p> {
    PinPorts {
        files: &OsFiles,
        writer: &OsFiles,
        programs,
        tracer,
    }
}

impl Fixture {
    fn write(&self, name: &str) {
        let file = self.path.join(name);
        fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        fs::write(file, format!("{name}\n")).expect("a file");
    }

    fn holds(&self, name: &str) -> bool {
        self.path.join(name).exists()
    }

    fn list(&self) -> Vec<String> {
        let ports = ports(&self.programs, &NoTrace);
        list(&ports, &selected(&self.path)).expect("a listing")
    }

    fn remove(&self) -> Removed {
        remove(&ports(&self.programs, &NoTrace), &selected(&self.path))
    }
}

/// The program port that starts programs under `env`.
fn under(env: &PinnedEnv) -> OsPrograms {
    let variables = env
        .variables()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
    OsPrograms::new(&ProcessEnv::from_vars(variables), false)
}

fn sorted(mut paths: Vec<String>) -> Vec<String> {
    paths.sort();
    paths
}

fn repo_error(failure: Option<GitFailure>) -> Box<RepoError> {
    match failure {
        Some(GitFailure::Repo(error)) => error,
        other => panic!("no repo error: {other:?}"),
    }
}

#[test]
fn untracked_content_is_listed_and_removed_and_nothing_else_is() {
    let fixture = fixture();
    fixture.write("new.txt");
    fs::create_dir(fixture.path.join("empty")).expect("a directory");
    fixture.write("kept.log");
    let nested = fixture.path.join("vendored");
    Git::new(&fixture.tree)
        .expect("git")
        .init(&nested, "main")
        .expect("a nested repository");
    fs::write(fixture.path.join("tracked.txt"), "changed\n").expect("a change");

    let expected = ["empty/", "new.txt"].map(str::to_owned);
    assert_eq!(sorted(fixture.list()), expected);
    assert!(fixture.holds("new.txt") && fixture.holds("empty"));

    let removed = fixture.remove();

    assert!(removed.failure.is_none(), "{removed:?}");
    assert_eq!(sorted(removed.paths), expected);
    assert!(!fixture.holds("new.txt") && !fixture.holds("empty"));
    assert!(fixture.holds("kept.log"));
    assert!(fixture.holds("vendored/.git"));
    let tracked = fs::read_to_string(fixture.path.join("tracked.txt")).expect("the file");
    assert_eq!(tracked, "changed\n");
}

#[test]
fn a_name_with_a_space_or_a_non_ascii_character_is_one_path_as_git_quotes_it() {
    let fixture = fixture();
    fixture.write("two words");
    fixture.write("café");
    // Git's own quoting of each name, as the host's git writes it.
    let git = Git::new(&fixture.tree).expect("git");
    let printed = git
        .run(&fixture.path, &["clean", "-nd"])
        .expect("a listing");
    let expected: Vec<String> = printed
        .lines()
        .filter_map(|line| line.strip_prefix("Would remove "))
        .map(str::to_owned)
        .collect();
    assert_eq!(expected.len(), 2, "{printed}");
    assert!(
        expected.contains(&"\"caf\\303\\251\"".to_owned()),
        "{printed}"
    );
    assert!(
        expected.iter().any(|path| path.contains("two words")),
        "{printed}"
    );

    assert_eq!(fixture.list(), expected);
    let removed = fixture.remove();

    assert!(removed.failure.is_none(), "{removed:?}");
    assert_eq!(removed.paths, expected);
    assert!(!fixture.holds("two words") && !fixture.holds("café"));
}

#[test]
fn a_name_that_starts_or_ends_in_a_space_is_reported_whole() {
    let fixture = fixture();
    fixture.write("trail ");
    fixture.write(" lead");
    let expected = [" lead", "trail "].map(str::to_owned);

    assert_eq!(sorted(fixture.list()), expected);
    let removed = fixture.remove();

    assert!(removed.failure.is_none(), "{removed:?}");
    assert_eq!(sorted(removed.paths), expected);
}

#[test]
fn a_name_is_quoted_whatever_the_configuration_says() {
    let fixture = fixture();
    Git::new(&fixture.tree)
        .expect("git")
        .run(&fixture.path, &["config", "core.quotePath", "false"])
        .expect("the setting");
    // Two names that are not UTF-8, which would read as one if git wrote their bytes.
    for name in [b"x\xfe", b"x\xff"] {
        let file = fixture.path.join(OsStr::from_bytes(name));
        fs::write(file, "x\n").expect("a file");
    }
    let expected = [r#""x\376""#, r#""x\377""#].map(str::to_owned);

    assert_eq!(sorted(fixture.list()), expected);
    let removed = fixture.remove();

    assert!(removed.failure.is_none(), "{removed:?}");
    assert_eq!(sorted(removed.paths), expected);
}

/// A stand-in git, first on the pinned `PATH`, whose output is in German unless each of the three variables
/// that decide its language is `C`. It records the arguments of each call.
fn translating_git(tree: &TempTree) {
    let calls = tree.root().join("calls/git");
    let script = format!(
        "#!/bin/sh\n\
         echo \"$*\" >>'{}'\n\
         case \"$LC_ALL $LANGUAGE $LC_MESSAGES $*\" in\n\
         'C C C '*-nd) echo 'Would remove new.txt' ;;\n\
         'C C C '*-fd) echo 'Removing new.txt' ;;\n\
         *) echo 'Würde new.txt löschen' ;;\n\
         esac\n",
        calls.display()
    );
    let source = tree.root().join("tmp/git");
    fs::write(&source, script).expect("the script");
    // A child writes the executable: a file this process holds open for writing, or a child of another test
    // inherited that way, cannot be started.
    let mut install = tree.invocation(Path::new("/usr/bin/install"));
    let stub = tree.root().join("bin/git");
    install.args = vec!["-m".into(), "755".into(), source.into(), stub.into()];
    let installed = invoke(install).expect("install");
    assert_eq!(installed.exit, ChildExit::Code(0), "{installed:?}");
}

#[test]
fn a_translated_locale_of_the_caller_does_not_change_what_is_read() {
    let mut fixture = fixture();
    translating_git(&fixture.tree);
    let mut env = fixture.tree.env();
    for name in ["LANG", "LC_ALL", "LC_MESSAGES"] {
        env.set(name, "de_DE.UTF-8");
    }
    env.set("LANGUAGE", "de");
    fixture.programs = under(&env);

    assert_eq!(fixture.list(), ["new.txt"]);
    let removed = fixture.remove();

    assert!(removed.failure.is_none(), "{removed:?}");
    assert_eq!(removed.paths, ["new.txt"]);
    let calls = fs::read_to_string(fixture.tree.root().join("calls/git")).expect("the calls");
    assert_eq!(
        calls,
        "-c core.quotePath=true clean -nd\n-c core.quotePath=true clean -fd\n"
    );
}

#[test]
fn an_inherited_git_directory_does_not_redirect_the_removal() {
    let mut fixture = fixture();
    fixture.write("new.txt");
    let other = fixture.tree.root().join("other");
    Git::new(&fixture.tree)
        .expect("git")
        .init(&other, "main")
        .expect("another repository");
    fs::write(other.join("bystander"), "kept\n").expect("a file");
    let mut env = fixture.tree.env();
    env.set(
        "GIT_DIR",
        other.join(".git").to_str().expect("a UTF-8 path"),
    );
    env.set("GIT_WORK_TREE", other.to_str().expect("a UTF-8 path"));
    fixture.programs = under(&env);

    let removed = fixture.remove();

    assert_eq!(removed.paths, ["new.txt"], "{removed:?}");
    assert!(other.join("bystander").exists());
}

#[test]
fn a_removal_that_fails_part_way_answers_what_is_gone() {
    let fixture = fixture();
    fixture.write("gone.txt");
    fixture.write("locked/held.txt");
    let locked = fixture.path.join("locked");
    fs::set_permissions(&locked, Permissions::from_mode(0o555)).expect("read only");
    let spans = Failures::default();

    let removed = remove(&ports(&fixture.programs, &spans), &selected(&fixture.path));
    fs::set_permissions(&locked, Permissions::from_mode(0o755)).expect("writable");

    assert_eq!(removed.paths, ["gone.txt"]);
    assert!(!fixture.holds("gone.txt"));
    assert!(fixture.holds("locked/held.txt"));
    let error = repo_error(removed.failure);
    assert_eq!(
        error.message,
        RepoMessage::GitFailure {
            operation: GitOperation::Clean,
            repo: "api".to_owned(),
        }
    );
    assert_eq!(error.exit, Some(1));
    assert!(error.stderr.is_some(), "{error:?}");
    assert_eq!(
        *spans.0.lock().expect("the failures"),
        [("git clean".to_owned(), "RepoError".to_owned())]
    );
}

#[test]
fn a_directory_that_is_no_repository_is_refused_and_nothing_is_removed() {
    let fixture = fixture();
    // A plain directory inside a repository, where git would answer for the repository above.
    fixture.write("plain/new.txt");
    let plain = selected(&fixture.path.join("plain"));
    let ports = ports(&fixture.programs, &NoTrace);
    let expected = RepoMessage::NotAGitWorktree {
        path: plain.path.clone(),
    };

    let listed = list(&ports, &plain);
    let removed = remove(&ports, &plain);

    assert_eq!(repo_error(listed.err()).message, expected);
    assert!(removed.paths.is_empty(), "{removed:?}");
    assert_eq!(repo_error(removed.failure).message, expected);
    assert!(fixture.holds("plain/new.txt"));
}

/// A program port whose every call ends with `code` and writes `stdout`, and records the arguments and the
/// variables it was given.
struct Answers {
    code: i32,
    stdout: &'static str,
    calls: Mutex<Vec<(String, String)>>,
}

impl Answers {
    fn new(code: i32, stdout: &'static str) -> Self {
        let calls = Mutex::default();
        Self {
            code,
            stdout,
            calls,
        }
    }
}

impl RunPrograms for Answers {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<_> = call.args.iter().map(|arg| arg.to_string_lossy()).collect();
        let env: Vec<_> = call
            .env
            .iter()
            .map(|(name, value)| format!("{}={}", name.to_string_lossy(), value.to_string_lossy()))
            .collect();
        let mut calls = self.calls.lock().expect("the calls");
        calls.push((args.join(" "), env.join(" ")));
        Ok(Finished {
            exit: Exit::Code(self.code),
            stdout: self.stdout.into(),
            stderr: Vec::new(),
        })
    }
}

fn ports_over<'p>(programs: &'p Answers, tracer: &'p dyn CommandTracer) -> PinPorts<'p> {
    PinPorts {
        files: &OsFiles,
        writer: &OsFiles,
        programs,
        tracer,
    }
}

#[test]
fn an_output_that_is_not_recognised_is_the_failure_of_both_calls() {
    let fixture = fixture();
    let programs = Answers::new(0, "Deleted notes.txt\n");
    let spans = Failures::default();
    let ports = ports_over(&programs, &spans);
    let wt = selected(&fixture.path);
    let expected = RepoMessage::UnrecognisedClean {
        path: fixture.path.clone(),
        line: "Deleted notes.txt".to_owned(),
    };

    let listed = list(&ports, &wt);
    let removed = remove(&ports, &wt);

    assert_eq!(repo_error(listed.err()).message, expected);
    assert!(removed.paths.is_empty(), "{removed:?}");
    assert_eq!(repo_error(removed.failure).message, expected);
    let locale = "LC_ALL=C LANGUAGE=C LC_MESSAGES=C".to_owned();
    assert_eq!(
        *programs.calls.lock().expect("the calls"),
        [
            (
                "-c core.quotePath=true clean -nd".to_owned(),
                locale.clone()
            ),
            ("-c core.quotePath=true clean -fd".to_owned(), locale),
        ]
    );
    let marked = ("git clean".to_owned(), "RepoError".to_owned());
    assert_eq!(
        *spans.0.lock().expect("the failures"),
        [marked.clone(), marked]
    );
}

#[test]
fn a_listing_that_exits_non_zero_fails_whatever_it_named() {
    let fixture = fixture();
    let programs = Answers::new(1, "Would remove new.txt\n");
    let spans = Failures::default();

    let listed = list(&ports_over(&programs, &spans), &selected(&fixture.path));

    let error = repo_error(listed.err());
    assert_eq!(
        error.message,
        RepoMessage::GitFailure {
            operation: GitOperation::Clean,
            repo: "api".to_owned(),
        }
    );
    assert_eq!(error.exit, Some(1));
    assert_eq!(
        *spans.0.lock().expect("the failures"),
        [("git clean".to_owned(), "RepoError".to_owned())]
    );
}
