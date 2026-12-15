//! `inspect dependencies` through the built binary: the skipped module's warning, and the exits.

use std::path::Path;

use winter_workspace_test_support::{Exit, Observation, TempTree, WorkspaceBuilder, invoke};

fn graph(tree: &TempTree, args: &[&str]) -> Observation {
    let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
    invocation.args = [&["inspect", "dependencies"], args]
        .concat()
        .iter()
        .map(Into::into)
        .collect();
    invoke(invocation).expect("an observation")
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("UTF-8")
}

#[test]
fn a_module_whose_manifest_does_not_load_is_warned_about_and_left_out() {
    let tree = TempTree::new().expect("an isolated tree");
    WorkspaceBuilder::new(&tree)
        .config(
            "adopt_extensions = \"all\"\n[[standalone_repository]]\nname = \"hooks\"\n\
             [[standalone_repository]]\nname = \"a\"\n",
        )
        .file("hooks/winter-ext.toml", b"hooks = 1\n")
        .file("a/winter-ext.toml", b"")
        .build()
        .expect("a workspace");

    for (args, stdout) in [(&[][..], "a → —\n"), (&["--json"], "{\"a\":[]}\n")] {
        let observed = graph(&tree, args);

        assert_eq!(observed.exit, Exit::Code(0), "{args:?}: {observed:?}");
        assert_eq!(text(&observed.stdout), stdout, "{args:?}");
        let stderr = text(&observed.stderr);
        assert!(
            stderr.starts_with("skipping hooks in dependency graph"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn a_configuration_that_does_not_parse_exits_1_with_nothing_on_stdout() {
    let tree = TempTree::new().expect("an isolated tree");
    WorkspaceBuilder::new(&tree)
        .config("this is = = not toml\n")
        .build()
        .expect("a workspace");

    for args in [&[][..], &["--json"]] {
        let observed = graph(&tree, args);

        assert_eq!(observed.exit, Exit::Code(1), "{args:?}: {observed:?}");
        assert_eq!(text(&observed.stdout), "", "{args:?}");
    }
}
