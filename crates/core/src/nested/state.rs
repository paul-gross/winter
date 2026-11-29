//! What a nested workspace holds, read from the document its `ws status --json` writes, and the member
//! `ws status` reports of it. The read is pure: it takes a parsed document and reads no file.
//!
//! The read takes schema version 1. Fields it does not name are ignored, so the document of a newer child
//! that adds fields still reads. An absent count of local work reads as unknown, never as none.

use serde_json::{Map, Value};

const SCHEMA_VERSION: u64 = 1;
const NESTED_UNPUSHED: &str = "unpushed work in its nested workspace";

/// What a nested workspace holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedState {
    /// The child's environments, in the order of its document.
    pub envs: Vec<NestedEnv>,
    /// The child's source checkouts and standalones holding local work, each labelled with its reasons.
    pub checkouts: Vec<String>,
}

/// One environment of a nested workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedEnv {
    pub name: String,
    /// The names of the repositories that are dirty.
    pub dirty: Vec<String>,
    /// One `<repo> (<reason>, ...)` for each repository holding unpushed work.
    pub unpushed: Vec<String>,
}

impl NestedState {
    pub fn env_count(&self) -> usize {
        self.envs.len()
    }

    /// Whether any environment has a dirty repository. The source checkouts do not count here.
    pub fn dirty(&self) -> bool {
        self.envs.iter().any(|env| !env.dirty.is_empty())
    }

    /// `<env>/<entry>` for every entry of every environment, then the checkouts.
    pub fn unpushed(&self) -> Vec<String> {
        self.envs
            .iter()
            .flat_map(|env| {
                env.unpushed
                    .iter()
                    .map(move |entry| format!("{}/{entry}", env.name))
            })
            .chain(self.checkouts.iter().cloned())
            .collect()
    }
}

/// The `nested` member of a worktree row of `ws status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedMember {
    /// `None` when `error` is set.
    pub env_count: Option<usize>,
    pub dirty: bool,
    pub unpushed: bool,
    /// Why the nested workspace could not be read.
    pub error: Option<String>,
}

/// A status document that does not have the shape of schema version 1. The text names the field and what it
/// held.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ShapeFault(pub String);

/// The workspace root the document reports, `None` when it names none. A document that is not an object of
/// schema version 1 is a fault.
pub fn reported_root(document: &Value) -> Result<Option<&str>, ShapeFault> {
    let status = object(document, "the status document")?;
    let version = status.get("schema_version");
    if version.and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
        return Err(ShapeFault(format!(
            "has schema_version {}; expected {SCHEMA_VERSION}",
            held(version)
        )));
    }
    Ok(document
        .get("workspace")
        .and_then(|workspace| workspace.get("root_path"))
        .and_then(Value::as_str))
}

/// The environments, dirty repositories, and unpushed work the document reports. The schema version is not
/// checked here but by [`reported_root`].
///
/// `present` names the standalones the child declares whose location exists. One the document has no row for
/// is held as work of unknown state, because the child leaves out a standalone it failed to probe.
pub fn parse(document: &Value, present: &[String]) -> Result<NestedState, ShapeFault> {
    let status = object(document, "the status document")?;
    let envs = array(status.get("environments"), "environments")?
        .iter()
        .enumerate()
        .map(|(index, value)| environment(value, &format!("environments[{index}]")))
        .collect::<Result<_, _>>()?;

    let mut checkouts = Vec::new();
    for (index, value) in array(status.get("projects"), "projects")?
        .iter()
        .enumerate()
    {
        let (repo, reasons) = checkout(value, &format!("projects[{index}]"))?;
        checkouts.extend(entry(&format!("projects/{repo}"), &reasons));
    }
    let mut seen = Vec::new();
    for (index, value) in array(status.get("standalones"), "standalones")?
        .iter()
        .enumerate()
    {
        let (repo, reasons) = checkout(value, &format!("standalones[{index}]"))?;
        checkouts.extend(entry(&format!("standalone {repo}"), &reasons));
        seen.push(repo);
    }
    checkouts.extend(
        present
            .iter()
            .filter(|name| !seen.contains(&name.as_str()))
            .map(|name| format!("standalone {name} (state unknown)")),
    );

    Ok(NestedState { envs, checkouts })
}

fn environment(value: &Value, at: &str) -> Result<NestedEnv, ShapeFault> {
    let env = object(value, at)?;
    let name = string(env.get("name"), &format!("{at}.name"))?.to_owned();
    let mut dirty = Vec::new();
    let mut unpushed = Vec::new();
    let worktrees = array(env.get("worktrees"), &format!("{at}.worktrees"))?;
    for (index, value) in worktrees.iter().enumerate() {
        let row = worktree(value, &format!("{at}.worktrees[{index}]"))?;
        if row.dirty {
            dirty.push(row.repo.to_owned());
        }
        unpushed.extend(entry(row.repo, &row.reasons));
    }
    Ok(NestedEnv {
        name,
        dirty,
        unpushed,
    })
}

/// What one worktree row of an environment says.
struct Worktree<'a> {
    repo: &'a str,
    dirty: bool,
    reasons: Vec<&'static str>,
}

fn worktree<'a>(value: &'a Value, at: &str) -> Result<Worktree<'a>, ShapeFault> {
    let row = object(value, at)?;
    let repo = string(row.get("repo"), &format!("{at}.repo"))?;
    let mut dirty = count(row.get("dirty"), &format!("{at}.dirty"))? > 0;
    let ahead = count(row.get("ahead"), &format!("{at}.ahead"))?;
    let tracking_ahead = count(row.get("tracking_ahead"), &format!("{at}.tracking_ahead"))?;
    // A configured upstream whose tracking ref is missing holds nothing remotely.
    let held_upstream = match string_or_null(row.get("upstream"), &format!("{at}.upstream"))? {
        Some(_) => flag(
            row.get("tracking_ref_present"),
            &format!("{at}.tracking_ref_present"),
        )?,
        None => false,
    };

    let mut reasons = Vec::new();
    if tracking_ahead > 0 {
        reasons.push("unpushed commits");
    } else if ahead > 0 && !held_upstream {
        reasons.push("unpushed branch");
    }

    if let Some(value) = row.get("nested") {
        let at = format!("{at}.nested");
        let nested = object(value, &at)?;
        let error = string_or_null(nested.get("error"), &format!("{at}.error"))?;
        let nested_dirty = flag(nested.get("dirty"), &format!("{at}.dirty"))?;
        dirty = dirty || nested_dirty || error.is_some();
        if flag(nested.get("unpushed"), &format!("{at}.unpushed"))? {
            reasons.push(NESTED_UNPUSHED);
        }
    }

    Ok(Worktree {
        repo,
        dirty,
        reasons,
    })
}

/// The repository of one source checkout or standalone row, and the local work it holds.
fn checkout<'a>(value: &'a Value, at: &str) -> Result<(&'a str, Vec<&'static str>), ShapeFault> {
    let row = object(value, at)?;
    let repo = string(row.get("repo"), &format!("{at}.repo"))?;
    let dirty = count(row.get("dirty"), &format!("{at}.dirty"))?;
    let ahead_origin = count(row.get("ahead_origin"), &format!("{at}.ahead_origin"))?;
    let optional = |name: &str| {
        row.get(name)
            .map(|value| count(Some(value), &format!("{at}.{name}")))
            .transpose()
    };
    let local_only_commits = optional("local_only_commits")?;
    let stashes = optional("stashes")?;

    let reasons = [
        (dirty > 0, "uncommitted changes"),
        (ahead_origin > 0, "ahead of origin"),
        (
            local_only_commits.is_some_and(|commits| commits > 0),
            "local-only commits",
        ),
        (stashes.is_some_and(|stashes| stashes > 0), "stashes"),
        (local_only_commits.is_none(), "local-only commits unknown"),
        (stashes.is_none(), "stashes unknown"),
    ]
    .into_iter()
    .filter_map(|(holds, reason)| holds.then_some(reason))
    .collect();
    Ok((repo, reasons))
}

/// `<place> (<reason>, ...)`, or nothing when there is no reason.
fn entry(place: &str, reasons: &[&str]) -> Option<String> {
    (!reasons.is_empty()).then(|| format!("{place} ({})", reasons.join(", ")))
}

fn object<'a>(value: &'a Value, at: &str) -> Result<&'a Map<String, Value>, ShapeFault> {
    value
        .as_object()
        .ok_or_else(|| fault(at, Some(value), "an object"))
}

fn array<'a>(value: Option<&'a Value>, at: &str) -> Result<&'a [Value], ShapeFault> {
    value
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| fault(at, value, "an array"))
}

fn string<'a>(value: Option<&'a Value>, at: &str) -> Result<&'a str, ShapeFault> {
    value
        .and_then(Value::as_str)
        .ok_or_else(|| fault(at, value, "a string"))
}

/// An absent field reads as null.
fn string_or_null<'a>(value: Option<&'a Value>, at: &str) -> Result<Option<&'a str>, ShapeFault> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(fault(at, value, "a string or null")),
    }
}

fn count(value: Option<&Value>, at: &str) -> Result<u64, ShapeFault> {
    value
        .and_then(Value::as_u64)
        .ok_or_else(|| fault(at, value, "a non-negative integer"))
}

fn flag(value: Option<&Value>, at: &str) -> Result<bool, ShapeFault> {
    value
        .and_then(Value::as_bool)
        .ok_or_else(|| fault(at, value, "a boolean"))
}

fn fault(at: &str, value: Option<&Value>, expected: &str) -> ShapeFault {
    ShapeFault(format!("{at} is {}; expected {expected}", held(value)))
}

/// How a fault names what a field held. A container is named by its kind alone, since its text has no bound.
fn held(value: Option<&Value>) -> String {
    match value {
        None => "absent".to_owned(),
        Some(Value::Array(_)) => "an array".to_owned(),
        Some(Value::Object(_)) => "an object".to_owned(),
        Some(scalar) => scalar.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn worktree_row() -> Value {
        json!({
            "repo": "app", "dirty": 0, "ahead": 0, "tracking_ahead": 0,
            "upstream": "origin/alpha", "tracking_ref_present": true,
        })
    }

    fn checkout_row(repo: &str) -> Value {
        json!({"repo": repo, "dirty": 0, "ahead_origin": 0, "local_only_commits": 0, "stashes": 0})
    }

    fn document(worktrees: Vec<Value>) -> Value {
        json!({
            "schema_version": 1,
            "environments": [{"name": "alpha", "worktrees": worktrees}],
            "projects": [],
            "standalones": [],
        })
    }

    /// `base` with each member of `changes` set in it.
    fn with(mut base: Value, changes: Value) -> Value {
        for (name, value) in changes.as_object().expect("an object of changes") {
            base[name] = value.clone();
        }
        base
    }

    fn without(mut base: Value, name: &str) -> Value {
        base.as_object_mut().expect("an object").remove(name);
        base
    }

    fn nested_env(name: &str, dirty: &[&str], unpushed: &[&str]) -> NestedEnv {
        NestedEnv {
            name: name.to_owned(),
            dirty: dirty.iter().map(|&repo| repo.to_owned()).collect(),
            unpushed: unpushed.iter().map(|&entry| entry.to_owned()).collect(),
        }
    }

    fn read(document: &Value) -> NestedState {
        parse(document, &[]).expect("a document of schema version 1")
    }

    fn the_env(changes: Value) -> NestedEnv {
        read(&document(vec![with(worktree_row(), changes)]))
            .envs
            .remove(0)
    }

    fn fault_of(document: &Value) -> String {
        parse(document, &[]).expect_err("a shape fault").0
    }

    #[test]
    fn a_schema_version_other_than_the_integer_1_is_a_fault() {
        for (document, held) in [
            (json!({"schema_version": 2}), "2"),
            (json!({"schema_version": "1"}), "\"1\""),
            (json!({"schema_version": 1.0}), "1.0"),
            (json!({"schema_version": true}), "true"),
            (json!({}), "absent"),
        ] {
            assert_eq!(
                reported_root(&document),
                Err(ShapeFault(format!("has schema_version {held}; expected 1")))
            );
        }
    }

    #[test]
    fn a_document_that_is_no_object_is_a_fault() {
        let expected = ShapeFault("the status document is an array; expected an object".to_owned());
        assert_eq!(reported_root(&json!([])), Err(expected.clone()));
        assert_eq!(parse(&json!([]), &[]), Err(expected));
    }

    #[test]
    fn the_reported_root_is_the_string_the_workspace_object_holds() {
        let named = json!({"schema_version": 1, "workspace": {"root_path": "/ws/child"}});
        assert_eq!(reported_root(&named), Ok(Some("/ws/child")));
        for unnamed in [
            json!({"schema_version": 1}),
            json!({"schema_version": 1, "workspace": "/ws/child"}),
            json!({"schema_version": 1, "workspace": {}}),
            json!({"schema_version": 1, "workspace": {"root_path": 7}}),
        ] {
            assert_eq!(reported_root(&unnamed), Ok(None), "{unnamed}");
        }
    }

    #[test]
    fn a_count_that_is_no_non_negative_integer_names_its_field() {
        for (value, held) in [
            (json!(-1), "-1"),
            (json!(1.5), "1.5"),
            (json!(true), "true"),
            (json!(null), "null"),
        ] {
            for name in ["dirty", "ahead", "tracking_ahead"] {
                let changed = document(vec![with(worktree_row(), json!({ name: value }))]);
                assert_eq!(
                    fault_of(&changed),
                    format!(
                        "environments[0].worktrees[0].{name} is {held}; expected a non-negative integer"
                    )
                );
            }
            for field in ["projects", "standalones"] {
                for name in ["dirty", "ahead_origin", "local_only_commits", "stashes"] {
                    let row = with(checkout_row("app"), json!({ name: value }));
                    let changed = with(document(vec![]), json!({ field: [row] }));
                    assert_eq!(
                        fault_of(&changed),
                        format!("{field}[0].{name} is {held}; expected a non-negative integer")
                    );
                }
            }
        }
    }

    #[test]
    fn each_field_of_another_kind_names_its_path() {
        let whole = document(vec![]);
        for name in ["environments", "projects", "standalones"] {
            assert_eq!(
                fault_of(&without(whole.clone(), name)),
                format!("{name} is absent; expected an array")
            );
            assert_eq!(
                fault_of(&with(whole.clone(), json!({ name: [3] }))),
                format!("{name}[0] is 3; expected an object")
            );
        }
        for (environments, expected) in [
            (
                json!([{"worktrees": []}]),
                "environments[0].name is absent; expected a string",
            ),
            (
                json!([{"name": "alpha", "worktrees": {}}]),
                "environments[0].worktrees is an object; expected an array",
            ),
            (
                json!([{"name": "alpha", "worktrees": [null]}]),
                "environments[0].worktrees[0] is null; expected an object",
            ),
        ] {
            let changed = with(whole.clone(), json!({ "environments": environments }));
            assert_eq!(fault_of(&changed), expected);
        }
        let nested = json!({"error": null, "dirty": false, "unpushed": false});
        for (changes, expected) in [
            (json!({"repo": 1}), "repo is 1; expected a string"),
            (
                json!({"upstream": 1}),
                "upstream is 1; expected a string or null",
            ),
            (
                json!({"tracking_ref_present": 1}),
                "tracking_ref_present is 1; expected a boolean",
            ),
            (
                json!({"nested": null}),
                "nested is null; expected an object",
            ),
            (
                json!({"nested": with(nested.clone(), json!({"error": false}))}),
                "nested.error is false; expected a string or null",
            ),
            (
                json!({"nested": without(nested.clone(), "dirty")}),
                "nested.dirty is absent; expected a boolean",
            ),
            (
                json!({"nested": with(nested.clone(), json!({"unpushed": "no"}))}),
                "nested.unpushed is \"no\"; expected a boolean",
            ),
        ] {
            let changed = document(vec![with(worktree_row(), changes)]);
            assert_eq!(
                fault_of(&changed),
                format!("environments[0].worktrees[0].{expected}")
            );
        }
        let changed = with(whole, json!({"projects": [{"dirty": 0}]}));
        assert_eq!(
            fault_of(&changed),
            "projects[0].repo is absent; expected a string"
        );
    }

    #[test]
    fn the_tracking_ref_is_not_read_without_an_upstream() {
        let env = the_env(json!({"upstream": null, "tracking_ref_present": "unread"}));
        assert_eq!(env.unpushed, Vec::<String>::new());
    }

    #[test]
    fn a_field_the_shape_does_not_name_is_ignored_at_every_level() {
        let nested = json!({"error": null, "dirty": false, "unpushed": false, "extra": 1});
        let mut whole = document(vec![with(
            worktree_row(),
            json!({"extra": 1, "nested": nested}),
        )]);
        whole["extra"] = json!(1);
        whole["environments"][0]["extra"] = json!(1);
        whole["projects"] = json!([with(checkout_row("app"), json!({"extra": 1}))]);
        whole["standalones"] = json!([with(checkout_row("tools"), json!({"extra": 1}))]);
        whole["workspace"] = json!({"root_path": "/ws", "extra": 1});

        assert_eq!(reported_root(&whole), Ok(Some("/ws")));
        let state = read(&whole);
        assert!(!state.dirty());
        assert_eq!(state.unpushed(), Vec::<String>::new());
    }

    #[test]
    fn commits_the_upstream_lacks_are_unpushed_commits() {
        let env = the_env(json!({"tracking_ahead": 1, "ahead": 2}));
        assert_eq!(env.unpushed, ["app (unpushed commits)"]);
    }

    #[test]
    fn commits_the_upstream_lacks_are_named_over_an_unpushed_branch() {
        for changes in [
            json!({"tracking_ahead": 1, "ahead": 2, "tracking_ref_present": false}),
            json!({"tracking_ahead": 1, "ahead": 2, "upstream": null}),
        ] {
            assert_eq!(the_env(changes).unpushed, ["app (unpushed commits)"]);
        }
    }

    #[test]
    fn an_absent_upstream_reads_as_null() {
        let row = without(with(worktree_row(), json!({"ahead": 1})), "upstream");
        let state = read(&document(vec![row]));
        assert_eq!(state.envs[0].unpushed, ["app (unpushed branch)"]);
    }

    #[test]
    fn an_absent_nested_error_reads_as_null() {
        let env = the_env(json!({"nested": {"dirty": false, "unpushed": false}}));
        assert_eq!(env.dirty, Vec::<String>::new());
    }

    #[test]
    fn every_environment_and_worktree_is_read_in_the_order_of_the_document() {
        let row = |repo: &str, changes: Value| {
            with(with(worktree_row(), json!({ "repo": repo })), changes)
        };
        let whole = with(
            document(vec![]),
            json!({"environments": [
                {"name": "beta", "worktrees": [
                    row("web", json!({"dirty": 1, "tracking_ahead": 1})),
                    row("clean", json!({})),
                    row("api", json!({"dirty": 1, "ahead": 1, "upstream": null})),
                ]},
                {"name": "alpha", "worktrees": [row("lib", json!({"tracking_ahead": 1}))]},
            ]}),
        );
        assert_eq!(
            read(&whole).envs,
            [
                nested_env(
                    "beta",
                    &["web", "api"],
                    &["web (unpushed commits)", "api (unpushed branch)"],
                ),
                nested_env("alpha", &[], &["lib (unpushed commits)"]),
            ]
        );
    }

    #[test]
    fn a_fault_names_the_index_of_the_entry_that_holds_it() {
        let whole = with(
            document(vec![]),
            json!({"environments": [
                {"name": "beta", "worktrees": []},
                {"name": "alpha", "worktrees": [worktree_row(), {"repo": 1}]},
            ]}),
        );
        assert_eq!(
            fault_of(&whole),
            "environments[1].worktrees[1].repo is 1; expected a string"
        );
        for field in ["projects", "standalones"] {
            let changed = with(document(vec![]), json!({ field: [checkout_row("app"), 3] }));
            assert_eq!(
                fault_of(&changed),
                format!("{field}[1] is 3; expected an object")
            );
        }
    }

    #[test]
    fn commits_ahead_with_nothing_remote_to_hold_them_are_an_unpushed_branch() {
        for changes in [
            json!({"ahead": 1, "upstream": null}),
            json!({"ahead": 1, "tracking_ref_present": false}),
        ] {
            assert_eq!(the_env(changes).unpushed, ["app (unpushed branch)"]);
        }
    }

    #[test]
    fn a_branch_pushed_and_not_merged_holds_no_unpushed_work() {
        let env = the_env(json!({"ahead": 3}));
        assert_eq!(env.unpushed, Vec::<String>::new());
        assert_eq!(env.dirty, Vec::<String>::new());
    }

    #[test]
    fn a_dirty_worktree_makes_its_repository_dirty() {
        let clean = json!({"error": null, "dirty": false, "unpushed": false});
        for changes in [json!({"dirty": 2}), json!({"dirty": 2, "nested": clean})] {
            assert_eq!(the_env(changes).dirty, ["app"]);
        }
    }

    #[test]
    fn unpushed_work_of_a_nested_workspace_adds_its_reason() {
        let nested = json!({"error": null, "dirty": false, "unpushed": true});
        let env = the_env(json!({"tracking_ahead": 1, "nested": nested}));
        assert_eq!(
            env.unpushed,
            ["app (unpushed commits, unpushed work in its nested workspace)"]
        );
        assert_eq!(env.dirty, Vec::<String>::new());
    }

    #[test]
    fn a_nested_workspace_that_is_dirty_or_unread_makes_its_repository_dirty() {
        for nested in [
            json!({"error": null, "dirty": true, "unpushed": false}),
            json!({"error": "no config", "dirty": false, "unpushed": false}),
        ] {
            let env = the_env(json!({ "nested": nested }));
            assert_eq!(env.dirty, ["app"]);
            assert_eq!(env.unpushed, Vec::<String>::new());
        }
    }

    #[test]
    fn a_checkout_gives_each_reason_in_order_under_its_label() {
        let row = json!({
            "repo": "app", "dirty": 1, "ahead_origin": 1, "local_only_commits": 1, "stashes": 1,
        });
        let changed = with(
            document(vec![]),
            json!({"projects": [row, checkout_row("clean")], "standalones": [row]}),
        );
        let reasons = "uncommitted changes, ahead of origin, local-only commits, stashes";
        assert_eq!(
            read(&changed).checkouts,
            [
                format!("projects/app ({reasons})"),
                format!("standalone app ({reasons})"),
            ]
        );
    }

    #[test]
    fn an_absent_count_of_local_work_is_unknown_and_not_none() {
        let bare = json!({"repo": "app", "dirty": 0, "ahead_origin": 0});
        let stashed = with(bare.clone(), json!({"stashes": 1}));
        let changed = with(document(vec![]), json!({"projects": [bare, stashed]}));
        assert_eq!(
            read(&changed).checkouts,
            [
                "projects/app (local-only commits unknown, stashes unknown)",
                "projects/app (stashes, local-only commits unknown)",
            ]
        );
    }

    #[test]
    fn a_present_standalone_with_no_row_is_of_unknown_state() {
        let changed = with(
            document(vec![]),
            json!({"projects": [checkout_row("gone")], "standalones": [checkout_row("seen")]}),
        );
        let present = ["seen".to_owned(), "gone".to_owned()];
        let state = parse(&changed, &present).expect("a document of schema version 1");
        assert_eq!(state.checkouts, ["standalone gone (state unknown)"]);
        assert_eq!(read(&changed).checkouts, Vec::<String>::new());
    }

    #[test]
    fn the_state_answers_from_its_environments_and_checkouts() {
        let state = NestedState {
            envs: vec![
                nested_env("beta", &[], &["app (unpushed commits)"]),
                nested_env("alpha", &["lib"], &["lib (unpushed branch)"]),
            ],
            checkouts: vec!["projects/app (stashes)".to_owned()],
        };
        assert_eq!(state.env_count(), 2);
        assert!(state.dirty());
        assert_eq!(
            state.unpushed(),
            [
                "beta/app (unpushed commits)",
                "alpha/lib (unpushed branch)",
                "projects/app (stashes)",
            ]
        );

        let clean = NestedState {
            envs: vec![nested_env("alpha", &[], &[])],
            checkouts: vec!["projects/app (uncommitted changes)".to_owned()],
        };
        assert!(!clean.dirty());
    }
}
