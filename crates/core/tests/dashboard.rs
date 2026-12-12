//! `dashboard` in process: the command reaches the session, which ends before any screen where the configuration
//! does not load or no terminal opens.

use winter_workspace_core::{CommandError, DashboardError, Termination};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{InProcess, PanicHoldCall};

fn workspace(config: &str) -> TempTree {
    let tree = TempTree::new().expect("a tree");
    WorkspaceBuilder::new(&tree)
        .config(config)
        .build()
        .expect("a workspace");
    tree
}

#[test]
fn a_malformed_configuration_ends_as_a_configuration_error() {
    let tree = workspace("main_branch = [\n");

    let ended = InProcess::in_tree(&tree, &["dashboard"]).run();

    assert!(
        matches!(ended.termination, Termination::Config(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!((ended.stdout.as_str(), ended.stderr.as_str()), ("", ""));
    assert_eq!(ended.panic_hold_calls, [PanicHoldCall::Release]);
}

#[test]
fn with_no_terminal_the_command_ends_as_needing_one() {
    let tree = workspace("main_branch = \"main\"\n");

    let ended = InProcess::in_tree(&tree, &["dashboard"]).run();

    let Termination::Command(error) = &ended.termination else {
        panic!("{:?}", ended.termination);
    };
    assert!(matches!(
        **error,
        CommandError::Dashboard(DashboardError::NoTerminal)
    ));
    assert_eq!(
        ended.termination.diagnostic().as_deref(),
        Some("error: the dashboard needs a terminal")
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!((ended.stdout.as_str(), ended.stderr.as_str()), ("", ""));
    assert_eq!(
        ended.panic_hold_calls,
        [PanicHoldCall::Hold, PanicHoldCall::Release]
    );
}
