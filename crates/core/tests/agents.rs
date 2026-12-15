//! Read-only model inspection through the command boundary.

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};
use serde_json::{Value, json};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

const CONFIG: &str = r#"
adopt_extensions = "all"
[[standalone_repository]]
name = "kit"
[model_tiers]
sonnet = { claude = "global-model" }
custom = { claude = "custom-model" }
[agent_model_overrides]
zghost = "custom"
layered = { claude = "shared-model" }
aghost = { codex = { effort = "low" } }
"#;

fn fixture(mode: &str) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    WorkspaceBuilder::new(&tree)
        .config(&CONFIG.replace("\"all\"", &format!("{mode:?}")))
        .local_config(
            "[agent_model_overrides]\nlayered = { claude = { model = \"local-model\", effort = \"high\" } }\n",
        )
        .file("kit/winter-ext.toml", b"prefix = \"fx\"\n")
        .file("kit/agents/00-invalid.md", b"not frontmatter\n")
        .file(
            "kit/agents/01-layered.md",
            b"---\nname: layered\ndescription: layered\nmodel: sonnet\nclaude:\n  model: block-model\n  effort: medium\n---\nBody\n",
        )
        .file(
            "kit/agents/02-duplicate.md",
            b"---\nname: duplicate\ndescription: first\nclaude:\n  model: first-model\n---\n",
        )
        .file(
            "kit/agents/03-duplicate.md",
            b"---\nname: duplicate\ndescription: second\nclaude:\n  model: last-model\n---\n",
        )
        .file(
            "kit/agents/04-unknown.md",
            b"---\nname: unknown\ndescription: unknown\nmodel: absent-tier\n---\n",
        )
        .file(
            "kit/agents/05-native.md",
            b"---\nname: native\ndescription: native\ncodex:\n  bad: null\n---\n",
        )
        .file(
            "kit/agents/06-custom.md",
            b"---\nname: custom\ndescription: custom\nmodel: custom\n---\n",
        )
        .file("kit/agents/README.md", b"not an agent\n")
        .file(".winter/config.lock", b"# untouched\n")
        .build()
        .expect("fixture workspace");
    tree
}

fn inspect(tree: &TempTree, args: &[&str]) -> Ended {
    let before = snapshot(tree.root());
    let ended = InProcess::in_tree(tree, args).run();
    assert_eq!(snapshot(tree.root()), before, "{args:?} must write nothing");
    ended
}

#[test]
fn installed_copy_states_are_reported_without_writes() {
    let tree = TempTree::new().unwrap();
    WorkspaceBuilder::new(&tree)
        .config("adopt_extensions = 'all'\n[[standalone_repository]]\nname = 'kit'\n[model_tiers.custom]\nclaude = 'model'\ncodex = 'model'\nopencode = 'model'\n")
        .file("kit/winter-ext.toml", b"prefix = 'kit'\n")
        .file("kit/agents/rev.md", b"---\nname: rev\ndescription: agent\nmodel: custom\n---\n")
        .file("kit/agents/bad.md", b"---\nname: bad\ndescription: bad\nmodel: unknown\n---\n")
        .build().unwrap();
    let check = |expected: [&str; 3]| {
        let doc = inspect(&tree, &["inspect", "agents", "--json"]).document("copy states");
        let rows = doc["agents"].as_array().unwrap();
        for (harness, state) in ["claude", "codex", "opencode"].into_iter().zip(expected) {
            let row = rows
                .iter()
                .find(|r| r["agent"] == "rev" && r["harness"] == harness)
                .unwrap();
            assert_eq!(row["on_disk"], state);
        }
        assert!(
            rows.iter()
                .filter(|r| r["agent"] == "bad")
                .all(|r| r["on_disk"].is_null() && r["error"].is_string())
        );
    };
    check(["missing"; 3]);
    let human = inspect(&tree, &["inspect", "agents"]);
    human.assert_succeeded("human missing copies");
    let row = human
        .stdout
        .lines()
        .find(|line| line.starts_with("rev "))
        .unwrap();
    assert_eq!(row.matches("model  [missing]").count(), 3, "{row}");
    let root = tree.workspace_dir();
    for (path, content) in [
        (
            ".claude/agents/kit-rev.md",
            "---\nname: rev\ndescription: agent\nmodel: model\n---\n",
        ),
        (
            ".codex/agents/kit-rev.toml",
            "name = \"rev\"\ndescription = \"agent\"\nmodel = \"model\"\n",
        ),
        (
            ".opencode/agent/kit-rev.md",
            "---\ndescription: agent\nmodel: model\nmode: subagent\n---\n",
        ),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    check(["in_sync"; 3]);
    std::fs::write(root.join(".codex/agents/kit-rev.toml"), b"edited\n").unwrap();
    check(["in_sync", "stale", "in_sync"]);
    let human = inspect(&tree, &["inspect", "agents"]);
    human.assert_succeeded("human copy states");
    let row = human
        .stdout
        .lines()
        .find(|line| line.starts_with("rev "))
        .unwrap();
    assert!(row.contains("model  [stale]"), "{row}");
    assert_eq!(row.matches("[stale]").count(), 1);
    assert!(!row.contains("[missing]"));
}

#[test]
fn document_keeps_provenance_nulls_order_duplicates_and_failed_cells() {
    let tree = fixture("all");
    let ended = inspect(&tree, &["inspect", "agents", "--json"]);
    ended.assert_succeeded("inspection with failed cells");
    assert_eq!(
        ended.announced,
        Some(vec!["inspect".to_owned(), "agents".to_owned()])
    );
    assert_eq!(ended.stdout.lines().count(), 1);
    let doc: Value = serde_json::from_str(&ended.stdout).expect("one document");
    assert_eq!(doc.as_object().unwrap().len(), 3);
    let tiers = doc["tiers"].as_array().unwrap();
    let expected: Vec<_> = ["custom", "fable", "haiku", "opus", "sonnet"]
        .into_iter()
        .flat_map(|label| ["claude", "codex", "opencode"].map(|h| (label, h)))
        .collect();
    assert_eq!(
        tiers
            .iter()
            .map(|r| (r["label"].as_str().unwrap(), r["harness"].as_str().unwrap()))
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        tiers[1],
        json!({
            "label": "custom", "harness": "codex", "code_default": null,
            "tier_override": null, "effective": null, "effective_layer": null
        })
    );
    let overrides = doc["agent_overrides"].as_array().unwrap();
    assert_eq!(
        overrides
            .iter()
            .map(|r| r["agent"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["aghost", "layered", "zghost"]
    );
    assert_eq!(
        overrides[0],
        json!({
            "agent": "aghost", "source": "config.toml", "matches_installed": false, "tier": null,
            "harnesses": {"claude": null, "codex": {"model": null, "effort": "low", "error": null}, "opencode": null}
        })
    );
    assert_eq!(overrides[1]["source"], "config.local.toml");
    assert_eq!(overrides[1]["matches_installed"], true);
    assert_eq!(overrides[2]["tier"], "custom");
    for harness in ["codex", "opencode"] {
        let cell = &overrides[2]["harnesses"][harness];
        assert_eq!(cell["model"], Value::Null);
        assert_eq!(cell["effort"], Value::Null);
        assert!(cell["error"].as_str().unwrap().contains("zghost"));
    }
    let agents = doc["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 18);
    for (rows, harness) in agents.chunks(6).zip(["claude", "codex", "opencode"]) {
        assert_eq!(
            rows.iter()
                .map(|r| r["agent"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "layered",
                "duplicate",
                "duplicate",
                "unknown",
                "native",
                "custom"
            ]
        );
        for row in rows {
            assert_eq!(row["harness"], harness);
            assert_eq!(row["extension"], "kit");
            assert_eq!(
                row["installed_name"],
                format!("fx-{}", row["agent"].as_str().unwrap())
            );
            assert_eq!(row.as_object().unwrap().len(), 8);
            assert_eq!(
                row["on_disk"],
                if row["error"].is_null() {
                    json!("missing")
                } else {
                    Value::Null
                }
            );
        }
    }
    assert_eq!(
        agents[0]["model"],
        json!({
            "declared_tier": "sonnet", "code_default": "sonnet",
            "tier_override": {"value": "global-model", "source": "config.toml"},
            "harness_block": "block-model",
            "agent_override": {"value": "local-model", "tier": null, "source": "config.local.toml"},
            "effective": "local-model", "effective_layer": "agent_override"
        })
    );
    assert_eq!(
        agents[0]["effort"],
        json!({
            "harness_block": "medium",
            "agent_override": {"value": "high", "source": "config.local.toml"},
            "effective": "high", "effective_layer": "agent_override"
        })
    );
    assert_eq!(agents[1]["model"]["effective"], "first-model");
    assert_eq!(agents[2]["model"]["effective"], "last-model");
    assert_eq!(
        agents[6]["model"],
        json!({
            "declared_tier": "sonnet", "code_default": "gpt-6.1-terra",
            "tier_override": null, "harness_block": null, "agent_override": null,
            "effective": "gpt-6.1-terra", "effective_layer": "code_default"
        })
    );
    assert_eq!(
        agents[6]["effort"],
        json!({
            "harness_block": null, "agent_override": null, "effective": null, "effective_layer": "inherited"
        })
    );
    assert_eq!(agents[6]["error"], Value::Null);
    for index in [3, 9, 15, 10, 11, 17] {
        let row = &agents[index];
        assert_eq!(row.get("model"), Some(&Value::Null));
        assert_eq!(row.get("effort"), Some(&Value::Null));
        assert!(
            row["error"]
                .as_str()
                .unwrap()
                .contains(row["agent"].as_str().unwrap())
        );
    }
    assert!(agents[10]["error"].as_str().unwrap().contains("bad"));
    assert_eq!(agents[4]["error"], Value::Null);
    assert_eq!(agents[16]["error"], Value::Null);
    assert!(ended.stderr.contains("extension kit"));
    assert!(ended.stderr.contains("00-invalid.md"));
    assert!(ended.stderr.contains("does not start with `---`"));
    assert!(ended.stderr.contains("zghost"));
    assert!(
        !ended
            .stderr
            .contains("overrides matching no installed agent")
    );
}

#[test]
fn human_inspection_collapses_duplicate_rows_and_adds_only_the_unmatched_notice() {
    let tree = fixture("all");
    let ended = inspect(&tree, &["inspect", "agents"]);
    ended.assert_succeeded("human inspection");
    for text in [
        "Code defaults",
        "Global overrides",
        "Effective matrix",
        "Legend",
        "last-model",
        "error",
    ] {
        assert!(ended.stdout.contains(text), "{text}: {}", ended.stdout);
    }
    assert!(!ended.stdout.contains("first-model"));
    assert!(
        ended
            .stderr
            .contains("warning: overrides matching no installed agent: aghost, zghost")
    );
    assert!(ended.stderr.contains("00-invalid.md"));
}

#[test]
fn adoption_none_is_empty_and_marks_every_override_unmatched() {
    let tree = fixture("none");
    let ended = inspect(&tree, &["inspect", "agents", "--json"]);
    ended.assert_succeeded("adoption disabled");
    let doc: Value = serde_json::from_str(&ended.stdout).unwrap();
    assert_eq!(doc["agents"], json!([]));
    assert!(
        doc["agent_overrides"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["matches_installed"] == false)
    );
    assert!(!ended.stderr.contains("00-invalid.md"));
    assert!(
        !ended
            .stderr
            .contains("overrides matching no installed agent")
    );
    let human = inspect(&tree, &["inspect", "agents"]);
    human.assert_succeeded("human adoption disabled");
    assert!(human.stdout.contains("(no installed agents)"));
    assert!(human.stderr.contains("aghost, layered, zghost"));
}

#[test]
fn local_tier_and_installed_effort_only_override_keep_distinct_provenance() {
    let tree = TempTree::new().unwrap();
    WorkspaceBuilder::new(&tree)
        .config(
            "adopt_extensions = \"all\"\n[[standalone_repository]]\nname = \"kit\"\n\
             [agent_model_overrides]\nbeta = { codex = { effort = \"high\" } }\n",
        )
        .local_config("[model_tiers]\nopus = { codex = \"local-opus-codex\" }\n")
        .file("kit/winter-ext.toml", b"prefix = \"fx\"\n")
        .file(
            "kit/agents/alpha.md",
            b"---\nname: alpha\ndescription: alpha\nmodel: opus\n---\n",
        )
        .file(
            "kit/agents/beta.md",
            b"---\nname: beta\ndescription: beta\nmodel: sonnet\n---\n",
        )
        .build()
        .unwrap();
    let doc =
        inspect(&tree, &["inspect", "agents", "--json"]).document("local tier and effort override");
    let tier = doc["tiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["label"] == "opus" && row["harness"] == "codex")
        .unwrap();
    assert_eq!(
        tier,
        &json!({
            "label": "opus", "harness": "codex", "code_default": "gpt-6.2-sol",
            "tier_override": {"value": "local-opus-codex", "source": "config.local.toml"},
            "effective": "local-opus-codex", "effective_layer": "tier_override"
        })
    );
    assert_eq!(
        doc["agent_overrides"],
        json!([{
            "agent": "beta", "source": "config.toml", "matches_installed": true, "tier": null,
            "harnesses": {"claude": null, "codex": {"model": null, "effort": "high", "error": null}, "opencode": null}
        }])
    );
    let alpha = doc["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["agent"] == "alpha" && row["harness"] == "codex")
        .unwrap();
    assert_eq!(
        alpha["model"],
        json!({
            "declared_tier": "opus", "code_default": "gpt-6.2-sol",
            "tier_override": {"value": "local-opus-codex", "source": "config.local.toml"},
            "harness_block": null, "agent_override": null,
            "effective": "local-opus-codex", "effective_layer": "tier_override"
        })
    );
    assert_eq!(alpha["error"], Value::Null);
    let beta = doc["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["agent"] == "beta" && row["harness"] == "codex")
        .unwrap();
    assert_eq!(
        beta,
        &json!({
            "agent": "beta", "harness": "codex", "extension": "kit", "installed_name": "fx-beta",
            "model": {
                "declared_tier": "sonnet", "code_default": "gpt-6.1-terra",
                "tier_override": null, "harness_block": null, "agent_override": null,
                "effective": "gpt-6.1-terra", "effective_layer": "code_default"
            },
            "effort": {
                "harness_block": null,
                "agent_override": {"value": "high", "source": "config.toml"},
                "effective": "high", "effective_layer": "agent_override"
            },
            "error": null, "on_disk": "missing"
        })
    );
}

#[test]
fn invalid_utf8_warns_and_continues_while_nested_agents_are_excluded() {
    let tree = TempTree::new().unwrap();
    WorkspaceBuilder::new(&tree)
        .config("adopt_extensions = \"all\"\n[[standalone_repository]]\nname = \"kit\"\n")
        .file("kit/winter-ext.toml", b"prefix = \"fx\"\n")
        .file("kit/agents/00-nonutf8.md", b"\xff\n")
        .file(
            "kit/agents/beta.md",
            b"---\nname: beta\ndescription: beta\nmodel: sonnet\n---\n",
        )
        .file(
            "kit/agents/sub/gamma.md",
            b"---\nname: gamma\ndescription: nested agent\nmodel: sonnet\n---\n",
        )
        .build()
        .unwrap();
    let ended = inspect(&tree, &["inspect", "agents", "--json"]);
    ended.assert_succeeded("invalid UTF-8 leaves other agents available");
    assert_eq!(
        ended.stderr,
        format!(
            "extension kit: {}: the file is not UTF-8\n",
            tree.root()
                .join("workspace/kit/agents/00-nonutf8.md")
                .display()
        )
    );
    let doc: Value = serde_json::from_str(&ended.stdout).unwrap();
    let agents = doc["agents"].as_array().unwrap();
    assert_eq!(
        agents
            .iter()
            .map(|row| (
                row["agent"].as_str().unwrap(),
                row["harness"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("beta", "claude"), ("beta", "codex"), ("beta", "opencode")]
    );
    assert!(agents.iter().all(|row| row["error"] == Value::Null));
}

#[test]
fn unknown_model_tier_vendor_is_a_config_error_without_writes() {
    let tree = TempTree::new().unwrap();
    WorkspaceBuilder::new(&tree)
        .config("[model_tiers]\nopus = { unknown_vendor = \"model\" }\n")
        .build()
        .unwrap();
    for args in [
        &["inspect", "agents"][..],
        &["inspect", "agents", "--json"][..],
    ] {
        let ended = inspect(&tree, args);
        let winter_workspace_core::Termination::Config(error) =
            ended.wrote_nothing(1, "unknown tier vendor")
        else {
            panic!("unknown vendor must be a ConfigError");
        };
        assert!(matches!(
            error.as_ref(),
            winter_workspace_core::ConfigError::ModelTier {
                label,
                fault: winter_workspace_core::ModelTierFault::UnknownVendor { vendor }
            } if label == "opus" && vendor == "unknown_vendor"
        ));
    }
}

#[test]
fn invalid_configuration_is_refused_without_a_document_or_any_write() {
    for config in [
        "[model_tiers]\nsonnet = 3\n",
        "[agent_model_overrides]\nghost = \"unknown\"\n",
    ] {
        let tree = TempTree::new().unwrap();
        WorkspaceBuilder::new(&tree).config(config).build().unwrap();
        for args in [
            &["inspect", "agents"][..],
            &["inspect", "agents", "--json"][..],
        ] {
            let ended = inspect(&tree, args);
            assert!(matches!(
                ended.wrote_nothing(1, "invalid model configuration"),
                winter_workspace_core::Termination::Config(_)
            ));
        }
    }
}
