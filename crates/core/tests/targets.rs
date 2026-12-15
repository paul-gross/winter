//! The standalones a command reaches, as the crate root exports them, over the files of the host.

use winter_workspace_core::{Diagnostics, Log, Missing, OsFiles, load_workspace, standalones};
use winter_workspace_test_support::{Git, TempTree, WorkspaceBuilder};

/// Declared in an order that is not that of their names.
const CONFIG: &str = "[[standalone_repository]]\nname = \"zeta\"\n\n\
    [[standalone_repository]]\nname = \"docs\"\npath = \"ext/docs\"\n\n\
    [[standalone_repository]]\nname = \"plain\"\n";

#[test]
fn a_missing_standalone_is_warned_and_left_out_in_declaration_order() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(CONFIG)
        .file("plain/notes", b"")
        .build()
        .expect("a workspace")
        .root;
    let docs = root.join("ext/docs");
    Git::new(&tree)
        .expect("git")
        .init(&docs, "main")
        .expect("a repository");
    let workspace = load_workspace(&OsFiles, &root).expect("a workspace");
    let mut err = Vec::new();

    let reached = standalones(
        &OsFiles,
        &mut Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        },
        &workspace.root,
        &workspace.config,
    );

    assert_eq!(
        reached.present,
        [("docs".to_owned(), workspace.root.join("ext/docs"))]
    );
    assert_eq!(
        reached.missing,
        [
            ("zeta".to_owned(), Missing::Absent),
            ("plain".to_owned(), Missing::NotARepository),
        ]
    );
    assert_eq!(
        String::from_utf8(err).expect("utf-8"),
        "warning: standalone/zeta — missing on disk (run `winter-workspace setup`)\n\
         warning: standalone/plain — not a git repository\n"
    );
}
