//! `doctor` through the library, over isolated workspace fixtures.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use winter_workspace_core::Termination;
use winter_workspace_test_support::{Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const EXTENSION: &str = "[[standalone_repository]]\nname = \"tools\"\n";

fn workspace(tree: &TempTree, manifest: &[u8]) -> PathBuf {
    WorkspaceBuilder::new(tree)
        .config(EXTENSION)
        .file("tools/.git", b"gitdir: x\n")
        .file("tools/winter-ext.toml", manifest)
        .build()
        .expect("a workspace")
        .root
}

fn failing(tree: &TempTree) -> PathBuf {
    workspace(tree, b"hooks = 1\n")
}

fn doctor(root: &Path, args: &[&str]) -> Ended {
    InProcess::new(&[&["doctor"], args].concat())
        .cwd(root)
        .run()
}

#[test]
fn the_json_events_run_from_started_to_finished_and_the_run_is_reported() {
    let tree = TempTree::new().expect("tree");
    let root = failing(&tree);

    let ended = doctor(&root, &["--json"]);

    let events = ended.events(1, "doctor --json");
    assert!(matches!(ended.termination, Termination::Reported));
    assert_eq!(events.first().unwrap()["type"], "started");
    let results: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "probe_result")
        .collect();
    let named: Vec<_> = results
        .iter()
        .map(|e| {
            (
                e["source"].as_str(),
                e["name"].as_str(),
                e["status"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        named,
        [
            (Some("core"), Some("git binary"), Some("pass")),
            (Some("core"), Some(".winter/config.toml"), Some("pass")),
            (Some("core"), Some("standalone repo: tools"), Some("pass")),
            (Some("port"), Some("port config invariant"), Some("pass")),
            (Some("port"), Some("registry drift"), Some("pass")),
            (Some("tools"), Some("manifest"), Some("fail")),
            (Some("services"), Some("providers"), Some("warn")),
            (
                Some("skills"),
                Some("workspace skill discoverability: claude-code"),
                Some("pass")
            ),
            (
                Some("skills"),
                Some("workspace skill discoverability: codex"),
                Some("pass")
            ),
            (
                Some("skills"),
                Some("workspace skill discoverability: opencode"),
                Some("pass")
            ),
            (
                Some("skills"),
                Some("skill discoverability: claude-code"),
                Some("pass")
            ),
            (
                Some("skills"),
                Some("skill discoverability: codex"),
                Some("pass")
            ),
            (
                Some("skills"),
                Some("skill discoverability: opencode"),
                Some("pass")
            ),
            (
                Some("agents"),
                Some("agent copies: claude-code"),
                Some("pass")
            ),
            (Some("agents"), Some("agent copies: codex"), Some("pass")),
            (Some("agents"), Some("agent copies: opencode"), Some("pass")),
            (
                Some("agents"),
                Some("agent names: uniqueness"),
                Some("pass")
            ),
        ]
    );
    for result in &results {
        for field in ["source", "name", "status", "message", "remediation"] {
            assert!(result.get(field).is_some(), "{field}: {result}");
        }
    }
    assert_eq!(
        results[5]["remediation"],
        serde_json::Value::Null,
        "no remediation is null"
    );
    assert!(results[6]["remediation"].is_string());
    let finished = events.last().unwrap();
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["total"], 17);
    assert_eq!(finished["fails"], 1);
    assert_eq!(finished["warns"], 1);
    assert_eq!(events.len(), 19);
}

#[test]
fn the_human_report_groups_the_results_and_closes_on_stderr() {
    let tree = TempTree::new().expect("tree");
    let root = failing(&tree);

    let ended = doctor(&root, &[]);

    ended.assert_reported("doctor");
    assert!(ended.stdout.contains("\n[tools]\n"), "{}", ended.stdout);
    assert!(ended.stdout.contains("\n[services]\n"), "{}", ended.stdout);
    assert!(ended.stdout.contains("✗ manifest"), "{}", ended.stdout);
    assert!(!ended.stdout.contains("fail /"), "no footer on stdout");
    assert!(!ended.stdout.contains("warn /"), "no footer on stdout");
    let json = doctor(&root, &["--json"]);
    let remediation = json
        .events(1, "doctor --json")
        .iter()
        .find(|e| e["name"] == "providers")
        .map(|e| e["remediation"].clone())
        .expect("the providers result");
    let remediation = remediation.as_str().expect("the warning's remediation");
    assert!(
        !ended.stdout.contains(remediation),
        "a warn's remediation reaches --json alone"
    );
    assert!(
        ended.stderr.ends_with("✗ 1 fail / 1 warn / 17 total\n"),
        "{}",
        ended.stderr
    );
}

#[test]
fn a_run_with_no_failure_ends_in_success_in_both_forms() {
    let tree = TempTree::new().expect("tree");
    let root = workspace(&tree, b"");

    let human = doctor(&root, &[]);
    let json = doctor(&root, &["--json"]);

    human.assert_success("doctor");
    assert!(
        human.stdout.ends_with("\n! 1 warn / 16 total\n"),
        "{}",
        human.stdout
    );
    json.assert_success("doctor --json");
    let finished = json.stdout.lines().last().expect("finished");
    let finished: serde_json::Value = serde_json::from_str(finished).expect("JSON");
    assert_eq!(finished["fails"], 0);
    assert_eq!(finished["warns"], 1);
}

/// A stdout that fails on its first write.
struct Closed;

impl Write for Closed {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

#[test]
fn a_stdout_that_fails_ends_the_run_as_that_write_and_writes_no_more() {
    let tree = TempTree::new().expect("tree");
    let root = failing(&tree);

    for args in [&["doctor", "--json"][..], &["doctor"]] {
        let ended = InProcess::new(args).cwd(&root).run_with_stdout(&mut Closed);

        assert!(
            matches!(ended.termination, Termination::BrokenPipe),
            "{args:?}: {:?}",
            ended.termination
        );
        assert_eq!(ended.stderr, "", "{args:?}: no footer after a failed write");
    }
}

#[test]
fn a_configuration_that_does_not_load_writes_nothing_to_stdout() {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("envs_per_workspace = 1\n")
        .build()
        .expect("a workspace")
        .root;

    for args in [&[][..], &["--json"]] {
        let ended = doctor(&root, args);
        assert_eq!(ended.stdout, "", "{args:?}");
        assert!(
            matches!(ended.termination, Termination::Config(_)),
            "{args:?}: {:?}",
            ended.termination
        );
    }
}

#[test]
fn no_file_changes_and_no_lock_appears() {
    let tree = TempTree::new().expect("tree");
    let root = failing(&tree);
    let before = snapshot(tree.root());

    doctor(&root, &[]);
    doctor(&root, &["--json"]);

    assert_eq!(snapshot(tree.root()), before);
}

#[test]
fn doctor_help_succeeds() {
    let tree = TempTree::new().expect("tree");

    let ended = InProcess::new(&["doctor", "--help"]).cwd(tree.root()).run();

    ended.assert_succeeded("doctor --help");
    assert!(ended.stdout.contains("--json"), "{}", ended.stdout);
}

const ENV_CONFIG: &str = "env_aliases = [\"alpha\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n";

fn env_workspace(tree: &TempTree) -> PathBuf {
    WorkspaceBuilder::new(tree)
        .config(ENV_CONFIG)
        .state("[env_index]\nalpha = 1\n")
        .seeded_project("api", &["alpha"])
        .seeded_project("web", &["alpha"])
        .build()
        .expect("a workspace")
        .root
}

fn git_in(tree: &TempTree, directory: &Path, args: &[&str]) {
    Git::new(tree)
        .expect("git")
        .run(directory, args)
        .expect("git output");
}

/// One core result: name, status, message, remediation.
type CoreRow = (String, String, String, Option<String>);

/// The `core` results of `doctor --json`, as `(name, status, message, remediation)`, and every source in order.
fn core_results(root: &Path, exit: u8) -> (Vec<CoreRow>, Vec<String>) {
    let ended = doctor(root, &["--json"]);
    let events = ended.events(exit, "doctor --json");
    let results: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "probe_result")
        .collect();
    let sources = results
        .iter()
        .map(|e| e["source"].as_str().expect("source").to_owned())
        .collect();
    let core = results
        .iter()
        .filter(|e| e["source"] == "core")
        .map(|e| {
            (
                e["name"].as_str().expect("name").to_owned(),
                e["status"].as_str().expect("status").to_owned(),
                e["message"].as_str().expect("message").to_owned(),
                e["remediation"].as_str().map(str::to_owned),
            )
        })
        .collect();
    (core, sources)
}

fn env_row(root: &Path, exit: u8) -> (String, String, Option<String>) {
    let (core, _) = core_results(root, exit);
    let row = core
        .into_iter()
        .find(|r| r.0 == "env: alpha")
        .expect("the env row");
    (row.1, row.2, row.3)
}

#[test]
fn a_consistent_env_passes_and_every_core_row_precedes_every_other_source() {
    let tree = TempTree::new().expect("tree");
    let root = env_workspace(&tree);
    let before = snapshot(tree.root());

    let (status, message, remediation) = env_row(&root, 0);
    let (_, sources) = core_results(&root, 0);
    let human = doctor(&root, &[]);

    assert_eq!(
        (status.as_str(), message.as_str(), remediation),
        ("pass", "2 worktrees consistent", None)
    );
    let last_core = sources
        .iter()
        .rposition(|s| s == "core")
        .expect("core rows");
    assert!(
        sources[..=last_core].iter().all(|s| s == "core"),
        "{sources:?}"
    );
    assert!(sources.len() > last_core + 1, "{sources:?}");
    let first_core = human.stdout.find("[core]").expect("the core group");
    assert!(
        human
            .stdout
            .find("[services]")
            .is_none_or(|at| first_core < at),
        "{}",
        human.stdout
    );
    assert_eq!(snapshot(tree.root()), before);
}

#[test]
fn a_detached_worktree_fails_naming_head_with_the_reconcile_remediation() {
    let tree = TempTree::new().expect("tree");
    let root = env_workspace(&tree);
    git_in(&tree, &root.join("alpha/api"), &["checkout", "--detach"]);

    let (status, message, remediation) = env_row(&root, 1);

    assert_eq!(status, "fail");
    assert_eq!(message, "api on `HEAD` (expected `alpha`)");
    assert_eq!(
        remediation.as_deref(),
        Some("Run `winter-workspace env create alpha` to reconcile worktrees.")
    );
}

#[test]
fn a_worktree_on_main_fails_naming_main() {
    let tree = TempTree::new().expect("tree");
    let root = env_workspace(&tree);
    git_in(&tree, &root.join("alpha/web"), &["checkout", "--detach"]);
    git_in(
        &tree,
        &root.join("alpha/web"),
        &["checkout", "--ignore-other-worktrees", "main"],
    );

    let (status, message, _) = env_row(&root, 1);

    assert_eq!(status, "fail");
    assert_eq!(message, "web on `main` (expected `alpha`)");
}

#[test]
fn a_removed_worktree_fails_as_missing() {
    let tree = TempTree::new().expect("tree");
    let root = env_workspace(&tree);
    std::fs::remove_dir_all(root.join("alpha/web")).expect("removed");

    let (status, message, _) = env_row(&root, 1);

    assert_eq!((status.as_str(), message.as_str()), ("fail", "web missing"));
}

const ORDER_CONFIG: &str = "env_aliases = [\"alpha\"]\n\n\
    [env.ghost.vars]\nA = \"1\"\n\n\
    [[project_repository]]\nname = \"api\"\n\n\
    [[standalone_repository]]\nname = \"kit\"\n\n\
    [[standalone_repository]]\nname = \"tools\"\n\n\
    [[provision.dependency]]\nscope = \"workspace\"\napply = \"true\"\n";

#[test]
fn the_sources_come_in_run_order_with_each_sources_rows_together() {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(ORDER_CONFIG)
        .state("[env_index]\nalpha = 1\n")
        .seeded_project("api", &["alpha"])
        .file("kit/.git", b"gitdir: x\n")
        .file("kit/winter-ext.toml", b"prefix = \"kit\"\n")
        .file(
            "kit/agents/helper.md",
            b"---\nname: helper\ndescription: helper\n---\nBody\n",
        )
        .file("tools/.git", b"gitdir: x\n")
        .file("tools/winter-ext.toml", b"hooks = 1\n")
        .build()
        .expect("a workspace")
        .root;

    let ended = doctor(&root, &["--json"]);

    let events = ended.events(1, "doctor --json");
    let mut sources: Vec<&str> = Vec::new();
    for event in events.iter().filter(|e| e["type"] == "probe_result") {
        let source = event["source"].as_str().expect("source");
        assert!(
            !sources.contains(&source) || sources.last() == Some(&source),
            "{source} resumes after another source: {sources:?}"
        );
        if sources.last() != Some(&source) {
            sources.push(source);
        }
    }
    assert_eq!(
        sources,
        [
            "core",
            "port",
            "env-vars",
            "tools",
            "services",
            "provision",
            "skills",
            "agents"
        ]
    );
}
