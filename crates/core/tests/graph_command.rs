//! `inspect dependencies` through the library, over isolated workspace fixtures.

use std::path::{Path, PathBuf};

use winter_workspace_core::{
    OsFiles, Termination, build_graph, load_workspace, resolve_extensions,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::InProcess;

const MODULES: &str = r#"
adopt_extensions = "all"
[[standalone_repository]]
name = "b"
[[standalone_repository]]
name = "a"
"#;

fn modules(tree: &TempTree) -> PathBuf {
    WorkspaceBuilder::new(tree)
        .config(MODULES)
        .file("b/winter-ext.toml", b"requires = [\"a\", \"zz\"]\n")
        .file("a/winter-ext.toml", b"")
        .build()
        .expect("a workspace")
        .root
}

fn graphed(root: &Path, args: &[&str]) -> in_process::Ended {
    InProcess::new(&[&["inspect", "dependencies"], args].concat())
        .cwd(root)
        .run()
}

#[test]
fn the_listing_names_each_module_with_its_requires_and_is_stable() {
    let tree = TempTree::new().expect("tree");
    let root = modules(&tree);
    let before = snapshot(tree.root());

    let first = graphed(&root, &[]);
    let second = graphed(&root, &[]);

    first.assert_success("inspect dependencies");
    assert_eq!(first.stdout, "a → —\nb → a, zz\n");
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(snapshot(tree.root()), before);
}

#[test]
fn the_json_is_one_line_and_stable() {
    let tree = TempTree::new().expect("tree");
    let root = modules(&tree);

    let first = graphed(&root, &["--json"]);
    let second = graphed(&root, &["--json"]);

    first.assert_success("inspect dependencies --json");
    assert_eq!(first.stdout, "{\"a\":[],\"b\":[\"a\",\"zz\"]}\n");
    assert_eq!(second.stdout, first.stdout);
}

#[test]
fn the_json_equals_the_adjacency_of_the_graph_built_over_the_same_workspace() {
    let tree = TempTree::new().expect("tree");
    let root = modules(&tree);
    let workspace = load_workspace(&OsFiles, &root).expect("configuration");
    let set = resolve_extensions(&OsFiles, &workspace);
    let expected =
        serde_json::to_value(build_graph(&OsFiles, &workspace, &set).adjacency()).expect("a value");

    let ended = graphed(&root, &["--json"]);

    let printed: serde_json::Value = serde_json::from_str(&ended.stdout).expect("one JSON value");
    assert_eq!(printed, expected);
}

#[test]
fn a_workspace_with_no_module_says_so_and_succeeds() {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("adopt_extensions = \"all\"\n")
        .build()
        .expect("a workspace")
        .root;

    let listing = graphed(&root, &[]);
    let json = graphed(&root, &["--json"]);

    listing.assert_success("inspect dependencies");
    assert_eq!(listing.stdout, "no modules with a winter-ext.toml found\n");
    json.assert_success("inspect dependencies --json");
    assert_eq!(json.stdout, "{}\n");
}

#[test]
fn a_configuration_that_does_not_load_ends_as_a_config_error_with_nothing_written() {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("envs_per_workspace = 1\n")
        .build()
        .expect("a workspace")
        .root;

    for args in [&[][..], &["--json"]] {
        let termination = graphed(&root, args).wrote_nothing(1, &format!("{args:?}"));
        assert!(
            matches!(termination, Termination::Config(_)),
            "{termination:?}"
        );
    }
}
