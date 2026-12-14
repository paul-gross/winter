//! The module dependency graph over isolated workspace fixtures.

use winter_workspace_core::{
    Diagnostics, Graph, Level, Log, ManifestError, ModuleNode, OsFiles, build_graph, inspect_graph,
    load_workspace, resolve_extensions,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

fn config(mode: &str, declarations: &str) -> String {
    format!("adopt_extensions = \"{mode}\"\n{declarations}")
}

const MAIN: &str = r#"
[[standalone_repository]]
name = "b"
[[standalone_repository]]
name = "a"
[[standalone_repository]]
name = "off"
extension = false
[[project_repository]]
name = "bare"
"#;

const MAIN_REVERSED: &str = r#"
[[standalone_repository]]
name = "a"
[[standalone_repository]]
name = "b"
[[standalone_repository]]
name = "off"
extension = false
[[project_repository]]
name = "bare"
"#;

const BAD: &str = r#"
[[standalone_repository]]
name = "hooks"
[[standalone_repository]]
name = "a"
[[standalone_repository]]
name = "removed"
"#;

fn main_tree(declarations: &str, mode: &str) -> (TempTree, std::path::PathBuf) {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(&config(mode, declarations))
        .file("b/winter-ext.toml", b"requires = [\"a\", \"zz\"]\n")
        .file("a/winter-ext.toml", b"")
        .file("off/winter-ext.toml", b"requires = [\"a\"]\n")
        .build()
        .expect("workspace")
        .root;
    (tree, root)
}

fn bad_tree(mode: &str) -> (TempTree, std::path::PathBuf) {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(&config(mode, BAD))
        .file("hooks/winter-ext.toml", b"hooks = 1\n")
        .file("a/winter-ext.toml", b"")
        .file("removed/winter-ext.toml", b"[provision]\n")
        .build()
        .expect("workspace")
        .root;
    (tree, root)
}

fn built(root: &std::path::Path) -> Graph {
    let workspace = load_workspace(&OsFiles, root).expect("configuration");
    let set = resolve_extensions(&OsFiles, &workspace);
    build_graph(&OsFiles, &workspace, &set)
}

fn expected() -> Vec<ModuleNode> {
    vec![
        ModuleNode {
            name: "a".to_owned(),
            requires: vec![],
        },
        ModuleNode {
            name: "b".to_owned(),
            requires: vec!["a".to_owned(), "zz".to_owned()],
        },
    ]
}

#[test]
fn nodes_are_sorted_with_requires_as_declared_under_every_mode() {
    for mode in ["none", "winter", "all"] {
        for declarations in [MAIN, MAIN_REVERSED] {
            let (tree, root) = main_tree(declarations, mode);
            let before = snapshot(tree.root());

            let graph = built(&root);

            assert_eq!(graph.nodes, expected(), "mode {mode}");
            assert!(graph.skipped.is_empty(), "mode {mode}");
            assert_eq!(snapshot(tree.root()), before);
        }
    }
}

#[test]
fn adjacency_maps_each_node_to_its_requires() {
    let (_tree, root) = main_tree(MAIN, "all");
    let graph = built(&root);

    let adjacency = graph.adjacency();

    assert_eq!(adjacency.len(), 2);
    assert!(adjacency["a"].is_empty());
    assert_eq!(adjacency["b"], ["a", "zz"]);
}

#[test]
fn unloadable_manifests_are_skipped_in_set_order_and_healthy_modules_stay() {
    let (tree, root) = bad_tree("all");
    let before = snapshot(tree.root());

    let graph = built(&root);

    assert_eq!(
        graph.nodes,
        [ModuleNode {
            name: "a".to_owned(),
            requires: vec![]
        }]
    );
    let names: Vec<&str> = graph.skipped.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["hooks", "removed"]);
    assert!(matches!(
        graph.skipped[0].1,
        ManifestError::HooksNotTable { .. }
    ));
    assert!(matches!(
        graph.skipped[1].1,
        ManifestError::RemovedKey { .. }
    ));
    assert_eq!(snapshot(tree.root()), before);
}

fn inspected(root: &std::path::Path, log: Log) -> (Graph, String) {
    let mut err = Vec::new();
    let graph =
        inspect_graph(&OsFiles, root, &mut Diagnostics { err: &mut err, log }).expect("graph");
    (graph, String::from_utf8(err).expect("utf-8"))
}

#[test]
fn inspect_writes_one_line_for_each_skipped_extension() {
    let (tree, root) = bad_tree("all");
    let before = snapshot(tree.root());
    let graph = built(&root);
    let causes: Vec<String> = graph.skipped.iter().map(|(_, e)| e.to_string()).collect();

    let (inspected_graph, plain) = inspected(&root, Log::DEFAULT);
    let (_, switched) = inspected(
        &root,
        Log {
            threshold: Level::Debug,
            switched: true,
        },
    );

    assert_eq!(inspected_graph, graph);
    assert_eq!(
        plain,
        format!(
            "skipping hooks in dependency graph — {}\nskipping removed in dependency graph — {}\n",
            causes[0], causes[1]
        )
    );
    assert_eq!(
        switched,
        format!(
            "WARNING graph: skipping hooks in dependency graph — {}\nWARNING graph: skipping removed in dependency graph — {}\n",
            causes[0], causes[1]
        )
    );
    assert_eq!(snapshot(tree.root()), before);
}

#[test]
fn inspect_of_a_healthy_workspace_writes_nothing() {
    let (_tree, root) = main_tree(MAIN, "winter");

    let (graph, err) = inspected(&root, Log::DEFAULT);

    assert_eq!(graph.nodes, expected());
    assert_eq!(err, "");
}

#[test]
fn inspect_returns_the_config_error_and_writes_nothing() {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("not = [valid")
        .build()
        .expect("workspace")
        .root;
    let mut err = Vec::new();

    let result = inspect_graph(
        &OsFiles,
        &root,
        &mut Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        },
    );

    result.expect_err("the configuration does not parse");
    assert!(err.is_empty());
}
