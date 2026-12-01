//! `service catalog` with no docker configuration, so with no active provider: what each other provider
//! configuration of a fixture workspace is answered with.

use serde_json::json;
use winter_workspace_core::Termination;
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

/// One `service catalog` in a fixture workspace that holds an empty file at each of `files`, with the
/// workspace root. The run changed nothing in the tree.
fn catalog(files: &[&str]) -> (Ended, String) {
    let tree = TempTree::new().expect("a tree");
    let mut builder = WorkspaceBuilder::new(&tree).config("");
    for file in files {
        builder = builder.file(file, b"");
    }
    let root = builder.build().expect("a workspace").root;
    let before = snapshot(&root);

    let ended = InProcess::new(&["service", "catalog"]).cwd(&root).run();

    assert_eq!(snapshot(&root), before);
    (ended, root.display().to_string())
}

#[test]
fn with_no_provider_configuration_the_document_names_the_three_paths() {
    let (ended, root) = catalog(&[]);

    let document = ended.document("no provider");
    assert_eq!(document["services"], json!([]));
    assert_eq!(document.as_object().map(serde_json::Map::len), Some(2));
    let error = document["error"].as_str().expect("a message");
    assert!(
        error.starts_with("no service provider is active"),
        "{error}"
    );
    for backend in ["docker", "process-compose", "tmux"] {
        let path = format!("{root}/.winter/config/service-{backend}/config.toml");
        assert!(error.contains(&path), "{error}");
    }
}

#[test]
fn the_old_tmux_layout_alone_is_refused_with_no_document() {
    let (ended, root) = catalog(&[".winter/config/winter-service-tmux/config.toml"]);

    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    assert_eq!(ended.stderr.lines().count(), 1, "{}", ended.stderr);
    for directory in ["winter-service-tmux", "service-tmux"] {
        let path = format!("{root}/.winter/config/{directory}/config.toml");
        assert!(ended.stderr.contains(&path), "{}", ended.stderr);
    }
}
