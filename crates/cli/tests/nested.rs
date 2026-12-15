//! Nested workspaces end to end: the built binary drives each workspace, with a `winter` fixture translating
//! the installed CLI's commands at the nested boundary.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use winter_workspace_test_support::{
    CommitSpec, Exit, Observation, TempTree, WorkspaceBuilder, invoke, workspace_git as git,
    workspace_path as path,
};

const BINARY: &str = env!("CARGO_BIN_EXE_winter-workspace");

/// The outer env `alpha` has index 1, so its band starts at 5000, and the one nested project of the outer
/// workspace is given the second half of it.
const OUTER: &str = "base_port = 4000\nports_per_env = 1000\nservice_prefix = 'outer'\n";
/// The child's ports and its env `one`, at index 1: a footprint of 500 in a slice of 500.
const CHILD: &str = "ports_per_env = 100\nenvs_per_workspace = 4\nenv_aliases = ['one']\n";
/// Small ports, a footprint of 50: for a workspace nested in the child, which fills the slice of 50 it is given,
/// and for each of two sibling workspaces.
const SMALL: &str = "ports_per_env = 10\nenvs_per_workspace = 4\nenv_aliases = ['one']\n";
/// What a nested workspace keeps out of its own history: the delegated settings, its state, and its sources.
const IGNORED: &str =
    "/.winter/config.local.toml\n/.winter/config.lock\n/.winter/state.toml\n/projects/\n";

/// The child, from the outer workspace.
const CHILD_ROOT: &str = "alpha/child";
/// The env `one` of the child, from the outer workspace.
const CHILD_ENV: &str = "alpha/child/one";
/// The workspace nested in the env `one` of the child, from the outer workspace.
const INNER_ROOT: &str = "alpha/child/one/inner";

/// A `[[project_repository]]` entry of the project `name`.
fn project(name: &str) -> String {
    format!("[[project_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n")
}

/// An entry of a project that is itself a workspace.
fn nested(name: &str) -> String {
    format!("{}nested = true\n", project(name))
}

/// The one commit of the remote of a workspace with the configuration `config`.
fn workspace_commit(config: &str) -> CommitSpec {
    CommitSpec {
        message: "seed".to_owned(),
        files: vec![
            (".winter/config.toml".to_owned(), config.as_bytes().to_vec()),
            (".gitignore".to_owned(), IGNORED.as_bytes().to_vec()),
        ],
        ..CommitSpec::default()
    }
}

/// An outer workspace with the nested projects `nested_projects`, each a workspace with the configuration given
/// for it, and a remote for each workspace of `deeper` and for each plain project of `plain`.
fn outer(
    nested_projects: &[(&str, String)],
    deeper: &[(&str, String)],
    plain: &[&str],
) -> TempTree {
    outer_holding(nested_projects, deeper, plain, &[])
}

/// [`outer`], with each of `files` committed in each nested project beside its configuration.
fn outer_holding(
    nested_projects: &[(&str, String)],
    deeper: &[(&str, String)],
    plain: &[&str],
    files: &[(&str, &str)],
) -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    let entries: String = nested_projects
        .iter()
        .map(|(name, _)| nested(name))
        .collect();
    let mut builder = WorkspaceBuilder::new(&tree)
        .config(&format!("{OUTER}{entries}"))
        .root_repository("");
    for (name, config) in nested_projects {
        let mut seed = workspace_commit(config);
        seed.files.extend(
            files
                .iter()
                .map(|&(file, text)| (file.to_owned(), text.as_bytes().to_vec())),
        );
        builder = builder.remote(name, vec![seed]).project(name);
    }
    for (name, config) in deeper {
        builder = builder.remote(name, vec![workspace_commit(config)]);
    }
    for name in plain {
        let seed = CommitSpec {
            message: "seed".to_owned(),
            files: vec![("README".to_owned(), b"x\n".to_vec())],
            ..CommitSpec::default()
        };
        builder = builder.remote(name, vec![seed]);
    }
    builder.build().expect("a workspace");
    install_winter(&tree);
    tree
}

/// The outer workspace whose one nested project `child` has the plain project `api`, and `settings` beside its
/// ports.
fn one_level(settings: &str) -> TempTree {
    let child = format!("{CHILD}{}{settings}", project("api"));
    outer(&[("child", child)], &[], &["api"])
}

/// Records the installed CLI's arguments before translating them for the built binary.
fn install_winter(tree: &TempTree) {
    let script = format!(
        "#!/bin/sh\n\
         here=$(pwd -P)\n\
         echo \"start $here $*\" >>'{journal}'\n\
         (\n\
           case $1:$2 in\n\
             ws:status) shift 2; set -- status \"$@\" ;;\n\
             ws:init) shift 2; set -- setup \"$@\" ;;\n\
             ws:destroy) shift 2; set -- env destroy \"$@\" ;;\n\
           esac\n\
           exec '{BINARY}' \"$@\"\n\
         )\n\
         code=$?\n\
         echo \"end $here $* -> $code\" >>'{journal}'\n\
         exit $code\n",
        journal = tree.root().join("calls/winter").display(),
    );
    tree.executable(&tree.root().join("bin/winter"), &script)
        .expect("the built binary as winter");
}

/// What `winter` noted since the last [`forget_runs`], each directory from the outer workspace.
fn runs(tree: &TempTree) -> Vec<String> {
    let root = format!("{}/", tree.workspace_dir().display());
    fs::read_to_string(tree.root().join("calls/winter"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.replace(&root, ""))
        .collect()
}

fn forget_runs(tree: &TempTree) {
    fs::write(tree.root().join("calls/winter"), "").expect("the journal");
}

/// The built binary with `args` in the directory `relative` of the outer workspace, under the pinned
/// environment with `extra` set.
fn winter_with(
    tree: &TempTree,
    relative: &str,
    args: &[&str],
    extra: &[(&str, &str)],
) -> Observation {
    let mut invocation = tree.invocation(Path::new(BINARY));
    invocation.cwd = path(tree, relative);
    invocation.args = args.iter().map(Into::into).collect();
    for (name, value) in extra {
        invocation.env.set(name, value);
    }
    invoke(invocation).expect("an observation")
}

fn winter(tree: &TempTree, relative: &str, args: &[&str]) -> Observation {
    winter_with(tree, relative, args, &[])
}

/// [`winter`] of a run that must exit 0; its stdout.
fn succeed(tree: &TempTree, relative: &str, args: &[&str]) -> String {
    let run = winter(tree, relative, args);
    assert_eq!(run.exit, Exit::Code(0), "{relative} {args:?}: {run:?}");
    String::from_utf8(run.stdout).expect("UTF-8")
}

/// The document a run that exits 0 writes.
fn document(tree: &TempTree, relative: &str, args: &[&str]) -> Value {
    serde_json::from_str(&succeed(tree, relative, args)).expect("a document")
}

/// The events a run wrote, one per line of its stdout, once it has exited with `code`.
fn events_of(run: &Observation, code: i32) -> Vec<Value> {
    assert_eq!(run.exit, Exit::Code(code), "{run:?}");
    String::from_utf8_lossy(&run.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect()
}

/// [`events_of`] a run of `args` in the outer workspace.
fn events(tree: &TempTree, args: &[&str], code: i32) -> Vec<Value> {
    events_of(&winter(tree, "", args), code)
}

/// The error of each `repo_error` event of `repo`.
fn errors<'a>(events: &'a [Value], repo: &str) -> Vec<&'a str> {
    events
        .iter()
        .filter(|event| event["type"] == "repo_error" && event["repo"] == repo)
        .map(|event| event["error"].as_str().expect("an error"))
        .collect()
}

/// Where the first `repo_action` event with `action` is among `events`.
fn position_of(events: &[Value], action: &str) -> usize {
    events
        .iter()
        .position(|event| event["action"] == action)
        .unwrap_or_else(|| panic!("no {action}: {events:?}"))
}

/// The row of the worktree of `repo` in the env `alpha` of the outer `status --json`, which exits `code`.
fn outer_row(tree: &TempTree, repo: &str, code: i32) -> Value {
    let run = winter(tree, "", &["status", "--json"]);
    assert_eq!(run.exit, Exit::Code(code), "{run:?}");
    let status: Value = serde_json::from_slice(&run.stdout).expect("a document");
    status["environments"][0]["worktrees"]
        .as_array()
        .expect("worktrees")
        .iter()
        .find(|row| row["repo"] == repo)
        .unwrap_or_else(|| panic!("no row of {repo}: {status}"))
        .clone()
}

/// The `nested` member of a workspace that was read, is clean, and holds `env_count` envs.
fn read_member(env_count: usize, unpushed: bool) -> Value {
    json!({"env_count": env_count, "dirty": false, "unpushed": unpushed, "error": null})
}

/// A new commit on what `HEAD` of the worktree `relative` is on.
fn commit(tree: &TempTree, relative: &str) {
    git(
        tree,
        relative,
        &["commit", "--quiet", "--allow-empty", "-m", "only here"],
    );
}

/// An uncommitted change to the worktree `relative`, put on the stash.
fn stash(tree: &TempTree, relative: &str) {
    fs::write(path(tree, relative).join("README"), "changed\n").expect("a change");
    git(tree, relative, &["stash", "push", "--quiet"]);
}

/// What of the outer env `alpha` a teardown that keeps it must leave: its directory, the worktree of `child`
/// with its registration, its exclude block, and its index.
fn assert_alpha_kept(tree: &TempTree) {
    assert!(path(tree, CHILD_ROOT).join(".winter/config.toml").is_file());
    let registered = git(tree, "projects/child", &["worktree", "list", "--porcelain"]);
    let worktree = format!("worktree {}", path(tree, CHILD_ROOT).display());
    assert!(registered.contains(&worktree), "{registered}");
    let exclude = fs::read_to_string(path(tree, ".git/info/exclude")).expect("the exclude file");
    assert!(exclude.contains("/alpha/"), "{exclude}");
    let state = fs::read_to_string(path(tree, ".winter/state.toml")).expect("the state");
    assert!(state.contains("alpha = 1"), "{state}");
}

fn assert_alpha_removed(tree: &TempTree) {
    assert!(!path(tree, "alpha").exists());
    let exclude = fs::read_to_string(path(tree, ".git/info/exclude")).expect("the exclude file");
    assert!(!exclude.contains("/alpha/"), "{exclude}");
    let state = fs::read_to_string(path(tree, ".winter/state.toml")).expect("the state");
    assert!(!state.contains("alpha"), "{state}");
}

#[test]
fn init_delegates_to_the_child_which_reports_its_delegated_ports_and_prefix() {
    let tree = one_level("");

    succeed(&tree, "", &["env", "create", "alpha"]);

    let source = path(&tree, CHILD_ROOT).join("projects/api");
    assert!(source.join("README").is_file(), "{}", source.display());
    assert_eq!(
        runs(&tree),
        [
            // The child has no source checkout yet, which its status reports with exit 1.
            "start alpha/child ws status --json",
            "end alpha/child ws status --json -> 1",
            "start alpha/child ws init",
            "end alpha/child ws init -> 0",
        ]
    );

    succeed(&tree, CHILD_ROOT, &["env", "create", "one"]);

    let status = document(&tree, CHILD_ROOT, &["status", "--json"]);
    // The delegated `base_port` is 5500, and `one` is one band of 100 above it.
    assert_eq!(status["environments"][0]["name"], "one", "{status}");
    assert_eq!(status["environments"][0]["port_base"], 5600, "{status}");
    let list = document(&tree, CHILD_ROOT, &["env", "list", "--json"]);
    let workspace = &list[0]["environment"]["workspace"];
    assert_eq!(workspace["service_prefix"], "outer-alpha-child", "{list}");
    assert_eq!(workspace["base_port"], 5500, "{list}");
    for made in [
        ".winter/config.local.toml",
        ".winter/state.toml",
        "projects",
    ] {
        let made = path(&tree, "projects/child").join(made);
        assert!(!made.exists(), "{}", made.display());
    }
}

/// Initializes `alpha` and the child's `one`, leaves work of one kind in the child with `leave`, and asserts
/// that the outer workspace reports it and that `env destroy alpha` refuses, naming it as `named`.
fn assert_unpushed_work_refuses_the_teardown(leave: impl FnOnce(&TempTree), named: &str) {
    let tree = one_level("");
    succeed(&tree, "", &["env", "create", "alpha"]);
    assert_eq!(
        outer_row(&tree, "child", 0)["nested"],
        read_member(0, false)
    );
    succeed(&tree, CHILD_ROOT, &["env", "create", "one"]);
    assert_eq!(
        outer_row(&tree, "child", 0)["nested"],
        read_member(1, false)
    );

    leave(&tree);

    assert_eq!(outer_row(&tree, "child", 0)["nested"], read_member(1, true));
    forget_runs(&tree);
    let events = events(&tree, &["env", "destroy", "alpha", "--json"], 1);
    let refusal = format!(
        "refusing to destroy — unpushed work in nested workspaces: child (nested: {named}). It would be deleted \
         with the worktree; to keep it, commit and push it or move it out of the worktree first, or re-run with \
         --force to delete it."
    );
    assert_eq!(errors(&events, "alpha"), [refusal]);
    assert_eq!(
        runs(&tree),
        [
            "start alpha/child ws status --json",
            "end alpha/child ws status --json -> 0",
        ]
    );
    assert_alpha_kept(&tree);
    assert!(path(&tree, CHILD_ENV).join("api").is_dir());
}

#[test]
fn a_retained_branch_in_the_child_is_unpushed_and_refuses_the_teardown() {
    assert_unpushed_work_refuses_the_teardown(
        |tree| {
            let worktree = "alpha/child/one/api";
            git(tree, worktree, &["switch", "--quiet", "-c", "retained"]);
            commit(tree, worktree);
            git(tree, worktree, &["switch", "--quiet", "one"]);
        },
        "projects/api (local-only commits)",
    );
}

#[test]
fn a_stash_in_the_child_is_unpushed_and_refuses_the_teardown() {
    assert_unpushed_work_refuses_the_teardown(
        |tree| stash(tree, "alpha/child/one/api"),
        "projects/api (stashes)",
    );
}

#[test]
fn a_detached_commit_in_the_child_is_unpushed_and_refuses_the_teardown() {
    assert_unpushed_work_refuses_the_teardown(
        |tree| {
            let worktree = "alpha/child/one/api";
            git(tree, worktree, &["switch", "--quiet", "--detach"]);
            commit(tree, worktree);
        },
        "one/api (unpushed branch)",
    );
}

#[test]
fn two_levels_are_read_through_and_destroyed_innermost_first() {
    let child = format!("{CHILD}{}", nested("inner"));
    let inner = format!("{SMALL}{}", project("app"));
    let tree = outer(&[("child", child)], &[("inner", inner)], &["app"]);
    succeed(&tree, "", &["env", "create", "alpha"]);
    succeed(&tree, CHILD_ROOT, &["env", "create", "one"]);
    succeed(&tree, INNER_ROOT, &["env", "create", "one"]);
    let list = document(&tree, INNER_ROOT, &["env", "list", "--json"]);
    let workspace = &list[0]["environment"]["workspace"];
    assert_eq!(
        workspace["service_prefix"], "outer-alpha-child-one-inner",
        "{list}"
    );
    // The child's `one` starts at 5600, and its nested project has the second half of that band of 100.
    assert_eq!(workspace["base_port"], 5650, "{list}");
    assert_eq!(
        outer_row(&tree, "child", 0)["nested"],
        read_member(1, false)
    );
    forget_runs(&tree);

    stash(&tree, "alpha/child/one/inner/one/app");

    assert_eq!(outer_row(&tree, "child", 0)["nested"], read_member(1, true));
    // The outer read runs the child's, which runs the inner one inside it.
    assert_eq!(
        runs(&tree),
        [
            "start alpha/child ws status --json",
            "start alpha/child/one/inner ws status --json",
            "end alpha/child/one/inner ws status --json -> 0",
            "end alpha/child ws status --json -> 0",
        ]
    );
    forget_runs(&tree);

    let events = events(&tree, &["env", "destroy", "alpha", "--force", "--json"], 0);

    let destroys: Vec<String> = runs(&tree)
        .into_iter()
        .filter(|run| run.contains(" ws destroy "))
        .collect();
    assert_eq!(
        destroys,
        [
            "start alpha/child ws destroy one --force",
            "start alpha/child/one/inner ws destroy one --force",
            "end alpha/child/one/inner ws destroy one --force -> 0",
            "end alpha/child ws destroy one --force -> 0",
        ]
    );
    assert!(
        position_of(&events, "nested_env_destroyed") < position_of(&events, "worktree_removed"),
        "{events:?}"
    );
    assert_alpha_removed(&tree);
}

#[test]
fn a_child_env_that_cannot_be_torn_down_keeps_the_outer_env_until_it_can() {
    let tree = one_level("");
    succeed(&tree, "", &["env", "create", "alpha"]);
    succeed(&tree, CHILD_ROOT, &["env", "create", "one"]);
    let source = "alpha/child/projects/api";
    git(&tree, source, &["worktree", "lock", "../../one/api"]);

    let kept = events(&tree, &["env", "destroy", "alpha", "--force", "--json"], 1);

    assert_eq!(
        errors(&kept, "child"),
        ["nested `winter ws destroy one` exited with code 1"]
    );
    assert_eq!(
        errors(&kept, "alpha"),
        ["aborting destroy — a nested env could not be destroyed; keeping the env."]
    );
    assert_alpha_kept(&tree);
    assert!(path(&tree, CHILD_ENV).join("api/README").is_file());

    git(&tree, source, &["worktree", "unlock", "../../one/api"]);
    let completed = events(&tree, &["env", "destroy", "alpha", "--force", "--json"], 0);

    assert!(
        position_of(&completed, "nested_env_destroyed")
            < position_of(&completed, "worktree_removed"),
        "{completed:?}"
    );
    assert_alpha_removed(&tree);
}

#[test]
fn a_failed_stop_of_the_childs_services_keeps_the_outer_env() {
    let child = format!("{CHILD}{}", project("api"));
    // A declaration the tmux provider refuses, so its stop exits 1 with no tmux program asked.
    let provider = (".winter/config/service-tmux/config.toml", "service = 1\n");
    let tree = outer_holding(&[("child", child)], &[], &["api"], &[provider]);
    succeed(&tree, "", &["env", "create", "alpha"]);
    forget_runs(&tree);

    let events = events(&tree, &["env", "destroy", "alpha", "--force", "--json"], 1);

    let stop = events
        .iter()
        .find(|event| event["type"] == "cmd_completed")
        .unwrap_or_else(|| panic!("no completed command: {events:?}"));
    assert_eq!(stop["repo"], "child", "{stop}");
    assert_eq!(stop["command"], "winter service down workspace", "{stop}");
    let code = stop["returncode"].as_i64().expect("a return code");
    assert_ne!(code, 0, "{stop}");
    assert_eq!(
        errors(&events, "child"),
        [format!(
            "nested `winter service down workspace` exited with code {code}"
        )]
    );
    assert_eq!(
        errors(&events, "alpha"),
        ["aborting destroy — a nested workspace's services could not be stopped; keeping the env."]
    );
    let ended = format!("end alpha/child service down workspace -> {code}");
    assert!(runs(&tree).contains(&ended), "{:?}", runs(&tree));
    assert_alpha_kept(&tree);
}

#[test]
fn a_run_whose_own_root_is_on_the_chain_starts_no_nested_command() {
    let config = |name: &str| format!("{SMALL}{}", project(name));
    let tree = outer(
        &[("child", config("api")), ("sibling", config("web"))],
        &[],
        &["api", "web"],
    );
    succeed(&tree, "", &["env", "create", "alpha"]);
    forget_runs(&tree);
    let root = tree.workspace_dir().display().to_string();
    let chain = [("WINTER_NESTED_CHAIN", root.as_str())];
    let refusal = |name: &str| {
        format!(
            "this winter resolved workspace {root}, which an enclosing nested call already runs in; refusing to \
             run the nested workspace at {root}/alpha/{name} from it"
        )
    };

    let status = winter_with(&tree, "", &["status", "--json"], &chain);
    let init = winter_with(&tree, "", &["env", "create", "alpha", "--json"], &chain);

    assert_eq!(status.exit, Exit::Code(1), "{status:?}");
    let status: Value = serde_json::from_slice(&status.stdout).expect("a document");
    let rows = status["environments"][0]["worktrees"]
        .as_array()
        .expect("worktrees");
    assert_eq!(rows.len(), 2, "{status}");
    let init = events_of(&init, 1);
    for (row, name) in rows.iter().zip(["child", "sibling"]) {
        assert_eq!(row["repo"], name, "{status}");
        let error = row["nested"]["error"].as_str().expect("an error");
        assert!(error.starts_with(&refusal(name)), "{error}");
        let [error] = errors(&init, name)[..] else {
            panic!("one error of {name}: {init:?}");
        };
        assert!(error.starts_with(&refusal(name)), "{error}");
    }
    assert_eq!(runs(&tree), Vec::<String>::new());
}
