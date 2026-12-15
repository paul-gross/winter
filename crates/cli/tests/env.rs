//! Shell consumption of environment lines and the binary's stdout failure contract.

use std::path::Path;

use winter_workspace_test_support::{
    Exit, StdoutFault, TempTree, WorkspaceBuilder, invoke, invoke_with_stdout,
};

fn fixture(config: &str) -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    WorkspaceBuilder::new(&tree)
        .config(config)
        .state("[env_index]\nalpha = 1\n")
        .build()
        .expect("a workspace");
    tree
}

#[test]
fn shell_eval_preserves_every_value_byte() {
    let tree = fixture(
        r#"
[env.feature.vars]
EMPTY = ""
QUOTE = "it's"
DOLLAR = "$HOME $(false) `false`"
SPACE = " two words "
NEWLINE = "first\nsecond\n"
LOOKUP = { command = "printf lookup-value" }
"#,
    );
    let script = tree.root().join("bin/consume");
    tree.executable(
        &script,
        r#"#!/bin/sh -eu
eval "$("$1" env export alpha --resolve)"
printf '%s\000' "$EMPTY" "$QUOTE" "$DOLLAR" "$SPACE" "$NEWLINE" "$LOOKUP" "$WINTER_ENV" "$WINTER_ENV_INDEX"
"#,
    )
    .expect("a shell consumer");
    let mut invocation = tree.invocation(&script);
    invocation.args = vec![env!("CARGO_BIN_EXE_winter-workspace").into()];
    let ended = invoke(invocation).expect("the shell runs to its end");
    assert_eq!(ended.exit, Exit::Code(0), "{ended:?}");
    assert_eq!(ended.stderr, b"");
    assert_eq!(
        ended.stdout,
        b"\0it's\0$HOME $(false) `false`\0 two words \0first\nsecond\n\0lookup-value\0alpha\x001\0"
    );
}

#[test]
fn failed_substitution_assigns_empty_and_preserves_status_and_diagnostic() {
    let tree = fixture("");
    let script = tree.root().join("bin/consume");
    tree.executable(
        &script,
        r#"#!/bin/sh -eu
value=stale
if value=$("$1" env export ghost); then
    exit 90
else
    status=$?
fi
printf '%s\000%s\000' "$status" "$value"
"#,
    )
    .expect("a shell consumer");
    let mut invocation = tree.invocation(&script);
    invocation.args = vec![env!("CARGO_BIN_EXE_winter-workspace").into()];
    let ended = invoke(invocation).expect("the shell runs to its end");
    assert_eq!(ended.exit, Exit::Code(0), "{ended:?}");
    assert_eq!(ended.stdout, b"1\0\0");
    let stderr = String::from_utf8(ended.stderr).expect("text diagnostic");
    assert!(stderr.contains("ghost"), "{stderr}");
    assert!(
        stderr.contains("no env by that name is registered"),
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}

#[test]
fn environment_output_ends_as_its_stdout_decides() {
    let tree = fixture("");
    for fault in [
        StdoutFault::ClosedPipe,
        StdoutFault::Full,
        StdoutFault::Closed,
    ] {
        let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
        invocation.args = vec!["env".into(), "export".into(), "alpha".into()];
        let ended = invoke_with_stdout(invocation, fault).expect("the binary runs to its end");
        let stderr = String::from_utf8(ended.stderr).expect("text diagnostic");
        match fault {
            StdoutFault::ClosedPipe => {
                assert_eq!(ended.exit, Exit::Code(1), "{fault:?}");
                assert_eq!(stderr, "", "{fault:?}");
            }
            StdoutFault::Full => {
                assert_eq!(ended.exit, Exit::Code(1), "{fault:?}");
                assert!(stderr.starts_with("error: "), "{stderr}");
                assert!(stderr.ends_with('\n'), "{stderr}");
                assert_eq!(stderr.lines().count(), 1, "{stderr}");
            }
            StdoutFault::Closed => {
                assert_eq!(ended.exit, Exit::Code(0), "{fault:?}");
                assert_eq!(stderr, "", "{fault:?}");
            }
        }
    }
}
