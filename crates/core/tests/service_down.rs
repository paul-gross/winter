//! `service down` and `service stop` with no docker configuration, so with no active provider.

use winter_workspace_core::Termination;
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::InProcess;

#[test]
fn without_a_pattern_it_is_a_usage_error() {
    for command in ["down", "stop"] {
        let ended = InProcess::new(&["service", command]).run();

        assert!(
            matches!(ended.termination, Termination::Usage(_)),
            "{command}: {:?}",
            ended.termination
        );
        assert_eq!(ended.termination.exit_code(), 2);
        assert_eq!(ended.stdout, "");
    }
}

#[test]
fn with_no_provider_configuration_it_names_the_three_paths() {
    for command in ["down", "stop"] {
        let tree = TempTree::new().expect("a tree");
        let root = WorkspaceBuilder::new(&tree)
            .config("")
            .build()
            .expect("a workspace")
            .root;
        let before = snapshot(&root);

        let ended = InProcess::new(&["service", command, "alpha"])
            .cwd(&root)
            .run();

        assert_eq!(snapshot(&root), before);
        assert!(
            matches!(ended.termination, Termination::Reported),
            "{command}: {:?}",
            ended.termination
        );
        assert_eq!(ended.termination.exit_code(), 1);
        assert_eq!(ended.stdout, "");
        assert_eq!(ended.stderr.lines().count(), 1, "{}", ended.stderr);
        for backend in ["docker", "process-compose", "tmux"] {
            let path = format!(
                "{}/.winter/config/service-{backend}/config.toml",
                root.display()
            );
            assert!(ended.stderr.contains(&path), "{}", ended.stderr);
        }
    }
}
