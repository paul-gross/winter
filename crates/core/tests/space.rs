//! Artifact locations and their read-only resolution.

#[path = "support/in_process.rs"]
mod in_process;

use std::path::PathBuf;

use in_process::InProcess;
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

fn no_user(_: &str) -> Option<PathBuf> {
    None
}

#[test]
fn locations_follow_configuration_without_creating_anything() {
    let cases = [
        ("", "", ".winter/scores"),
        (
            "[space]\nroot = \"out\"\n[space.kinds]\nscores = \"s\"\n",
            "",
            "out/s",
        ),
        (
            "[space.kinds]\nscores = \"s\"\n",
            "[space]\nroot = \"l\"\n",
            "l/scores",
        ),
        ("[space]\nroot = \"~/art\"\n", "", "@home/art/scores"),
        ("@absolute", "", "@absolute"),
        ("[space.kinds]\nscores = \"./a//b/\"\n", "", ".winter/a/b"),
        ("[space.kinds]\nscores = \"~//x\"\n", "", "@home/x"),
        ("[space.kinds]\nscores = \"../out\"\n", "", ".winter/../out"),
        (
            "[space.kinds]\nscores = \"~nobody/x\"\n",
            "",
            ".winter/~nobody/x",
        ),
    ];
    for (shared, local, expected) in cases {
        let tree = TempTree::new().expect("tree");
        let absolute = tree.root().join("abs/s");
        let absolute_config = format!("[space.kinds]\nscores = \"{}\"\n", absolute.display());
        let shared = if shared == "@absolute" {
            absolute_config.as_str()
        } else {
            shared
        };
        WorkspaceBuilder::new(&tree)
            .config(shared)
            .local_config(local)
            .build()
            .expect("workspace");
        let home = tree.root().join("home");
        let expected = if expected == "@absolute" {
            absolute
        } else if let Some(tail) = expected.strip_prefix("@home/") {
            home.join(tail)
        } else {
            tree.workspace_dir().join(expected)
        };
        let before = snapshot(&tree.workspace_dir());
        let ended = InProcess::in_tree(&tree, &["inspect", "path", "scores"])
            .homes(Some(&home), no_user)
            .run();
        ended.assert_success(shared);
        assert_eq!(ended.stdout, format!("{}\n", expected.display()));
        assert!(!expected.exists());
        assert_eq!(snapshot(&tree.workspace_dir()), before);
    }
}

#[test]
fn symbolic_links_are_not_resolved_before_parent_components() {
    let tree = TempTree::new().expect("tree");
    WorkspaceBuilder::new(&tree)
        .config("[space]\nroot = \"link\"\n[space.kinds]\nscores = \"../out\"\n")
        .build()
        .expect("workspace");
    std::fs::create_dir(tree.workspace_dir().join("target")).expect("target");
    std::os::unix::fs::symlink("target", tree.workspace_dir().join("link")).expect("link");
    let ended = InProcess::in_tree(&tree, &["inspect", "path", "scores"]).run();
    ended.assert_success("symlink");
    assert_eq!(
        ended.stdout,
        format!("{}/link/../out\n", tree.workspace_dir().display())
    );
}
