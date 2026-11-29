//! `ws status`: the documents it writes judged against a copy of the reference's v1 schema.

use serde_json::{Value, json};

#[path = "support/json_schema.rs"]
mod json_schema;

/// The reference's `schemas/ws-status-v1.json`, byte for byte.
const SCHEMA: &str = include_str!("data/ws-status-v1.json");

fn schema() -> Value {
    serde_json::from_str(SCHEMA).expect("the schema")
}

#[track_caller]
fn assert_valid(document: &Value) {
    assert_eq!(
        json_schema::validate(&schema(), document),
        Vec::<String>::new(),
        "{document}"
    );
}

/// The smallest document the schema admits, with one worktree row, one orphan, and one pin.
fn minimal() -> Value {
    json!({
        "schema_version": 1,
        "environments": [{
            "name": "alpha", "index": 1, "port_base": 4020, "feature_branch": null,
            "worktrees": [{
                "repo": "api", "branch": "alpha", "upstream": null, "ahead": 0, "behind": 0,
                "tracking_ahead": 0, "tracking_behind": 0, "tracking_ref_present": false, "staged": 0,
                "unstaged": 0, "untracked": 0, "dirty": 0, "last_commit_subject": null, "pinned": false,
                "main_branch": "main",
            }],
            "extensions": {},
        }],
        "projects": [],
        "standalones": [],
        "workspace": {
            "root_path": "/ws", "extensions": [],
            "orphans": [{"kind": "project_clone", "path": "/ws/a", "safe_to_remove": true, "notes": ""}],
            "drift_missing": [], "drift_undeclared": [],
            "standalone_pins": [{
                "name": "lib", "ref": "main", "kind": null, "locked_commit": null,
                "config_ref_drift": false, "head_drift": false, "head_commit": null,
            }],
        },
        "dashboard": {"configured_layout": "auto", "resolved_layout": "list"},
    })
}

#[test]
fn the_validator_passes_a_document_the_schema_admits() {
    assert_valid(&minimal());
}

/// A change of a document.
type Change = fn(&mut Value);

#[test]
fn the_validator_finds_each_way_a_document_breaks_the_schema() {
    let row = "/environments/0/worktrees/0";
    let breaks: [(&str, Change); 6] = [
        ("lacks \"repo\"", |d| {
            d["environments"][0]["worktrees"][0]
                .as_object_mut()
                .expect("a row")
                .remove("repo");
        }),
        ("is not allowed", |d| {
            d["environments"][0]["worktrees"][0]["more"] = json!(1);
        }),
        ("is not of type", |d| {
            d["environments"][0]["worktrees"][0]["ahead"] = json!("1");
        }),
        ("is below 0", |d| {
            d["environments"][0]["worktrees"][0]["dirty"] = json!(-1);
        }),
        ("is none of", |d| {
            d["workspace"]["standalone_pins"][0]["kind"] = json!("tree");
        }),
        ("is not 1", |d| d["schema_version"] = json!(2)),
    ];

    for (expected, change) in breaks {
        let mut document = minimal();
        change(&mut document);

        let violations = json_schema::validate(&schema(), &document);

        assert_eq!(violations.len(), 1, "{expected}: {violations:?}");
        assert!(violations[0].contains(expected), "{violations:?}");
    }
    let mut document = minimal();
    document["environments"][0]["worktrees"][0]["repo"] = json!(null);
    assert!(json_schema::validate(&schema(), &document)[0].starts_with(row));
}

#[test]
#[should_panic(expected = "does not read the schema keyword \"pattern\"")]
fn the_validator_refuses_a_keyword_it_does_not_read() {
    json_schema::validate(
        &json!({"type": "object", "properties": {"a": {"pattern": "x"}}}),
        &json!({}),
    );
}
