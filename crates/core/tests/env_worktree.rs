//! `reconcile_worktree` against the host's git and `/bin/sh` in fixture workspaces.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Action, EnvWorktree, InitEvent, Nesting, OsFiles, OsPrograms, PinPorts, ProcessEnv,
    load_workspace, reconcile_worktree,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/spans.rs"]
#[allow(dead_code)]
mod spans;
use spans::Spans;

#[path = "support/programs.rs"]
mod programs;

const PROJECT: &str =
    "[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n";

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    env: ProcessEnv,
    programs: OsPrograms,
}

/// A workspace with the source checkout of `api`, the environment directory `alpha`, and a configuration of
/// `settings`, then the `api` entry with the keys `project`.
fn fixture(settings: &str, project: &str) -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let first = CommitSpec {
        message: "one".to_owned(),
        files: vec![("a.txt".to_owned(), b"a\n".to_vec())],
        ..CommitSpec::default()
    };
    let root = WorkspaceBuilder::new(&tree)
        .config(&format!("{settings}{PROJECT}{project}"))
        .remote("api", vec![first])
        .project("api")
        .build()
        .expect("a workspace")
        .root;
    std::fs::create_dir(root.join("alpha")).expect("an environment directory");
    let env = ProcessEnv::from_vars(
        tree.env()
            .variables()
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        root,
        env,
        programs,
    }
}

type Ran = (Vec<InitEvent>, bool);

impl Fixture {
    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        Git::new(&self.tree)
            .expect("git")
            .run(cwd, args)
            .expect("git output")
            .trim()
            .to_owned()
    }

    fn source(&self) -> PathBuf {
        self.root.join("projects/api")
    }

    fn location(&self) -> PathBuf {
        self.root.join("alpha/api")
    }

    /// Reconciles the worktree of `api` in `alpha`.
    fn run(&self, inferred: Option<&str>) -> Ran {
        let workspace = load_workspace(&OsFiles, &self.root).expect("a configuration");
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &self.programs,
            tracer: &Spans::default(),
        };
        let worktree = EnvWorktree {
            project: &workspace.config.project_repositories[0],
            source: self.source(),
            location: self.location(),
            env: "alpha",
            inferred,
        };
        let nesting = Nesting::new(&ports, &self.env, &self.root);
        let mut events = Vec::new();
        let succeeded = reconcile_worktree(
            &ports,
            &self.env,
            &workspace,
            &worktree,
            &nesting,
            &mut |event| {
                events.push(event);
            },
        );
        (events, succeeded)
    }

    /// What the repository of the source checkout holds as configuration.
    fn config(&self) -> Vec<u8> {
        std::fs::read(self.source().join(".git/config")).expect("a configuration")
    }

    fn upstream(&self, branch: &str) -> (String, String) {
        let key = |name: &str| format!("branch.{branch}.{name}");
        let read = |name: &str| {
            self.git(
                &self.source(),
                &["config", "--default", "", "--get", &key(name)],
            )
        };
        (read("remote"), read("merge"))
    }

    fn push_default(&self) -> String {
        self.git(
            &self.source(),
            &["config", "--default", "", "--get", "push.default"],
        )
    }

    /// The worktree of `api` in `alpha`, on the new branch `alpha`, made without the library.
    fn add_worktree(&self) {
        Git::new(&self.tree)
            .expect("git")
            .add_worktree(&self.source(), &self.location(), "alpha", "main")
            .expect("a worktree");
    }
}

fn actions(ran: &Ran) -> Vec<(Action, &str)> {
    ran.0
        .iter()
        .filter_map(|event| match event {
            InitEvent::RepoAction { action, detail, .. } => Some((*action, detail.as_str())),
            _ => None,
        })
        .collect()
}

fn errors(ran: &Ran) -> Vec<&str> {
    ran.0
        .iter()
        .filter_map(|event| match event {
            InitEvent::RepoError { repo, error } => {
                assert_eq!(repo, "api");
                Some(error.as_str())
            }
            _ => None,
        })
        .collect()
}

fn output(ran: &Ran) -> Vec<&str> {
    ran.0
        .iter()
        .filter_map(|event| match event {
            InitEvent::CmdOutputLine { line, .. } => Some(line.as_str()),
            _ => None,
        })
        .collect()
}

fn done(ran: &Ran) {
    assert!(ran.1, "{:?}", ran.0);
    assert_eq!(errors(ran), [""; 0]);
}

/// The one event of a location that is not a worktree of the project: nothing after it ran.
fn assert_refused(f: &Fixture, ran: &Ran, case: &str) {
    let error = format!(
        "{location} is not a worktree of the source checkout of api\n  cwd: {location} (failed at location; \
         not attempted: identity, excludes, tracking, cmd)",
        location = f.location().display()
    );
    assert!(!ran.1, "{case}");
    assert_eq!(
        ran.0,
        [InitEvent::RepoError {
            repo: "api".to_owned(),
            error,
        }],
        "{case}"
    );
}

/// Settings and project keys that give every step after location something to do.
const IDENTITY: &str = "git_excludes = ['shared.log']\n[git.user]\nname = 'Fixture'\nemail = 'fixture@fixture.invalid'\n";
const SETUP: &str = "git_excludes = ['own.log']\ncmd = ['pwd', 'pwd -P']\n";

#[test]
fn an_absent_location_is_created_on_a_new_branch_from_the_local_main() {
    let f = fixture("", "");
    let local = CommitSpec {
        message: "local".to_owned(),
        files: vec![("b.txt".to_owned(), b"b\n".to_vec())],
        ..CommitSpec::default()
    };
    let main = Git::new(&f.tree)
        .expect("git")
        .commit(&f.source(), &local)
        .expect("a local commit");

    let ran = f.run(None);

    done(&ran);
    assert_eq!(
        ran.0,
        [InitEvent::RepoAction {
            repo: "api".to_owned(),
            location: f.location().display().to_string(),
            action: Action::WorktreeCreated,
            detail: String::new(),
        }]
    );
    assert_eq!(
        f.git(&f.location(), &["symbolic-ref", "HEAD"]),
        "refs/heads/alpha"
    );
    assert_eq!(f.git(&f.location(), &["rev-parse", "HEAD"]), main);
    assert_eq!(f.upstream("alpha"), (String::new(), String::new()));
}

#[test]
fn an_existing_local_branch_is_checked_out_and_reported_the_same() {
    let f = fixture("", "");
    f.git(&f.source(), &["branch", "--no-track", "alpha", "main"]);
    let branch = f.git(&f.source(), &["rev-parse", "alpha"]);

    let ran = f.run(None);

    done(&ran);
    assert_eq!(actions(&ran), [(Action::WorktreeCreated, "")]);
    assert_eq!(
        f.git(&f.location(), &["symbolic-ref", "HEAD"]),
        "refs/heads/alpha"
    );
    assert_eq!(f.git(&f.location(), &["rev-parse", "HEAD"]), branch);
}

#[test]
fn a_registered_worktree_of_the_project_exists() {
    let f = fixture("", "");
    f.add_worktree();

    let ran = f.run(None);

    done(&ran);
    assert_eq!(actions(&ran), [(Action::Exists, "")]);
}

#[test]
fn what_is_not_the_projects_worktree_is_refused_and_no_later_step_runs() {
    for case in [
        "a directory",
        "a file",
        "a clone",
        "a link",
        "a dangling link",
    ] {
        let f = fixture(IDENTITY, SETUP);
        let location = f.location();
        let elsewhere = f.root.join("beta/api");
        match case {
            "a directory" => std::fs::create_dir(&location).expect("a directory"),
            "a file" => std::fs::write(&location, "x").expect("a file"),
            "a clone" => Git::new(&f.tree)
                .expect("git")
                .clone_remote("api", &location)
                .expect("a clone"),
            "a link" => {
                Git::new(&f.tree)
                    .expect("git")
                    .add_worktree(&f.source(), &elsewhere, "beta", "main")
                    .expect("a worktree");
                symlink(&elsewhere, &location).expect("a link");
            }
            _ => symlink(&elsewhere, &location).expect("a link"),
        }
        let before = (
            f.config(),
            std::fs::read(f.source().join(".git/info/exclude")).ok(),
        );

        let ran = f.run(Some("origin/main"));

        assert_refused(&f, &ran, case);
        assert_eq!(
            (
                f.config(),
                std::fs::read(f.source().join(".git/info/exclude")).ok()
            ),
            before,
            "{case}"
        );
        if case == "a dangling link" {
            assert!(!f.root.join("beta").exists(), "nothing at the target");
        }
    }
}

#[test]
fn an_environment_directory_replaced_by_a_link_gets_nothing() {
    let f = fixture(IDENTITY, SETUP);
    let outside = f.tree.root().join("outside");
    std::fs::create_dir(&outside).expect("a directory");
    std::fs::remove_dir(f.root.join("alpha")).expect("no environment directory");
    symlink(&outside, f.root.join("alpha")).expect("a link");

    let ran = f.run(None);

    assert_refused(&f, &ran, "a linked environment directory");
    assert!(snapshot(&outside).is_empty(), "{:?}", snapshot(&outside));
}

#[test]
fn identity_excludes_and_commands_apply_to_the_worktree() {
    let f = fixture(IDENTITY, SETUP);

    let ran = f.run(None);

    done(&ran);
    assert_eq!(
        actions(&ran),
        [
            (Action::WorktreeCreated, ""),
            (Action::ExcludesUpdated, "shared.log, own.log")
        ]
    );
    let location = f.location().display().to_string();
    assert_eq!(output(&ran), [location.as_str(), location.as_str()]);
    for (key, value) in [
        ("user.name", "Fixture"),
        ("user.email", "fixture@fixture.invalid"),
    ] {
        assert_eq!(f.git(&f.location(), &["config", "--local", key]), value);
    }
    let excludes = std::fs::read_to_string(f.source().join(".git/info/exclude"))
        .expect("the common exclude file");
    assert!(
        excludes.ends_with("# winter-managed\nshared.log\nown.log\n"),
        "{excludes}"
    );
}

#[test]
fn an_identity_failure_ends_the_run() {
    let f = fixture(IDENTITY, "pinned = true\ncmd = ['printf ran']\n");
    f.add_worktree();
    std::fs::write(f.source().join(".git/config.lock"), "").expect("a held lock");

    let ran = f.run(None);

    assert!(!ran.1);
    assert_eq!(actions(&ran), [(Action::Exists, "")]);
    assert_eq!(output(&ran), [""; 0]);
    let errors = errors(&ran);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].ends_with("(failed at identity; not attempted: excludes, tracking, cmd)"),
        "{}",
        errors[0]
    );
}

#[test]
fn an_excludes_failure_ends_the_run() {
    let f = fixture(IDENTITY, "pinned = true\ncmd = ['printf ran']\n");
    f.add_worktree();
    // A directory where the exclude file belongs cannot be written.
    std::fs::create_dir_all(f.source().join(".git/info/exclude")).expect("a directory");

    let ran = f.run(None);

    assert!(!ran.1);
    assert_eq!(actions(&ran), [(Action::Exists, "")]);
    assert_eq!(output(&ran), [""; 0]);
    let errors = errors(&ran);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].ends_with("(failed at excludes; not attempted: tracking, cmd)"),
        "{}",
        errors[0]
    );
}

#[test]
fn a_pinned_worktree_tracks_the_main_branch_and_is_written_once() {
    let f = fixture("", "pinned = true\n");

    let first = f.run(Some("origin/other"));
    let written = f.config();
    let second = f.run(Some("origin/other"));

    done(&first);
    done(&second);
    assert_eq!(
        actions(&first),
        [
            (Action::WorktreeCreated, ""),
            (
                Action::PinnedTrackingSet,
                "origin/main, push.default=upstream"
            )
        ]
    );
    assert_eq!(actions(&second), [(Action::Exists, "")]);
    assert_eq!(
        f.upstream("alpha"),
        ("origin".to_owned(), "refs/heads/main".to_owned())
    );
    assert_eq!(f.push_default(), "upstream");
    assert_eq!(f.config(), written);
}

#[test]
fn a_pinned_worktree_is_written_only_what_it_lacks() {
    let f = fixture("", "pinned = true\n");
    f.add_worktree();
    f.git(&f.location(), &["config", "branch.alpha.remote", "origin"]);
    f.git(
        &f.location(),
        &["config", "branch.alpha.merge", "refs/heads/main"],
    );

    let ran = f.run(None);

    done(&ran);
    assert_eq!(
        actions(&ran),
        [
            (Action::Exists, ""),
            (Action::PinnedTrackingSet, "push.default=upstream")
        ]
    );
}

#[test]
fn a_created_worktree_takes_the_inferred_upstream() {
    let f = fixture("", "");

    let ran = f.run(Some("origin/feature/x"));

    done(&ran);
    assert_eq!(
        actions(&ran),
        [
            (Action::WorktreeCreated, ""),
            (Action::UpstreamInferred, "origin/feature/x")
        ]
    );
    assert_eq!(
        f.upstream("alpha"),
        ("origin".to_owned(), "refs/heads/feature/x".to_owned())
    );
    assert_eq!(f.push_default(), "upstream");
}

#[test]
fn an_existing_worktree_that_tracks_nothing_takes_the_inferred_upstream() {
    let f = fixture("", "");
    f.add_worktree();

    let ran = f.run(Some("origin/feature/x"));

    done(&ran);
    assert_eq!(
        actions(&ran),
        [
            (Action::Exists, ""),
            (Action::UpstreamInferred, "origin/feature/x")
        ]
    );
}

#[test]
fn an_existing_worktree_keeps_its_own_tracking() {
    let f = fixture("", "");
    f.add_worktree();
    f.git(&f.location(), &["config", "branch.alpha.remote", "origin"]);
    f.git(
        &f.location(),
        &["config", "branch.alpha.merge", "refs/heads/mine"],
    );
    let before = f.config();

    let ran = f.run(Some("origin/feature/x"));

    done(&ran);
    assert_eq!(actions(&ran), [(Action::Exists, "")]);
    assert_eq!(f.config(), before);
}

#[test]
fn a_worktree_added_on_an_existing_branch_keeps_its_tracking() {
    let f = fixture("", "");
    f.git(&f.source(), &["branch", "--no-track", "alpha", "main"]);
    f.git(&f.source(), &["config", "branch.alpha.remote", "origin"]);
    f.git(
        &f.source(),
        &["config", "branch.alpha.merge", "refs/heads/mine"],
    );
    let before = f.config();

    let ran = f.run(Some("origin/feature/x"));

    done(&ran);
    assert_eq!(actions(&ran), [(Action::WorktreeCreated, "")]);
    assert_eq!(f.config(), before);
}

#[test]
fn a_new_branch_takes_the_inferred_upstream_over_a_leftover_one() {
    let f = fixture("", "");
    f.git(&f.source(), &["config", "branch.alpha.remote", "origin"]);
    f.git(
        &f.source(),
        &["config", "branch.alpha.merge", "refs/heads/leftover"],
    );

    let ran = f.run(Some("origin/feature/x"));

    done(&ran);
    assert_eq!(
        actions(&ran),
        [
            (Action::WorktreeCreated, ""),
            (Action::UpstreamInferred, "origin/feature/x")
        ]
    );
    assert_eq!(
        f.upstream("alpha"),
        ("origin".to_owned(), "refs/heads/feature/x".to_owned())
    );
}

#[test]
fn without_an_inferred_upstream_nothing_is_written() {
    let f = fixture("", "");
    f.add_worktree();
    let before = f.config();

    let ran = f.run(None);

    done(&ran);
    assert_eq!(actions(&ran), [(Action::Exists, "")]);
    assert_eq!(f.config(), before);
}

#[test]
fn a_detached_pinned_worktree_fails_tracking_and_still_runs_its_commands() {
    let f = fixture("", "pinned = true\ncmd = ['printf ran']\n");
    f.add_worktree();
    f.git(&f.location(), &["checkout", "--quiet", "--detach"]);

    let ran = f.run(None);

    let location = f.location().display().to_string();
    assert!(!ran.1);
    assert_eq!(
        actions(&ran),
        [(Action::Exists, ""), (Action::WorktreeDetached, "")]
    );
    assert_eq!(
        errors(&ran),
        [format!(
            "set-upstream-to origin/main failed at {location}: HEAD is detached\n  cwd: {location} \
             (failed at tracking)"
        )]
    );
    assert_eq!(output(&ran), ["ran"]);
}

#[test]
fn a_worktree_on_another_branch_is_reported_and_its_tracking_left_alone() {
    for project in ["", "pinned = true\n"] {
        let f = fixture("", project);
        f.add_worktree();
        f.git(&f.location(), &["checkout", "--quiet", "-b", "side"]);
        let before = f.config();

        let ran = f.run(Some("origin/feature/x"));

        done(&ran);
        assert_eq!(
            actions(&ran),
            [(Action::Exists, ""), (Action::WorktreeParked, "side")]
        );
        assert_eq!(f.config(), before);
    }
}

#[test]
fn a_tracking_failure_and_a_failing_command_are_both_reported() {
    let f = fixture("", "pinned = true\ncmd = ['exit 9']\n");
    f.add_worktree();
    std::fs::write(f.source().join(".git/config.lock"), "").expect("a held lock");

    let ran = f.run(None);

    assert!(!ran.1);
    let errors = errors(&ran);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].ends_with("(failed at tracking)"), "{}", errors[0]);
    assert_eq!(errors[1], "`exit 9` exited with code 9 (failed at cmd)");
}
