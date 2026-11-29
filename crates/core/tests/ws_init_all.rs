//! `ws init --all` through its public command, with isolated repositories and pinned children.
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use serde_json::Value;
use winter_workspace_core::Termination;
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const STATE: &str = ".winter/state.toml";

/// A project that is cloned from the fixture's remote and whose command records each run.
fn seeded(name: &str) -> String {
    format!(
        "[[project_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n\
         cmd = [\"printf 'setup\\n' >> runs\"]\n"
    )
}

/// A repository of `kind` whose clone fails.
fn unclonable(kind: &str, name: &str) -> String {
    format!("[[{kind}_repository]]\nname = '{name}'\nurl = '/nonexistent/{name}.git'\n")
}

/// A workspace that is a repository, whose configuration is `config`, with the source checkout of each of
/// `sources`.
fn fixture(config: &str, sources: &[&str]) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree)
        .config(config)
        .root_repository("");
    for name in sources {
        let seed = CommitSpec {
            message: "seed".into(),
            files: vec![("README".into(), b"fixture\n".to_vec())],
            ..CommitSpec::default()
        };
        builder = builder.remote(name, vec![seed]).project(name);
    }
    builder.build().expect("workspace");
    tree
}

fn invocation(tree: &TempTree, args: &[&str]) -> InProcess {
    InProcess::new(args)
        .cwd(&tree.workspace_dir())
        .pinned(&tree.env())
}

fn create(tree: &TempTree, env: &str) {
    invocation(tree, &["ws", "init", env, "--json"])
        .run()
        .events(0, "ws init <env>");
}

fn all(tree: &TempTree) -> Ended {
    invocation(tree, &["ws", "init", "--all", "--json"]).run()
}

/// The events on the stdout of a run that may also have written warnings.
fn events(ended: &Ended) -> Vec<Value> {
    ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect()
}

/// The targets that began, in order.
fn targets(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .filter(|event| event["type"] == "target_started")
        .map(|event| event["target"].as_str().expect("a target"))
        .collect()
}

fn succeeded(events: &[Value], target: &str) -> bool {
    events
        .iter()
        .find(|event| event["type"] == "target_completed" && event["target"] == target)
        .and_then(|event| event["success"].as_bool())
        .unwrap_or_else(|| panic!("{target} did not complete: {events:?}"))
}

fn path(tree: &TempTree, relative: &str) -> PathBuf {
    tree.workspace_dir().join(relative)
}

fn read(tree: &TempTree, relative: &str) -> String {
    fs::read_to_string(path(tree, relative)).expect("fixture file")
}

fn git(tree: &TempTree, relative: &str, args: &[&str]) -> String {
    Git::new(tree)
        .expect("git")
        .run(&path(tree, relative), args)
        .expect("fixture git")
        .trim()
        .to_owned()
}

/// A worktree of `projects/api` at `relative`, on the new branch `branch`, made without the library.
fn add_worktree(tree: &TempTree, relative: &str, branch: &str) {
    Git::new(tree)
        .expect("git")
        .add_worktree(
            &path(tree, "projects/api"),
            &path(tree, relative),
            branch,
            "main",
        )
        .expect("a worktree");
}

#[test]
fn every_environment_is_found_and_reconciled_after_the_workspace_part_in_name_order() {
    let tree = fixture(&seeded("api"), &["api"]);
    create(&tree, "beta");
    create(&tree, "alpha");

    let ended = all(&tree);

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stderr, "");
    let rows = events(&ended);
    assert_eq!(targets(&rows), ["projects/", "alpha", "beta"]);
    for target in targets(&rows) {
        assert!(succeeded(&rows, target), "{target}");
    }
    for env in ["alpha", "beta"] {
        assert_eq!(read(&tree, &format!("{env}/api/runs")), "setup\nsetup\n");
    }
}

#[test]
fn a_registration_whose_directory_is_gone_is_warned_and_not_recreated() {
    let tree = fixture(&seeded("api"), &["api"]);
    create(&tree, "alpha");
    create(&tree, "beta");
    fs::remove_dir_all(path(&tree, "beta")).expect("beta removed");

    let ended = all(&tree);

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    assert_eq!(
        ended.stderr,
        format!(
            "worktree registration {} names env beta, whose directory is gone: not recreated\n",
            path(&tree, "beta/api").display()
        )
    );
    assert_eq!(targets(&events(&ended)), ["projects/", "alpha"]);
    assert!(!path(&tree, "beta").exists());
    let registered = git(&tree, "projects/api", &["worktree", "list", "--porcelain"]);
    assert!(registered.contains("beta/api"), "{registered}");
}

#[test]
fn a_registration_under_a_directory_that_names_no_environment_is_skipped_with_the_fault() {
    let tree = fixture(&seeded("api"), &["api"]);
    add_worktree(&tree, "projects/odd", "odd");
    add_worktree(&tree, ".x/api", "hidden");

    let ended = all(&tree);

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    for fault in [
        "environment name \"projects\" is reserved",
        "environment name \".x\" starts with '.'",
    ] {
        assert_eq!(
            ended.stderr.matches(fault).count(),
            1,
            "{fault}: {}",
            ended.stderr
        );
    }
    assert_eq!(targets(&events(&ended)), ["projects/"]);
    assert!(!read(&tree, ".git/info/exclude").contains("winter-dir/.x"));
}

#[test]
fn without_the_first_source_checkout_nothing_is_found_and_the_workspace_part_still_runs() {
    let config = [unclonable("project", "ghost"), seeded("api")].concat();
    let tree = fixture(&config, &["api"]);
    add_worktree(&tree, "alpha/api", "alpha");

    let ended = all(&tree);

    assert_eq!(ended.termination.exit_code(), 1);
    let rows = events(&ended);
    assert_eq!(targets(&rows), ["projects/"]);
    assert!(!succeeded(&rows, "projects/"));
    assert!(!path(&tree, "projects/ghost").exists());
    assert_eq!(read(&tree, "projects/api/runs"), "setup\n");
    assert!(!path(&tree, "alpha/api/runs").exists());
}

#[test]
fn each_registry_finding_is_warned_once_before_the_first_environment() {
    let config = format!(
        "env_aliases = ['alpha']\nenvs_per_workspace = 40\n{}",
        seeded("api")
    );
    let tree = fixture(&config, &["api"]);
    create(&tree, "alpha");
    git(&tree, "alpha/api", &["checkout", "-b", "elsewhere"]);
    fs::write(
        path(&tree, STATE),
        "[env_index]\nalpha = 1\nfar = 99\none = 20\ntwo = 20\n",
    )
    .expect("a state file");

    let ended = invocation(&tree, &["ws", "init", "--all"]).run();

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}: {}",
        ended.termination,
        ended.stderr
    );
    let parked = format!(
        "[api] warning: {} is on elsewhere, not alpha; tracking left as it is\n",
        path(&tree, "alpha/api").display()
    );
    assert_eq!(
        ended.stderr,
        format!(
            "env far is recorded at index 99, which is out of range\n\
             index 20 is recorded for more than one env: one, two\n{parked}"
        )
    );
}

#[test]
fn one_failure_stops_no_later_environment_and_fails_the_run() {
    let tree = fixture(&seeded("api"), &["api"]);
    create(&tree, "alpha");
    create(&tree, "beta");
    // The registration stays, and what is at its location is no worktree.
    fs::remove_dir_all(path(&tree, "alpha/api")).expect("the worktree removed");
    fs::create_dir(path(&tree, "alpha/api")).expect("a plain directory");

    let ended = all(&tree);

    assert_eq!(ended.termination.exit_code(), 1);
    let rows = events(&ended);
    assert_eq!(targets(&rows), ["projects/", "alpha", "beta"]);
    assert!(succeeded(&rows, "projects/"));
    assert!(!succeeded(&rows, "alpha"));
    assert!(succeeded(&rows, "beta"));
}

#[test]
fn a_failed_workspace_part_fails_the_run_though_every_environment_succeeds() {
    let config = [seeded("api"), unclonable("standalone", "lib")].concat();
    let tree = fixture(&config, &["api"]);
    create(&tree, "alpha");

    let ended = all(&tree);

    assert_eq!(ended.termination.exit_code(), 1);
    let rows = events(&ended);
    assert_eq!(targets(&rows), ["projects/", "standalone/", "alpha"]);
    assert!(!succeeded(&rows, "standalone/"));
    assert!(succeeded(&rows, "alpha"));
}

#[test]
fn an_unrecorded_environment_is_recorded_and_nothing_of_it_is_removed() {
    let tree = fixture(&seeded("api"), &["api"]);
    add_worktree(&tree, "alpha/api", "alpha");
    fs::write(path(&tree, "alpha/api/notes"), "mine\n").expect("an untracked file");
    assert!(!path(&tree, STATE).exists());
    let head = git(&tree, "alpha/api", &["rev-parse", "HEAD"]);

    let ended = all(&tree);

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    assert!(succeeded(&events(&ended), "alpha"));
    assert!(read(&tree, STATE).contains("alpha = "));
    assert_eq!(read(&tree, "alpha/api/notes"), "mine\n");
    assert_eq!(git(&tree, "alpha/api", &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git(&tree, "alpha/api", &["symbolic-ref", "--short", "HEAD"]),
        "alpha"
    );
}

/// A stdout that refuses the event that begins `alpha`, and every write after it.
#[derive(Default)]
struct ClosesAtAlpha(Vec<u8>);

impl Write for ClosesAtAlpha {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        if String::from_utf8_lossy(&self.0).contains("\"alpha\"") {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_refused_event_ends_the_run_and_no_later_environment_is_attempted() {
    let tree = fixture(&seeded("api"), &["api"]);
    create(&tree, "alpha");
    create(&tree, "beta");

    let ended = invocation(&tree, &["ws", "init", "--all", "--json"])
        .run_with_stdout(&mut ClosesAtAlpha::default());

    assert!(
        matches!(ended.termination, Termination::BrokenPipe),
        "{:?}",
        ended.termination
    );
    for env in ["alpha", "beta"] {
        assert_eq!(read(&tree, &format!("{env}/api/runs")), "setup\n", "{env}");
    }
}
