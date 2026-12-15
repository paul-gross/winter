//! The `on_env_destroy` hook of `env destroy`, through the public command, with isolated repositories and real
//! hook scripts inside the tree: where and with what it runs, what its failure does to the teardown, and where
//! it does not run.

use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_test_support::{CommitSpec, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const STATE: &str = ".winter/state.toml";
const EXCLUDE: &str = ".git/info/exclude";

/// A workspace that declares the projects `api` and `web` and the standalone `ext`, whose `on_env_destroy` hook
/// runs `body` under `/bin/sh`, with the env index registry `registry` and, for each of `envs`, a worktree of
/// both projects and an exclude block.
fn fixture(envs: &[&str], registry: &str, body: &str) -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    let seed = || CommitSpec {
        message: "seed".into(),
        files: vec![("README".into(), b"fixture\n".to_vec())],
        ..CommitSpec::default()
    };
    let mut builder = WorkspaceBuilder::new(&tree)
        .config(
            "[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n\
             [[project_repository]]\nname = 'web'\nurl = 'https://fixture.invalid/web.git'\n\
             [[standalone_repository]]\nname = 'ext'\n",
        )
        .state(&format!("[env_index]\n{registry}"))
        .root_repository("")
        .remote("api", vec![seed()])
        .remote("web", vec![seed()])
        .project("api")
        .project("web");
    for env in envs {
        builder = builder.env_worktree(env, "api").env_worktree(env, "web");
    }
    builder.build().expect("a workspace");
    let extension = path(&tree, "ext");
    fs::create_dir_all(&extension).expect("an extension directory");
    fs::write(
        extension.join("winter-ext.toml"),
        "[hooks]\non_env_destroy = 'hook'\n",
    )
    .expect("a manifest");
    tree.executable(&extension.join("hook"), &format!("#!/bin/sh\n{body}\n"))
        .expect("an executable hook");
    let blocks: String = envs
        .iter()
        .map(|env| block(env))
        .collect::<Vec<_>>()
        .join("\n");
    fs::create_dir_all(path(&tree, ".git/info")).expect("the info directory");
    fs::write(path(&tree, EXCLUDE), format!("user-line\n\n{blocks}")).expect("the exclude file");
    tree
}

fn block(env: &str) -> String {
    format!("# >>> winter-dir/{env} (managed by winter)\n/{env}/\n# <<< winter-dir/{env}\n")
}

fn path(tree: &TempTree, relative: &str) -> PathBuf {
    tree.workspace_dir().join(relative)
}

fn read(tree: &TempTree, relative: &str) -> String {
    fs::read_to_string(path(tree, relative)).expect("a fixture file")
}

fn destroy(tree: &TempTree, arguments: &[&str]) -> Ended {
    InProcess::in_tree(tree, &[&["env", "destroy", "--json"], arguments].concat()).run()
}

/// The events between the start and the completion of the target `env`, both included.
fn target<'a>(events: &'a [Value], env: &str) -> &'a [Value] {
    let start = events
        .iter()
        .position(|event| *event == json!({"type": "target_started", "target": env}))
        .unwrap_or_else(|| panic!("no target {env}: {events:?}"));
    let length = events[start..]
        .iter()
        .position(|event| event["type"] == "target_completed")
        .expect("a completed target");
    &events[start..=start + length]
}

fn of<'a>(events: &'a [Value], repo: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["repo"] == repo)
        .collect()
}

/// The kind of each event of `repo`: the action of a `repo_action`, the type of any other.
fn kinds(events: &[Value], repo: &str) -> Vec<String> {
    of(events, repo)
        .iter()
        .map(|event| {
            let kind = event.get("action").unwrap_or(&event["type"]);
            kind.as_str().expect("a kind").to_owned()
        })
        .collect()
}

/// The lines the hook wrote, in order.
fn lines(events: &[Value]) -> Vec<String> {
    of(events, "ext")
        .iter()
        .filter(|event| event["type"] == "cmd_output_line")
        .map(|event| event["line"].as_str().expect("a line").to_owned())
        .collect()
}

fn position(events: &[Value], repo: &str, kind: &str) -> usize {
    events
        .iter()
        .position(|event| {
            event["repo"] == repo && event.get("action").unwrap_or(&event["type"]) == kind
        })
        .unwrap_or_else(|| panic!("no {kind} of {repo}: {events:?}"))
}

fn completed(events: &[Value], env: &str, success: bool) {
    assert_eq!(
        events.last(),
        Some(&json!({"type": "target_completed", "target": env, "success": success})),
        "{events:?}"
    );
}

/// The hook ran before any worktree was removed, and each worktree was removed after it.
fn before_the_worktrees(events: &[Value]) {
    let hook = position(events, "ext", "cmd_started");
    for repo in ["api", "web"] {
        assert!(
            hook < position(events, repo, "worktree_removed"),
            "{events:?}"
        );
    }
}

/// The environment `env` is gone: its directory, its exclude block, and its index.
fn torn_down(tree: &TempTree, env: &str) {
    assert!(!path(tree, env).exists(), "{env} kept");
    assert!(
        !read(tree, EXCLUDE).contains(&block(env)),
        "{env} block kept"
    );
    let state: toml::Table = read(tree, STATE).parse().expect("a state file");
    let recorded = state.get("env_index").and_then(|table| table.get(env));
    assert_eq!(recorded, None, "{env} index kept");
}

/// What the hook prints: its working directory, its environment and index, and each declared worktree it finds.
const REPORT: &str = "printf '%s|%s|%s\\n' \"$PWD\" \"$WINTER_ENV\" \"$WINTER_ENV_INDEX\"\n\
                      for repo in api web; do test -e \"$repo/.git\" && echo \"$PWD/$repo\"; done";

#[test]
fn the_hook_runs_in_the_environment_with_its_recorded_index_while_every_worktree_is_there() {
    let tree = fixture(&["feat"], "feat = 17\n", REPORT);

    let events = destroy(&tree, &["feat", "--force"]).events(0, "env destroy feat");

    completed(&events, "feat", true);
    let feat = path(&tree, "feat");
    assert_eq!(
        lines(&events),
        [
            format!("{}|feat|17", feat.display()),
            feat.join("api").display().to_string(),
            feat.join("web").display().to_string(),
        ]
    );
    assert_eq!(
        kinds(&events, "ext"),
        [
            "cmd_started",
            "cmd_output_line",
            "cmd_output_line",
            "cmd_output_line",
            "cmd_completed",
            "hook_ran"
        ]
    );
    assert_eq!(
        of(&events, "ext")[0]["command"],
        "hook on_env_destroy",
        "{events:?}"
    );
    assert_eq!(
        of(&events, "ext").last(),
        Some(&&json!({
            "type": "repo_action", "repo": "ext", "location": feat,
            "action": "hook_ran", "detail": "on_env_destroy",
        }))
    );
    before_the_worktrees(&events);
    torn_down(&tree, "feat");
}

#[test]
fn a_name_the_registry_does_not_record_is_handed_its_alias_position_or_else_its_hash_slot() {
    for (env, source) in [("gamma", "alias"), ("feat", "hash")] {
        let tree = fixture(&[env], "", "echo \"$WINTER_ENV_INDEX\"");
        let suggested = InProcess::in_tree(&tree, &["env", "index", env, "--json"])
            .run()
            .document(env);
        assert_eq!(suggested["source"], "suggested", "{env}: {suggested}");
        if source == "alias" {
            // `gamma` is the third of the default aliases.
            assert_eq!(suggested["index"], 3);
        }

        let events = destroy(&tree, &[env, "--force"]).events(0, env);

        completed(&events, env, true);
        assert_eq!(
            lines(&events),
            [suggested["index"].to_string()],
            "{env}: {source}"
        );
    }
}

#[test]
fn a_failing_hook_fails_the_environment_and_the_teardown_goes_on() {
    let tree = fixture(&["feat"], "feat = 17\n", "echo failing; exit 3");

    let events = destroy(&tree, &["feat", "--force"]).events(1, "a failing hook");

    completed(&events, "feat", false);
    assert_eq!(
        kinds(&events, "ext"),
        [
            "cmd_started",
            "cmd_output_line",
            "cmd_completed",
            "repo_error"
        ]
    );
    assert_eq!(of(&events, "ext")[2]["returncode"], 3);
    assert_eq!(
        of(&events, "ext")[3]["error"],
        "hook on_env_destroy exited with code 3"
    );
    before_the_worktrees(&events);
    torn_down(&tree, "feat");
    assert!(read(&tree, EXCLUDE).starts_with("user-line\n"));
}

#[test]
fn strict_hook_failure_keeps_the_environment_and_reports_earlier_events() {
    let tree = fixture(&["feat"], "feat = 17\n", "echo failing; exit 3");
    let state = read(&tree, STATE);
    let exclude = read(&tree, EXCLUDE);

    let events = destroy(&tree, &["feat", "--force", "--strict"]).events(1, "strict hook");

    completed(&events, "feat", false);
    let hook_error = position(&events, "ext", "repo_error");
    let abort = events
        .iter()
        .position(|event| {
            event["type"] == "repo_error"
                && event["error"]
                    .as_str()
                    .is_some_and(|s| s.contains("on_env_destroy hook") && s.contains("--strict"))
        })
        .expect("strict abort");
    assert!(hook_error < abort, "{events:?}");
    assert!(
        events[..hook_error]
            .iter()
            .any(|event| event.to_string().contains("provision")),
        "{events:?}"
    );
    assert!(path(&tree, "feat/api/.git").exists());
    assert!(path(&tree, "feat/web/.git").exists());
    assert_eq!(read(&tree, STATE), state);
    assert_eq!(read(&tree, EXCLUDE), exclude);
    assert!(
        !events
            .iter()
            .any(|event| event["action"] == "worktree_removed")
    );
}

#[test]
fn strict_hook_failure_stops_only_its_target() {
    let tree = fixture(
        &["alpha", "beta"],
        "alpha = 1\nbeta = 2\n",
        "test \"$WINTER_ENV\" != alpha",
    );

    let events =
        destroy(&tree, &["alpha", "beta", "--force", "--strict"]).events(1, "strict targets");

    completed(target(&events, "alpha"), "alpha", false);
    completed(target(&events, "beta"), "beta", true);
    assert!(path(&tree, "alpha/api/.git").exists());
    assert!(path(&tree, "alpha/web/.git").exists());
    assert!(read(&tree, EXCLUDE).contains(&block("alpha")));
    assert!(read(&tree, STATE).contains("alpha = 1"));
    torn_down(&tree, "beta");
}

#[test]
fn strict_successful_hook_allows_teardown() {
    let tree = fixture(&["feat"], "feat = 17\n", "exit 0");
    let events = destroy(&tree, &["feat", "--force", "--strict"]).events(0, "strict success");
    completed(&events, "feat", true);
    before_the_worktrees(&events);
    torn_down(&tree, "feat");
}

#[test]
fn each_environment_of_a_run_has_its_own_hook_and_index_and_one_failure_keeps_none() {
    let tree = fixture(
        &["alpha", "beta"],
        "alpha = 1\nbeta = 2\n",
        "echo \"$WINTER_ENV|$WINTER_ENV_INDEX\"\ntest \"$WINTER_ENV\" != alpha",
    );

    let events = destroy(&tree, &["alpha", "beta", "--force"]).events(1, "two environments");

    let alpha = target(&events, "alpha");
    completed(alpha, "alpha", false);
    assert_eq!(lines(alpha), ["alpha|1"]);
    assert_eq!(
        kinds(alpha, "ext").last().map(String::as_str),
        Some("repo_error")
    );
    before_the_worktrees(alpha);
    let beta = target(&events, "beta");
    completed(beta, "beta", true);
    assert_eq!(lines(beta), ["beta|2"]);
    assert_eq!(
        kinds(beta, "ext").last().map(String::as_str),
        Some("hook_ran")
    );
    before_the_worktrees(beta);
    torn_down(&tree, "alpha");
    torn_down(&tree, "beta");
}

#[test]
fn a_dry_run_runs_and_lists_no_hook() {
    let tree = fixture(&["feat"], "feat = 17\n", "touch \"$WINTER_EXT_DIR/ran\"");

    for arguments in [
        &["feat", "--dry-run"][..],
        &["feat", "--dry-run", "--force"][..],
    ] {
        let events = destroy(&tree, arguments).events(0, "a dry run");

        completed(&events, "feat", true);
        assert!(of(&events, "ext").is_empty(), "{arguments:?}: {events:?}");
        assert!(
            !events
                .iter()
                .any(|event| event.to_string().contains("on_env_destroy")),
            "{arguments:?}: {events:?}"
        );
        assert!(
            !path(&tree, "ext/ran").exists(),
            "{arguments:?}: the hook ran"
        );
    }
    assert!(path(&tree, "feat/api").is_dir());
}

#[test]
fn a_dirty_environment_refused_without_force_runs_no_hook() {
    let tree = fixture(&["feat"], "feat = 17\n", "touch \"$WINTER_EXT_DIR/ran\"");
    fs::write(path(&tree, "feat/api/untracked"), "work\n").expect("an untracked file");

    let ended = destroy(&tree, &["feat"]);

    assert_eq!(ended.termination.exit_code(), 1, "{}", ended.stderr);
    let events = in_process::parsed(&ended.stdout);
    completed(&events, "feat", false);
    assert!(of(&events, "ext").is_empty(), "{events:?}");
    assert!(!path(&tree, "ext/ran").exists(), "the hook ran");
    assert!(path(&tree, "feat/api/untracked").is_file());
}
