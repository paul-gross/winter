//! Process-level space command errors.

use std::path::Path;
use winter_workspace_test_support::{Exit, TempTree, WorkspaceBuilder, invoke};

#[test]
fn invalid_kinds_precede_workspace_and_configuration_errors() {
    let tree = TempTree::new().expect("tree");
    WorkspaceBuilder::new(&tree)
        .config("")
        .build()
        .expect("workspace");
    let bad = tree.root().join("bad");
    std::fs::create_dir_all(bad.join(".winter")).expect("bad workspace");
    std::fs::write(bad.join(".winter/config.toml"), "[\n").expect("bad config");
    for cwd in [tree.workspace_dir(), tree.root().join("home"), bad.clone()] {
        for (kind, repr) in [
            ("../x", "'../x'"),
            (".x", "'.x'"),
            ("a/b", "'a/b'"),
            ("", "''"),
            ("a\n", "'a\\n'"),
            ("é", "'é'"),
        ] {
            let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
            invocation.cwd = cwd.clone();
            invocation.args = vec!["space".into(), kind.into()];
            let ended = invoke(invocation).expect("runs");
            assert_eq!(ended.exit, Exit::Code(1), "{kind:?}");
            assert!(ended.stdout.is_empty());
            let stderr = String::from_utf8(ended.stderr).expect("diagnostic");
            assert_eq!(stderr.lines().count(), 1);
            assert!(stderr.contains(repr), "{stderr}");
        }
    }
    let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
    invocation.cwd = bad;
    invocation.args = vec!["space".into(), "scores".into()];
    let ended = invoke(invocation).expect("runs");
    assert_eq!(ended.exit, Exit::Code(1));
    assert!(ended.stdout.is_empty());
    assert!(
        String::from_utf8(ended.stderr)
            .expect("diagnostic")
            .contains("config.toml")
    );
}
