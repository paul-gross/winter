//! `provision clean` through its command, with real programs in an isolated tree: which commands it runs and how it
//! ends.

use std::fs;

use winter_workspace_core::Termination;
use winter_workspace_test_support::{TempTree, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

/// A workspace with one feature env, a `dependency` handler with no `clean`, and a `resource` and a
/// `data` handler whose `clean` appends the stage to the log; the resource one fails.
fn fixture(env: &str) -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    let root = tree.workspace_dir();
    let log = tree.root().join("tmp/log").display().to_string();
    fs::create_dir_all(root.join(".winter")).expect(".winter/");
    fs::create_dir_all(root.join(env)).expect("a feature env");
    fs::write(
        root.join(".winter/state.toml"),
        format!("[env_index]\n{env} = 1\n"),
    )
    .expect("the state file");
    let entry = |stage: &str, clean: Option<&str>| {
        let mut entry = format!(
            "[[provision.{stage}]]\nscope = 'feature-environment'\n\
             apply = 'echo apply {stage} \"$WINTER_ENV\" >>{log}'\n"
        );
        if let Some(then) = clean {
            entry.push_str(&format!("clean = 'echo clean {stage} >>{log}{then}'\n"));
        }
        entry
    };
    let table = [
        entry("dependency", None),
        entry("resource", Some("; exit 1")),
        entry("data", Some("")),
    ];
    fs::write(root.join(".winter/config.toml"), table.concat()).expect("the configuration");
    tree
}

fn clean(tree: &TempTree, arguments: &[&str]) -> Ended {
    InProcess::in_tree(tree, &[&["provision", "clean"], arguments].concat()).run()
}

fn log(tree: &TempTree) -> String {
    fs::read_to_string(tree.root().join("tmp/log")).unwrap_or_default()
}

#[test]
fn confirmation_runs_only_declared_clean_commands_and_a_failure_holds_back_none() {
    let tree = fixture("alpha");

    let ended = clean(&tree, &["alpha", "--confirm-clean"]);

    ended.assert_reported("provision clean alpha --confirm-clean");
    assert_eq!(log(&tree), "clean resource\nclean data\n");
}

#[test]
fn missing_confirmation_refuses_before_running_any_handler() {
    let tree = fixture("clean");
    let before = snapshot(&tree.workspace_dir());

    for args in [
        &["clean", "--json"][..],
        &["clean", "--", "--confirm-clean"],
        &["clean", "--name=--confirm-clean"],
    ] {
        let ending = clean(&tree, args).wrote_nothing(2, "unconfirmed provision clean");
        let diagnostic = ending.diagnostic().expect("a diagnostic");
        assert!(diagnostic.contains("--confirm-clean"), "{diagnostic}");
        assert_eq!(log(&tree), "");
        assert_eq!(snapshot(&tree.workspace_dir()), before);
    }
}

#[test]
fn a_double_dash_provisions_the_environment_named_clean() {
    let tree = fixture("clean");
    let root = tree.workspace_dir();
    fs::create_dir(root.join("alpha")).expect("another feature env");
    fs::write(
        root.join(".winter/state.toml"),
        "[env_index]\nclean = 1\nalpha = 2\n",
    )
    .expect("the state file");

    InProcess::in_tree(&tree, &["provision", "--", "clean"])
        .run()
        .assert_success("provision -- clean");

    assert_eq!(
        log(&tree),
        "apply dependency clean\napply resource clean\napply data clean\n"
    );
}

#[test]
fn a_stage_alone_runs_its_clean_command() {
    let tree = fixture("alpha");

    clean(&tree, &["alpha", "--confirm-clean", "--stage", "data"]).assert_success("--stage data");

    assert_eq!(log(&tree), "clean data\n");
}

#[test]
fn a_preview_runs_nothing() {
    let tree = fixture("alpha");

    let events = clean(&tree, &["alpha", "--dry-run", "--json"]).events(0, "--dry-run");

    assert!(
        events
            .iter()
            .any(|event| event["type"] == "plan_handler" && event["action"] == "clean"),
        "{events:?}"
    );
    assert_eq!(log(&tree), "");
}

#[test]
fn a_pattern_with_a_slash_is_refused() {
    let tree = fixture("alpha");

    let ended = clean(&tree, &["alpha/web", "--confirm-clean"]).wrote_nothing(1, "a slash");

    assert!(matches!(ended, Termination::Command(_)), "{ended:?}");
    assert_eq!(log(&tree), "");
}

#[test]
fn a_pending_interrupt_starts_nothing() {
    let tree = fixture("alpha");

    let ended = InProcess::in_tree(&tree, &["provision", "clean", "alpha", "--confirm-clean"])
        .interrupt_pending()
        .run();

    assert!(
        matches!(
            ended.termination,
            Termination::Aborted { interrupted: true }
        ),
        "{:?}",
        ended.termination
    );
    assert_eq!(log(&tree), "");
}
