//! `service up` and `service start` with no provider built in.

use winter_workspace_core::Termination;
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::InProcess;

fn assert_usage_error(arguments: &[&str]) -> String {
    let ended = InProcess::new(arguments).run();

    let Termination::Usage(error) = &ended.termination else {
        panic!("{arguments:?}: {:?}", ended.termination);
    };
    assert_eq!(ended.termination.exit_code(), 2);
    assert_eq!(ended.stdout, "");
    error.to_string()
}

#[test]
fn without_a_pattern_it_is_a_usage_error() {
    for command in ["up", "start"] {
        assert_usage_error(&["service", command]);
    }
}

#[test]
fn a_timeout_that_is_no_duration_is_a_usage_error() {
    for value in ["x", "-1", "nan", "1e300"] {
        assert_usage_error(&["service", "up", "alpha", "--timeout", value]);
    }
}

#[test]
fn a_backend_flag_is_a_usage_error_that_names_it() {
    let error = assert_usage_error(&["service", "up", "alpha", "--build"]);

    assert!(error.contains("--build"), "{error}");
}

#[test]
fn with_no_provider_configuration_it_names_the_three_paths() {
    for arguments in [
        ["service", "up", "alpha"].as_slice(),
        &["service", "start", "alpha"],
        &["service", "up", "alpha", "--wait"],
    ] {
        let tree = TempTree::new().expect("a tree");
        let root = WorkspaceBuilder::new(&tree)
            .config("")
            .build()
            .expect("a workspace")
            .root;
        let before = snapshot(&root);

        let ended = InProcess::new(arguments).cwd(&root).run();

        assert_eq!(snapshot(&root), before);
        assert!(
            matches!(ended.termination, Termination::Reported),
            "{arguments:?}: {:?}",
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
