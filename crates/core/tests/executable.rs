//! The execute test of the operating-system file adapter, over an isolated tree.

use std::os::unix::fs::{MetadataExt, PermissionsExt};

use winter_workspace_core::{OsFiles, ReadFiles};
use winter_workspace_test_support::TempTree;

#[test]
fn the_execute_test_follows_the_permissions_of_the_invoking_user() {
    let tree = TempTree::new().expect("an isolated tree");
    let path = tree.root().join("run.sh");
    std::fs::write(&path, "").expect("a file");
    let mode = |mode| {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("mode");
        OsFiles.is_executable(&path)
    };
    assert!(!mode(0o644));
    assert!(mode(0o755));
    // Another user could execute it and the owner could not (0701 would give its owner rwx). Root passes
    // whenever any execute bit is set, so the case is not asked of it.
    let root = std::fs::metadata(tree.root()).expect("the tree").uid() == 0;
    if !root {
        assert!(!mode(0o601));
    }
    assert!(!OsFiles.is_executable(&tree.root().join("absent")));
}
