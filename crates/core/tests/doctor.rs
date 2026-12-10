//! `doctor` through the library, over isolated workspace fixtures.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use winter_workspace_core::Termination;
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const EXTENSION: &str = "[[standalone_repository]]\nname = \"tools\"\n";

fn workspace(tree: &TempTree, manifest: &[u8]) -> PathBuf {
    WorkspaceBuilder::new(tree)
        .config(EXTENSION)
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
        results[0]["remediation"],
        serde_json::Value::Null,
        "no remediation is null"
    );
    assert!(results[1]["remediation"].is_string());
    let finished = events.last().unwrap();
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["total"], 12);
    assert_eq!(finished["fails"], 1);
    assert_eq!(finished["warns"], 1);
    assert_eq!(events.len(), 14);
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
        ended.stderr.ends_with("✗ 1 fail / 1 warn / 12 total\n"),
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
        human.stdout.ends_with("\n! 1 warn / 11 total\n"),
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
