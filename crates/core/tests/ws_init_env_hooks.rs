//! The `on_env_init` hook of `env create <env>` and `setup --all`, through the public command, with isolated
//! repositories and real hook scripts inside the tree.
use std::fs;

use serde_json::{Value, json};
use winter_workspace_test_support::{
    Git, TempTree, read_workspace_file as read, rooted_workspace as fixture, workspace_path as path,
};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const STATE: &str = ".winter/state.toml";
const PORTS: &str = "base_port = 4000\nports_per_env = 20\n";

fn project(name: &str) -> String {
    format!(
        "[[project_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n\
         cmd = [\"printf 'setup\\n'\"]\n"
    )
}

fn standalone(name: &str) -> String {
    format!("[[standalone_repository]]\nname = '{name}'\n")
}

/// Declares the hook `on_env_init` of the extension whose source is `source`, running `body` under `/bin/sh`.
fn hook(tree: &TempTree, source: &str, body: &str) {
    manifest(tree, source, "[hooks]\non_env_init = 'hook'\n");
    tree.executable(
        &path(tree, source).join("hook"),
        &format!("#!/bin/sh\n{body}\n"),
    )
    .expect("an executable hook");
}

fn manifest(tree: &TempTree, source: &str, body: &str) {
    let directory = path(tree, source);
    fs::create_dir_all(&directory).expect("an extension directory");
    fs::write(directory.join("winter-ext.toml"), body).expect("a manifest");
}

fn init(tree: &TempTree, name: &str) -> Ended {
    InProcess::in_tree(tree, &["env", "create", name, "--json"]).run()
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

/// The lines `repo` wrote, in order.
fn lines(events: &[Value], repo: &str) -> Vec<String> {
    of(events, repo)
        .iter()
        .filter(|event| event["type"] == "cmd_output_line")
        .map(|event| event["line"].as_str().expect("a line").to_owned())
        .collect()
}

fn position(events: &[Value], repo: &str, last: bool) -> usize {
    let mut found = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event["repo"] == repo)
        .map(|(at, _)| at);
    let at = if last {
        found.next_back()
    } else {
        found.next()
    };
    at.unwrap_or_else(|| panic!("no event of {repo}: {events:?}"))
}

fn completed(events: &[Value], target: &str, success: bool) {
    assert_eq!(
        events.first(),
        Some(&json!({"type": "target_started", "target": target}))
    );
    assert_eq!(
        events.last(),
        Some(&json!({"type": "target_completed", "target": target, "success": success})),
        "{events:?}"
    );
}

fn ran(tree: &TempTree, repo: &str, env: &str) -> Value {
    json!({
        "type": "repo_action", "repo": repo, "location": path(tree, env),
        "action": "hook_ran", "detail": "on_env_init",
    })
}

/// The index the registry records for `env`.
fn index(tree: &TempTree, env: &str) -> i64 {
    let state: toml::Table = read(tree, STATE).parse().expect("a state file");
    state["env_index"][env].as_integer().expect("an index")
}

#[test]
fn a_failing_hook_among_three_fails_the_environment_after_its_worktrees() {
    let config = [
        project("api"),
        standalone("a"),
        standalone("b"),
        standalone("c"),
    ]
    .concat();
    let tree = fixture(&config, &["api"]);
    hook(&tree, "a", "echo a-ok");
    hook(&tree, "b", "echo b-fails; exit 3");
    manifest(&tree, "c", "");

    let rows = init(&tree, "feat").events(1, "env create <env>");

    completed(&rows, "feat", false);
    assert_eq!(
        kinds(&rows, "api"),
        [
            "worktree_created",
            "cmd_started",
            "cmd_output_line",
            "cmd_completed"
        ]
    );
    assert!(position(&rows, "api", true) < position(&rows, "a", false));
    assert_eq!(
        kinds(&rows, "a"),
        [
            "cmd_started",
            "cmd_output_line",
            "cmd_completed",
            "hook_ran"
        ]
    );
    assert_eq!(lines(&rows, "a"), ["a-ok"]);
    assert_eq!(of(&rows, "a")[3], &ran(&tree, "a", "feat"));
    assert!(position(&rows, "a", true) < position(&rows, "b", false));
    assert_eq!(
        kinds(&rows, "b"),
        [
            "cmd_started",
            "cmd_output_line",
            "cmd_completed",
            "repo_error"
        ]
    );
    assert_eq!(of(&rows, "b")[2]["returncode"], 3);
    assert_eq!(
        of(&rows, "b")[3]["error"],
        "hook on_env_init exited with code 3"
    );
    assert!(of(&rows, "c").is_empty(), "{rows:?}");
    assert_eq!(position(&rows, "b", true), rows.len() - 2);
}

#[test]
fn the_hook_runs_in_the_environment_with_its_index_and_every_worktree() {
    let config = [PORTS, &project("api"), &project("web"), &standalone("a")].concat();
    let tree = fixture(&config, &["api", "web"]);
    hook(
        &tree,
        "a",
        "printf '%s|%s|%s|%s\\n' \"$PWD\" \"$WINTER_ENV\" \"$WINTER_ENV_INDEX\" \"$WINTER_PORT_BASE\"\n\
         for repo in api web; do test -e \"$repo/.git\" && echo \"$PWD/$repo\"; done",
    );

    let rows = init(&tree, "feat").events(0, "env create <env>");

    completed(&rows, "feat", true);
    let index = index(&tree, "feat");
    assert_eq!(
        lines(&rows, "a"),
        [
            format!(
                "{}|feat|{index}|{}",
                path(&tree, "feat").display(),
                4000 + index * 20
            ),
            path(&tree, "feat/api").display().to_string(),
            path(&tree, "feat/web").display().to_string(),
        ]
    );
    assert_eq!(of(&rows, "a").last(), Some(&&ran(&tree, "a", "feat")));
}

#[test]
fn a_missing_source_checkout_does_not_prevent_the_hook() {
    let config = [project("api"), project("web"), standalone("a")].concat();
    let tree = fixture(&config, &["web"]);
    hook(&tree, "a", "echo a-ok");

    let rows = init(&tree, "feat").events(1, "env create <env>");

    completed(&rows, "feat", false);
    assert_eq!(
        of(&rows, "api")[0]["error"],
        format!(
            "source checkout missing at {}. Run `winter-workspace setup` first.",
            path(&tree, "projects/api").display()
        )
    );
    assert_eq!(kinds(&rows, "web")[0], "worktree_created");
    assert_eq!(
        kinds(&rows, "a"),
        [
            "cmd_started",
            "cmd_output_line",
            "cmd_completed",
            "hook_ran"
        ]
    );
}

#[test]
fn no_hook_runs_when_the_environment_directory_cannot_be_made() {
    let config = [project("api"), standalone("a")].concat();
    let tree = fixture(&config, &["api"]);
    hook(&tree, "a", "touch \"$WINTER_EXT_DIR/ran\"");
    fs::write(path(&tree, "feat"), "a file\n").expect("a file where the directory goes");

    let rows = init(&tree, "feat").events(1, "env create <env>");

    completed(&rows, "feat", false);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(of(&rows, "a").is_empty());
    assert!(!path(&tree, "a/ran").exists());
}

#[test]
fn every_environment_of_all_runs_its_own_hook_and_a_failure_fails_only_its_own() {
    let config = [
        PORTS,
        &project("api"),
        "[[project_repository]]\nname = 'ext'\nurl = 'https://fixture.invalid/ext.git'\nextension = true\n",
    ]
    .concat();
    let tree = fixture(&config, &["api", "ext"]);
    hook(
        &tree,
        "projects/ext",
        "echo \"$WINTER_ENV $WINTER_ENV_INDEX\"; [ \"$WINTER_ENV\" != alpha ]",
    );
    for env in ["alpha", "beta"] {
        Git::new(&tree)
            .expect("git")
            .add_worktree(
                &path(&tree, "projects/api"),
                &path(&tree, &format!("{env}/api")),
                env,
                "main",
            )
            .expect("a worktree");
    }

    let ended = InProcess::in_tree(&tree, &["setup", "--all", "--json"]).run();

    assert_eq!(ended.termination.exit_code(), 1, "{}", ended.stdout);
    let events: Vec<Value> = ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect();
    let (alpha, beta) = (index(&tree, "alpha"), index(&tree, "beta"));
    assert_ne!(alpha, beta);
    assert_eq!(
        lines(&events, "ext"),
        [format!("alpha {alpha}"), format!("beta {beta}")]
    );
    let outcome = |target: &str| {
        events
            .iter()
            .find(|event| event["type"] == "target_completed" && event["target"] == target)
            .and_then(|event| event["success"].as_bool())
    };
    assert_eq!(outcome("alpha"), Some(false), "{events:?}");
    assert_eq!(outcome("beta"), Some(true), "{events:?}");
    let ext = of(&events, "ext");
    let errors: Vec<_> = ext
        .iter()
        .filter(|event| event["type"] == "repo_error")
        .collect();
    assert_eq!(errors.len(), 1, "{ext:?}");
    assert!(ext.contains(&&ran(&tree, "ext", "beta")), "{ext:?}");
}

#[test]
fn a_repeat_runs_the_hook_again() {
    let config = [project("api"), standalone("a")].concat();
    let tree = fixture(&config, &["api"]);
    hook(&tree, "a", "echo run >> \"$WINTER_EXT_DIR/runs\"");

    for _ in 0..2 {
        let rows = init(&tree, "feat").events(0, "env create <env>");
        completed(&rows, "feat", true);
        assert_eq!(of(&rows, "a").last(), Some(&&ran(&tree, "a", "feat")));
    }
    assert_eq!(read(&tree, "a/runs"), "run\nrun\n");
}

#[test]
fn all_runs_the_workspace_hook_once_and_then_each_environments_own() {
    let config = [
        PORTS,
        &project("api"),
        "[[project_repository]]\nname = 'ext'\nurl = 'https://fixture.invalid/ext.git'\nextension = true\n",
    ]
    .concat();
    let tree = fixture(&config, &["api", "ext"]);
    hook(
        &tree,
        "projects/ext",
        "echo \"env $WINTER_ENV $WINTER_ENV_INDEX\"",
    );
    manifest(
        &tree,
        "projects/ext",
        "[hooks]\non_workspace_reconcile = 'workspace-hook'\non_env_init = 'hook'\n",
    );
    tree.executable(
        &path(&tree, "projects/ext/workspace-hook"),
        "#!/bin/sh\necho workspace\n",
    )
    .expect("an executable hook");
    for env in ["alpha", "beta"] {
        Git::new(&tree)
            .expect("git")
            .add_worktree(
                &path(&tree, "projects/api"),
                &path(&tree, &format!("{env}/api")),
                env,
                "main",
            )
            .expect("a worktree");
    }

    let ended = InProcess::in_tree(&tree, &["setup", "--all", "--json"]).run();

    assert_eq!(ended.termination.exit_code(), 0, "{}", ended.stdout);
    let events: Vec<Value> = ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect();
    let (alpha, beta) = (index(&tree, "alpha"), index(&tree, "beta"));
    assert_eq!(
        lines(&events, "ext"),
        [
            "workspace".to_owned(),
            format!("env alpha {alpha}"),
            format!("env beta {beta}"),
        ]
    );
    let alpha_started = events
        .iter()
        .position(|event| event["type"] == "target_started" && event["target"] == "alpha")
        .expect("alpha's target");
    let workspace_line = events
        .iter()
        .position(|event| event["line"] == "workspace")
        .expect("the workspace hook's line");
    assert!(workspace_line < alpha_started, "{events:?}");
    let ran: Vec<_> = of(&events, "ext")
        .into_iter()
        .filter(|event| event["action"] == "hook_ran")
        .map(|event| event["detail"].as_str().expect("a phase"))
        .collect();
    assert_eq!(
        ran,
        ["on_workspace_reconcile", "on_env_init", "on_env_init"]
    );
}
