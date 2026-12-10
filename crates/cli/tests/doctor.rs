//! `doctor` through the built binary: the exits and what each stream holds.

use std::path::Path;

use winter_workspace_test_support::{Exit, Observation, TempTree, WorkspaceBuilder, invoke};

fn doctor(tree: &TempTree, args: &[&str]) -> Observation {
    let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
    invocation.args = [&["doctor"], args]
        .concat()
        .iter()
        .map(Into::into)
        .collect();
    invoke(invocation).expect("an observation")
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("UTF-8")
}

fn extension(tree: &TempTree, manifest: &[u8]) {
    WorkspaceBuilder::new(tree)
        .config("[[standalone_repository]]\nname = \"tools\"\n")
        .file("tools/.git", b"gitdir: x\n")
        .file("tools/winter-ext.toml", manifest)
        .build()
        .expect("a workspace");
}

#[test]
fn a_failing_manifest_exits_1_with_the_footer_on_stderr_in_human_mode_only() {
    let tree = TempTree::new().expect("an isolated tree");
    extension(&tree, b"hooks = 1\n");

    let human = doctor(&tree, &[]);
    let json = doctor(&tree, &["--json"]);

    assert_eq!(human.exit, Exit::Code(1), "{human:?}");
    assert!(text(&human.stdout).contains("[tools]"));
    assert!(text(&human.stderr).ends_with(
        "✗ 1 fail / 1 warn / 15 total
"
    ));
    assert_eq!(json.exit, Exit::Code(1), "{json:?}");
    assert_eq!(text(&json.stderr), "");
    assert!(text(&json.stdout).starts_with("{\"type\":\"started\"}\n"));
}

#[test]
fn a_run_with_no_failure_exits_0() {
    let tree = TempTree::new().expect("an isolated tree");
    extension(&tree, b"");

    for args in [&[][..], &["--json"]] {
        let observed = doctor(&tree, args);

        assert_eq!(observed.exit, Exit::Code(0), "{args:?}: {observed:?}");
    }
}

#[test]
fn a_configuration_that_does_not_load_exits_1_with_the_error_on_stderr_alone() {
    let tree = TempTree::new().expect("an isolated tree");
    WorkspaceBuilder::new(&tree)
        .config("this is = = not toml\n")
        .build()
        .expect("a workspace");

    for args in [&[][..], &["--json"]] {
        let observed = doctor(&tree, args);

        assert_eq!(observed.exit, Exit::Code(1), "{args:?}: {observed:?}");
        assert_eq!(text(&observed.stdout), "", "{args:?}");
        assert!(text(&observed.stderr).contains("config.toml"), "{args:?}");
    }
}

#[test]
fn outside_any_workspace_exits_1_with_nothing_on_stdout() {
    let tree = TempTree::new().expect("an isolated tree");

    for args in [&[][..], &["--json"]] {
        let observed = doctor(&tree, args);

        assert_eq!(observed.exit, Exit::Code(1), "{args:?}: {observed:?}");
        assert_eq!(text(&observed.stdout), "", "{args:?}");
        assert!(!text(&observed.stderr).is_empty(), "{args:?}");
    }
}
