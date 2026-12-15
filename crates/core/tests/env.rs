//! The env command's complete output, failures, and attribution.

#[path = "support/in_process.rs"]
mod in_process;

use std::time::{Duration, Instant};
use winter_workspace_core::ENV_ATTRIBUTE;

use in_process::InProcess;
use winter_workspace_core::{EnvError, Termination};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

const CONFIG: &str = "base_port = 4000\nports_per_env = 20\nenv_aliases = [\"alpha\"]\n";
const STATE: &str = "[env_index]\nalpha = 1\n";

fn fixture(extra: &str, state: &str) -> TempTree {
    let tree = TempTree::new().expect("tree");
    WorkspaceBuilder::new(&tree)
        .config(&format!("{CONFIG}{extra}"))
        .state(state)
        .build()
        .expect("workspace");
    tree
}

#[test]
fn feature_lines_are_ordered_and_masking_starts_no_program() {
    let tree = fixture(
        "[env.feature.vars]\nAPI_PORT = \"${WINTER_PORT_BASE+1}\"\nDB_PASSWORD = { command = \"lookup\" }\n",
        STATE,
    );
    let called = tree.root().join("calls/lookup");
    tree.executable(
        &tree.root().join("bin/lookup"),
        &format!(
            "#!/bin/sh\nprintf called > '{}'\nprintf secret\n",
            called.display()
        ),
    )
    .expect("lookup stub");
    let before = snapshot(&tree.workspace_dir());
    let ended = InProcess::in_tree(&tree, &["env", "export", "alpha"]).run();
    ended.assert_success("masked");
    assert_eq!(
        ended.stdout,
        "export WINTER_ENV=alpha\nexport WINTER_ENV_INDEX=1\nexport WINTER_PORT_BASE=4020\nexport WINTER_WORKSPACE_PORT_BASE=4000\nexport WINTER_SERVICE_PREFIX=winter\nexport API_PORT=4021\nexport DB_PASSWORD='<unresolved:command>'\n"
    );
    assert!(!called.exists(), "masked lookup started");
    assert_eq!(snapshot(&tree.workspace_dir()), before);
    let resolved = InProcess::in_tree(&tree, &["env", "export", "alpha", "--resolve"]).run();
    resolved.assert_success("resolved");
    assert!(resolved.stdout.ends_with("export DB_PASSWORD=secret\n"));
    assert!(called.exists());
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

#[test]
fn workspace_omits_port_base_and_local_value_replaces_shared() {
    let tree = fixture("[env.workspace.vars]\nVALUE = \"shared\"\n", STATE);
    WorkspaceBuilder::new(&tree)
        .local_config("[env.workspace.vars]\nVALUE = \"local value\"\n")
        .build()
        .expect("local");
    let ended = InProcess::in_tree(&tree, &["env", "export", "workspace"]).run();
    ended.assert_success("workspace");
    assert_eq!(
        ended.stdout,
        "export WINTER_ENV=workspace\nexport WINTER_ENV_INDEX=0\nexport WINTER_WORKSPACE_PORT_BASE=4000\nexport WINTER_SERVICE_PREFIX=winter\nexport VALUE='local value'\n"
    );
    assert!(ended.command_attributes.is_empty());
}

#[test]
fn unknown_directory_and_buffer_slot_fail_without_stdout() {
    let tree = fixture("", "[env_index]\nalpha = 2\n");
    std::fs::create_dir(tree.workspace_dir().join("ghost")).expect("ghost directory");
    for (scope, diagnostic) in [
        ("ghost", "no env by that name is registered"),
        ("alpha", "buffer slot"),
    ] {
        let before = snapshot(&tree.workspace_dir());
        let ended = InProcess::in_tree(&tree, &["env", "export", scope]).run();
        assert!(matches!(ended.termination, Termination::Env(_)));
        assert_eq!(ended.termination.exit_code(), 1);
        assert_eq!(ended.stdout, "");
        let message = ended.termination.diagnostic().expect("diagnostic");
        assert!(message.contains(diagnostic), "{message}");
        assert_eq!(message.lines().count(), 1);
        assert_eq!(ended.stderr, "");
        assert_eq!(snapshot(&tree.workspace_dir()), before);
    }
}

#[test]
fn lookup_failure_keeps_details_and_discards_all_output() {
    let tree = fixture(
        "[env.feature.vars]\nFIRST = \"visible only on success\"\nTOKEN = { command = \"lookup\" }\n",
        STATE,
    );
    tree.executable(
        &tree.root().join("bin/lookup"),
        "#!/bin/sh\nprintf partial\nprintf 'lookup detail\\n' >&2\nexit 7\n",
    )
    .expect("stub");
    let ended = InProcess::in_tree(&tree, &["env", "export", "alpha", "--resolve"]).run();
    assert!(
        matches!(&ended.termination, Termination::Env(error) if matches!(**error, EnvError::Resolution(_)))
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    let message = ended.termination.diagnostic().expect("diagnostic");
    assert!(message.contains("lookup detail"), "{message}");
    assert!(message.contains("7"), "{message}");
    assert_eq!(ended.stderr, "");
}

#[test]
fn interrupt_aborts_quickly_with_no_stdout() {
    let tree = fixture(
        "[env.feature.vars]\nTOKEN = { command = \"sleep 60\" }\n",
        STATE,
    );
    let start = Instant::now();
    let ended = InProcess::in_tree(&tree, &["env", "export", "alpha", "--resolve"])
        .interrupt_pending()
        .run();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(matches!(
        ended.termination,
        Termination::Aborted { interrupted: true }
    ));
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    assert!(
        ended
            .termination
            .diagnostic()
            .expect("diagnostic")
            .to_lowercase()
            .contains("abort")
    );
    assert_eq!(ended.stderr, "");
}

#[test]
fn attribution_uses_first_segment_even_when_computation_fails() {
    let tree = fixture("", STATE);
    for (scope, expected) in [
        ("alpha/x", Some("alpha")),
        ("ghost", Some("ghost")),
        ("workspace", None),
        ("workspace/x", None),
        ("/x", None),
    ] {
        let ended = InProcess::in_tree(&tree, &["env", "export", scope]).run();
        assert_eq!(
            ended.command_attributes,
            expected
                .map(|name| vec![(ENV_ATTRIBUTE, name.to_owned())])
                .unwrap_or_default(),
            "{scope}"
        );
    }
    WorkspaceBuilder::new(&tree)
        .config("adopt_extensions = \"invalid\"\n")
        .build()
        .expect("bad config");
    let ended = InProcess::in_tree(&tree, &["env", "export", "alpha"]).run();
    assert!(matches!(ended.termination, Termination::Config(_)));
    assert_eq!(ended.stdout, "");
    assert_eq!(
        ended.command_attributes,
        vec![(ENV_ATTRIBUTE, "alpha".into())]
    );
}

#[test]
fn registry_failure_is_configuration_failure_even_for_workspace() {
    let tree = fixture("", "[");
    let ended = InProcess::in_tree(&tree, &["env", "export", "workspace"]).run();
    assert!(matches!(ended.termination, Termination::Config(_)));
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    assert!(
        ended
            .termination
            .diagnostic()
            .expect("diagnostic")
            .contains("state.toml")
    );
    assert_eq!(ended.stderr, "");
}

#[test]
fn literal_shell_syntax_is_printed_not_executed() {
    let tree = fixture(
        "[env.feature.vars]\nTOKEN = \"$(lookup); `lookup`\"\n",
        STATE,
    );
    let called = tree.root().join("calls/injected");
    tree.executable(
        &tree.root().join("bin/lookup"),
        &format!("#!/bin/sh\ntouch '{}'\n", called.display()),
    )
    .expect("stub");
    let ended = InProcess::in_tree(&tree, &["env", "export", "alpha", "--resolve"]).run();
    ended.assert_success("no program injection");
    assert!(
        ended
            .stdout
            .contains("export TOKEN='$(lookup); `lookup`'\n"),
        "{}",
        ended.stdout
    );
    assert!(!called.exists());
}
