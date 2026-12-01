//! `service restart` with no provider built in: what its arguments and each provider configuration of a fixture
//! workspace are answered with.

use winter_workspace_core::{ConfigError, RemovedKey, Termination};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

/// One `service restart` with `args` in a fixture workspace of the configuration `config` that holds an empty
/// file at each of `files`, with the workspace root. The run changed nothing in the tree.
fn restart_of(config: &str, files: &[&str], args: &[&str]) -> (Ended, String) {
    let tree = TempTree::new().expect("a tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(config);
    for file in files {
        builder = builder.file(file, b"");
    }
    let root = builder.build().expect("a workspace").root;
    let before = snapshot(&root);

    let ended = InProcess::new(&[&["service", "restart"], args].concat())
        .cwd(&root)
        .run();

    assert_eq!(snapshot(&root), before);
    (ended, root.display().to_string())
}

/// The run was refused: exit 1, nothing on stdout, and one diagnostic on stderr.
#[track_caller]
fn refused(ended: &Ended) {
    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    assert_eq!(ended.stderr.lines().count(), 1, "{}", ended.stderr);
    assert!(ended.stderr.starts_with("error: "), "{}", ended.stderr);
}

#[test]
fn with_no_pattern_it_is_a_usage_error() {
    let (ended, _) = restart_of("", &[], &[]);

    assert_eq!(ended.termination.exit_code(), 2, "{:?}", ended.termination);
    assert_eq!(ended.stdout, "");
}

#[test]
fn with_no_provider_configuration_it_names_the_three_paths() {
    let (ended, root) = restart_of("", &[], &["alpha/api"]);

    refused(&ended);
    for backend in ["docker", "process-compose", "tmux"] {
        let path = format!("{root}/.winter/config/service-{backend}/config.toml");
        assert!(ended.stderr.contains(&path), "{}", ended.stderr);
    }
}

#[test]
fn a_configuration_under_the_old_name_alone_names_both_paths() {
    let old = ".winter/config/winter-service-tmux/config.toml";
    let (ended, root) = restart_of("", &[old], &["alpha/api"]);

    refused(&ended);
    for name in ["winter-service-tmux", "service-tmux"] {
        let path = format!("{root}/.winter/config/{name}/config.toml");
        assert!(ended.stderr.contains(&path), "{}", ended.stderr);
    }
}

#[test]
fn a_configuration_that_does_not_load_is_its_config_error() {
    let (ended, _) = restart_of("[capabilities]\n", &[], &["alpha/api"]);

    assert!(
        matches!(
            &ended.termination,
            Termination::Config(error)
                if matches!(**error, ConfigError::RemovedKey(RemovedKey::Capabilities))
        ),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "");
    assert_eq!(ended.stderr, "");
}
