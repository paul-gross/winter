//! Whether a name is a known environment, as the crate root exports it, over the files of the host.

use std::os::unix::fs::symlink;

use winter_workspace_core::{OsFiles, known_env};
use winter_workspace_test_support::TempTree;

#[test]
fn a_name_is_known_by_the_registry_or_by_a_directory_under_the_root() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = tree.root().join("workspace");
    std::fs::create_dir(root.join("loose")).expect("a directory");
    symlink(root.join("loose"), root.join("linked")).expect("a link");
    symlink(root.join("absent"), root.join("dangling")).expect("a dangling link");
    std::fs::write(root.join("file"), b"").expect("a file");
    let registry = [("recorded".to_owned(), 4)];

    let known = |name| known_env(&OsFiles, &root, &registry, name);

    for name in ["recorded", "loose", "linked"] {
        assert!(known(name), "{name}");
    }
    for name in ["dangling", "file", "nothing"] {
        assert!(!known(name), "{name}");
    }
}
