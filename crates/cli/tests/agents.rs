//! The inspection process keeps its single document separate from warning records.

use std::path::Path;

use serde_json::Value;
use winter_workspace_test_support::{Exit, TempTree, WorkspaceBuilder, invoke, snapshot};

#[test]
fn failed_cells_exit_zero_and_json_suppresses_only_the_human_notice() {
    let tree = TempTree::new().expect("isolated tree");
    WorkspaceBuilder::new(&tree)
        .config(
            "adopt_extensions = \"all\"\n\
             [[standalone_repository]]\nname = \"kit\"\n\
             [agent_model_overrides]\nghost = \"sonnet\"\n",
        )
        .file("kit/winter-ext.toml", b"prefix = \"fx\"\n")
        .file("kit/agents/00-bad.md", b"not frontmatter\n")
        .file(
            "kit/agents/01-agent.md",
            b"---\nname: broken\ndescription: broken\nmodel: nonexistent\n---\n",
        )
        .build()
        .expect("workspace");
    for json in [false, true] {
        let before = snapshot(tree.root());
        let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
        invocation.args = vec!["inspect".into(), "agents".into()];
        if json {
            invocation.args.push("--json".into());
        }
        let ended = invoke(invocation).expect("bounded binary invocation");
        assert_eq!(snapshot(tree.root()), before);
        assert_eq!(ended.exit, Exit::Code(0), "{ended:?}");
        let stdout = String::from_utf8(ended.stdout).expect("UTF-8 stdout");
        let stderr = String::from_utf8(ended.stderr).expect("UTF-8 stderr");
        assert!(stderr.contains("extension kit"), "{stderr}");
        assert!(stderr.contains("00-bad.md"), "{stderr}");
        assert!(stderr.contains("does not start with `---`"), "{stderr}");
        assert!(!stdout.contains("00-bad.md"));
        assert_eq!(
            stderr.contains("overrides matching no installed agent: ghost"),
            !json
        );
        if json {
            assert_eq!(stdout.lines().count(), 1);
            assert!(stdout.ends_with('\n'));
            let doc: Value = serde_json::from_str(&stdout).expect("stdout is one document");
            assert_eq!(doc["agents"].as_array().unwrap().len(), 3);
            for row in doc["agents"].as_array().unwrap() {
                assert!(row["error"].as_str().unwrap().contains("nonexistent"));
                assert_eq!(row.get("model"), Some(&Value::Null));
                assert_eq!(row.get("effort"), Some(&Value::Null));
            }
            assert_eq!(
                stderr.lines().count(),
                1,
                "default logging is message alone"
            );
            assert!(stderr.starts_with("extension kit:"), "{stderr}");
        } else {
            assert!(stdout.contains("Effective matrix"));
            assert!(stdout.contains("error"));
        }
    }
}

#[test]
fn configuration_refusal_exits_one_with_no_stdout() {
    let tree = TempTree::new().expect("isolated tree");
    WorkspaceBuilder::new(&tree)
        .config("[agent_model_overrides]\nghost = \"nonexistent\"\n")
        .build()
        .expect("workspace");
    for args in [
        &["inspect", "agents"][..],
        &["inspect", "agents", "--json"][..],
    ] {
        let before = snapshot(tree.root());
        let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
        invocation.args = args.iter().map(Into::into).collect();
        let ended = invoke(invocation).expect("bounded binary invocation");
        assert_eq!(snapshot(tree.root()), before);
        assert_eq!(ended.exit, Exit::Code(1), "{ended:?}");
        assert!(ended.stdout.is_empty());
        let stderr = String::from_utf8(ended.stderr).expect("UTF-8 diagnostic");
        assert_eq!(stderr.lines().count(), 1);
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(stderr.contains("nonexistent"), "{stderr}");
    }
}
