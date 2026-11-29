//! The nested step of `ws init <env>` and `ws init --all`, with real git, a nested project that is cloned from
//! a fixture remote, and a stand-in `winter` in the `bin/` of the isolated tree.

use std::fs;
use std::path::PathBuf;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use winter_workspace_core::{
    Action, EnvWorktree, InitEvent, Nesting, NoTrace, OsFiles, OsPrograms, PinPorts, ProcessEnv,
    WriteFiles, load_workspace, reconcile_worktree, upsert_local_keys,
};
use winter_workspace_test_support::{
    CommitSpec, TempTree, WorkspaceBuilder, read_workspace_file as read, workspace_path as path,
};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::InProcess;

#[path = "support/programs.rs"]
mod programs;

const CHILD_CONFIG: &str = "ports_per_env = 2\nenvs_per_workspace = 1\n";
const PARENT_GIT: &str = "[git.user]\nname = 'Ada'\nemail = 'ada@example.invalid'\n";
const PARENT: &str = "base_port = 4000\nports_per_env = 20\nservice_prefix = 'probe'\n";
const OVERLAY: &str = "alpha/child/.winter/config.local.toml";

/// A `[[project_repository]]` entry of the project `name` with the keys `keys`.
fn project(name: &str, keys: &str) -> String {
    format!(
        "[[project_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n{keys}"
    )
}

fn nested(name: &str) -> String {
    project(name, "nested = true\n")
}

/// A workspace of the settings `settings` and the entries `entries`, whose local configuration is `local`, with
/// a source checkout of each of `sources`. Each holds `child_config` as its committed workspace configuration.
fn fixture(
    settings: &str,
    entries: &str,
    local: &str,
    sources: &[&str],
    child_config: &str,
) -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree)
        .config(&format!("{settings}{entries}"))
        .local_config(local)
        .root_repository("");
    for name in sources {
        let seed = CommitSpec {
            message: "seed".to_owned(),
            files: vec![(
                ".winter/config.toml".to_owned(),
                child_config.as_bytes().to_vec(),
            )],
            ..CommitSpec::default()
        };
        builder = builder.remote(name, vec![seed]).project(name);
    }
    builder.build().expect("a workspace");
    stand_in_winter(&tree);
    tree
}

/// The workspace of one nested project `child` that every simple case starts from.
fn one_child() -> TempTree {
    fixture(
        PARENT,
        &nested("child"),
        PARENT_GIT,
        &["child"],
        CHILD_CONFIG,
    )
}

/// A `winter` that notes each start, answers a status read with the root it runs in, or the one in the file
/// `reported`, and ends a `ws init` with the code in the file `ending`.
fn stand_in_winter(tree: &TempTree) {
    let root = tree.root().display();
    let script = format!(
        "#!/bin/sh\n\
         printf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >>'{root}/calls/winter'\n\
         if [ \"$*\" = 'ws status --json' ]; then\n\
         reported=$(cat '{root}/reported' 2>/dev/null || pwd -P)\n\
         printf '{{\"schema_version\":1,\"workspace\":{{\"root_path\":\"%s\"}},\"environments\":[],\
         \"projects\":[],\"standalones\":[]}}\\n' \"$reported\"\n\
         : >'{root}/verified'\n\
         exit 0\n\
         fi\n\
         echo child-init\n\
         exit \"$(cat '{root}/ending' 2>/dev/null || echo 0)\"\n"
    );
    tree.executable(&tree.root().join("bin/winter"), &script)
        .expect("a stand-in winter");
}

/// Each start of the stand-in, as `<directory>|<arguments>`.
fn calls(tree: &TempTree) -> Vec<String> {
    fs::read_to_string(tree.root().join("calls/winter"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn call(tree: &TempTree, relative: &str, args: &str) -> String {
    format!("{}|{args}", path(tree, relative).display())
}

fn init(tree: &TempTree, target: &str, exit: u8) -> Vec<Value> {
    InProcess::in_tree(tree, &["ws", "init", target, "--json"])
        .run()
        .events(exit, "ws init")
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

fn error<'a>(events: &'a [Value], repo: &str) -> &'a str {
    of(events, repo)
        .into_iter()
        .find(|event| event["type"] == "repo_error")
        .and_then(|event| event["error"].as_str())
        .unwrap_or_else(|| panic!("no error of {repo}: {events:?}"))
}

/// The error of `repo` without the line that names the directory, once that is the child of `alpha`, and with
/// the step it failed at.
fn message(tree: &TempTree, events: &[Value], repo: &str) -> String {
    let cwd = format!(
        "\n  cwd: {}",
        path(tree, &format!("alpha/{repo}")).display()
    );
    let text = error(events, repo);
    assert!(text.contains(&cwd), "{text}");
    text.replace(&cwd, "")
}

fn detail<'a>(events: &'a [Value], repo: &str, action: &str) -> &'a str {
    of(events, repo)
        .into_iter()
        .find(|event| event["action"] == action)
        .and_then(|event| event["detail"].as_str())
        .unwrap_or_else(|| panic!("no {action} of {repo}: {events:?}"))
}

fn overlay(tree: &TempTree, relative: &str) -> toml::Table {
    read(tree, relative).parse().expect("an overlay")
}

fn table(text: &str) -> toml::Table {
    text.parse().expect("a table")
}

/// Creates the worktree of `child` in `alpha` with no nested step, by way of a `cmd` of the project that fails,
/// and then puts `content` in its overlay.
fn with_overlay(tree: &TempTree, content: &str) {
    let config = read(tree, ".winter/config.toml");
    fs::write(
        path(tree, ".winter/config.toml"),
        format!("{config}cmd = ['false']\n"),
    )
    .expect("a configuration");
    init(tree, "alpha", 1);
    fs::write(path(tree, ".winter/config.toml"), config).expect("a configuration");
    fs::write(path(tree, OVERLAY), content).expect("an overlay");
}

#[test]
fn a_nested_project_is_delegated_to_and_then_reconciled() {
    let tree = one_child();

    let events = init(&tree, "alpha", 0);

    assert_eq!(
        kinds(&events, "child"),
        [
            "worktree_created",
            "nested_overlay_written",
            "cmd_started",
            "cmd_output_line",
            "cmd_completed"
        ]
    );
    assert_eq!(
        detail(&events, "child", "nested_overlay_written"),
        "base_port = 4030, service_prefix = \"probe-alpha-child\"; inherited git"
    );
    let rows = of(&events, "child");
    assert_eq!(rows[1]["location"], json!(path(&tree, "alpha/child")));
    assert_eq!(rows[2]["command"], "winter ws init");
    assert_eq!(rows[3]["line"], "child-init");
    assert_eq!(rows[4]["returncode"], 0);
    let mut expected = table(PARENT_GIT);
    expected.insert("base_port".into(), 4030.into());
    expected.insert("service_prefix".into(), "probe-alpha-child".into());
    assert_eq!(overlay(&tree, OVERLAY), expected);
    assert_eq!(
        calls(&tree),
        [
            call(&tree, "alpha/child", "ws status --json"),
            call(&tree, "alpha/child", "ws init"),
        ]
    );
}

#[test]
fn a_repeat_reports_no_write_and_reconciles_the_child_again() {
    let tree = one_child();
    init(&tree, "alpha", 0);

    let ended = InProcess::in_tree(&tree, &["ws", "init", "alpha"]).run();

    ended.assert_success("ws init <env>");
    assert!(
        !ended.stdout.contains("config.local.toml updated"),
        "{}",
        ended.stdout
    );
    assert!(
        ended
            .stdout
            .contains("[child] $ winter ws init\n[child] child-init\n"),
        "{}",
        ended.stdout
    );
}

#[test]
fn every_environment_of_all_takes_the_step() {
    let tree = one_child();
    init(&tree, "alpha", 0);
    init(&tree, "beta", 0);
    for env in ["alpha", "beta"] {
        fs::remove_file(path(
            &tree,
            &format!("{env}/child/.winter/config.local.toml"),
        ))
        .expect("an overlay");
    }
    fs::remove_file(tree.root().join("calls/winter")).expect("the calls");

    let ended = InProcess::in_tree(&tree, &["ws", "init", "--all", "--json"]).run();

    let events = ended.events(0, "ws init --all");
    let written: Vec<&str> = events
        .iter()
        .filter(|event| event["action"] == "nested_overlay_written")
        .map(|event| event["detail"].as_str().expect("a detail"))
        .collect();
    assert_eq!(written.len(), 2, "{events:?}");
    for env in ["alpha", "beta"] {
        let held = overlay(&tree, &format!("{env}/child/.winter/config.local.toml"));
        assert_eq!(
            held["service_prefix"].as_str(),
            Some(format!("probe-{env}-child").as_str())
        );
        assert!(
            calls(&tree).contains(&call(&tree, &format!("{env}/child"), "ws init")),
            "{env}"
        );
    }
}

#[test]
fn two_nested_projects_get_slices_apart_from_each_other_and_from_the_parents() {
    let tree = fixture(
        PARENT,
        &[nested("one"), nested("two")].concat(),
        "",
        &["one", "two"],
        CHILD_CONFIG,
    );

    init(&tree, "alpha", 0);

    let held = |name: &str| overlay(&tree, &format!("alpha/{name}/.winter/config.local.toml"));
    // The band of index 1 starts at 4020, and a third of its 20 ports is 6.
    assert_eq!(held("one")["base_port"].as_integer(), Some(4026));
    assert_eq!(held("two")["base_port"].as_integer(), Some(4032));
    assert_eq!(
        held("one")["service_prefix"].as_str(),
        Some("probe-alpha-one")
    );
    assert_eq!(
        held("two")["service_prefix"].as_str(),
        Some("probe-alpha-two")
    );
}

#[test]
fn a_footprint_above_the_slice_is_refused_before_anything_is_written() {
    let tree = fixture(
        PARENT,
        &nested("child"),
        "",
        &["child"],
        "ports_per_env = 2\nenvs_per_workspace = 10\n",
    );

    let events = init(&tree, "alpha", 1);

    assert_eq!(
        message(&tree, &events, "child"),
        "nested workspace 'child' needs 22 ports for env 'alpha' ((envs_per_workspace + 1) x ports_per_env of 2), \
         but its slice of the outer env band holds only 10 (outer ports_per_env of 20 split into 2 equal slices, \
         the first for the parent's own services). Raise the outer `ports_per_env` to at least 44, or set \
         `envs = 3` or fewer on its [[project_repository]] entry. (failed at nested)"
    );
    assert!(!path(&tree, OVERLAY).exists());
    assert_eq!(
        calls(&tree),
        [call(&tree, "alpha/child", "ws status --json")]
    );
}

#[test]
fn what_the_overlay_holds_counts_towards_the_footprint() {
    let tree = one_child();
    with_overlay(&tree, "ports_per_env = 50\n");

    let events = init(&tree, "alpha", 1);

    let text = error(&events, "child");
    assert!(
        text.starts_with("nested workspace 'child' needs 100 ports for env 'alpha'"),
        "{text}"
    );
    assert!(
        text.contains("or lower the nested workspace's `ports_per_env`."),
        "{text}"
    );
    assert_eq!(read(&tree, OVERLAY), "ports_per_env = 50\n");
    assert_eq!(
        calls(&tree),
        [call(&tree, "alpha/child", "ws status --json")]
    );
}

#[test]
fn a_slice_of_no_ports_refuses_the_child() {
    let tree = fixture(
        "ports_per_env = 1\n",
        &nested("child"),
        "",
        &["child"],
        CHILD_CONFIG,
    );

    let events = init(&tree, "alpha", 1);

    let text = error(&events, "child");
    assert!(
        text.contains("its slice of the outer env band holds only 0 "),
        "{text}"
    );
    assert!(!path(&tree, OVERLAY).exists());
    assert_eq!(
        calls(&tree),
        [call(&tree, "alpha/child", "ws status --json")]
    );
}

#[test]
fn an_overlay_that_is_not_toml_is_refused_and_left_as_it_is() {
    let tree = one_child();
    with_overlay(&tree, "base_port = \n");

    let events = init(&tree, "alpha", 1);

    let text = error(&events, "child");
    let named = format!(
        "nested workspace config {} cannot be loaded: ",
        path(&tree, OVERLAY).display()
    );
    assert!(text.starts_with(&named), "{text}");
    assert_eq!(read(&tree, OVERLAY), "base_port = \n");
    assert_eq!(
        calls(&tree),
        [call(&tree, "alpha/child", "ws status --json")]
    );
}

#[test]
fn a_value_outside_the_range_of_integers_is_refused_before_anything_is_written() {
    for (settings, child_config, cause) in [
        (
            "base_port = 9223372036854775807\n",
            CHILD_CONFIG,
            "nested slice base exceeds the integer range",
        ),
        (
            PARENT,
            "envs_per_workspace = 9223372036854775807\n",
            "nested footprint exceeds the integer range",
        ),
    ] {
        let tree = fixture(settings, &nested("child"), "", &["child"], child_config);

        let events = init(&tree, "alpha", 1);

        assert_eq!(
            message(&tree, &events, "child"),
            format!(
                "nested workspace 'child' cannot be delegated to for env 'alpha': {cause} (failed at nested)"
            )
        );
        assert!(!path(&tree, OVERLAY).exists(), "{cause}");
        assert!(
            !calls(&tree).contains(&call(&tree, "alpha/child", "ws init")),
            "{cause}"
        );
    }
}

#[test]
fn a_child_that_resolves_another_root_is_not_written_to_or_run() {
    let tree = one_child();
    fs::write(tree.root().join("reported"), "/").expect("the reported root");

    let events = init(&tree, "alpha", 1);

    let text = error(&events, "child");
    assert!(
        text.contains("resolved workspace /, not the nested workspace"),
        "{text}"
    );
    assert!(!path(&tree, OVERLAY).exists());
    assert_eq!(
        calls(&tree),
        [call(&tree, "alpha/child", "ws status --json")]
    );
}

#[test]
fn a_slice_that_moves_is_reported_before_the_overlay_changes() {
    let tree = fixture(
        PARENT,
        &nested("child"),
        "",
        &["child", "ahead"],
        CHILD_CONFIG,
    );
    init(&tree, "alpha", 0);
    let before = read(&tree, OVERLAY);
    fs::write(
        path(&tree, ".winter/config.toml"),
        format!("{PARENT}{}{}", nested("ahead"), nested("child")),
    )
    .expect("a configuration");

    let workspace = load_workspace(&OsFiles, &tree.workspace_dir()).expect("a configuration");
    let env = ProcessEnv::from_vars(
        tree.env()
            .variables()
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let programs: OsPrograms = programs::pinned(&tree);
    let ports = PinPorts {
        files: &OsFiles,
        writer: &OsFiles,
        programs: &programs,
        tracer: &NoTrace,
    };
    let nesting = Nesting::new(&ports, &env, &workspace.root);
    let worktree = EnvWorktree {
        project: &workspace.config.project_repositories[1],
        source: path(&tree, "projects/child"),
        location: path(&tree, "alpha/child"),
        env: "alpha",
        inferred: None,
    };
    let overlay_path: PathBuf = path(&tree, OVERLAY);
    let mut moves = Vec::new();
    let succeeded = reconcile_worktree(
        &ports,
        &env,
        &workspace,
        &worktree,
        &nesting,
        &mut |event| {
            if let InitEvent::RepoAction {
                action: Action::NestedAllocationMoved,
                detail,
                ..
            } = event
            {
                let held = fs::read_to_string(&overlay_path).expect("an overlay");
                moves.push((detail, held));
            }
        },
    );

    assert!(succeeded);
    assert_eq!(moves, [("base_port 4030 -> 4032".to_owned(), before)]);
    assert_eq!(
        overlay(&tree, OVERLAY)["base_port"].as_integer(),
        Some(4032)
    );
}

#[test]
fn the_childs_own_keys_and_comments_and_what_was_inherited_before_are_kept() {
    let tree = fixture(
        PARENT,
        &project("child", "nested = true\ninherit_local = ['custom']\n"),
        "custom = 'parents'\n",
        &["child"],
        CHILD_CONFIG,
    );
    with_overlay(&tree, "# mine\nown = 1 # stays\n");

    init(&tree, "alpha", 0);

    let first = read(&tree, OVERLAY);
    assert!(first.starts_with("# mine\nown = 1 # stays\n"), "{first}");
    assert_eq!(overlay(&tree, OVERLAY)["custom"].as_str(), Some("parents"));

    for inherit in ["['other']", "[]"] {
        fs::write(
            path(&tree, ".winter/config.toml"),
            format!(
                "{PARENT}{}",
                project(
                    "child",
                    &format!("nested = true\ninherit_local = {inherit}\n")
                )
            ),
        )
        .expect("a configuration");

        init(&tree, "alpha", 0);

        assert_eq!(read(&tree, OVERLAY), first, "{inherit}");
    }
}

#[test]
fn an_empty_inherit_local_copies_nothing() {
    let tree = fixture(
        PARENT,
        &project("child", "nested = true\ninherit_local = []\n"),
        PARENT_GIT,
        &["child"],
        CHILD_CONFIG,
    );

    let events = init(&tree, "alpha", 0);

    assert_eq!(
        detail(&events, "child", "nested_overlay_written"),
        "base_port = 4030, service_prefix = \"probe-alpha-child\""
    );
    assert!(!overlay(&tree, OVERLAY).contains_key("git"));
}

#[test]
fn a_delegated_value_replaces_an_inherited_one_of_the_same_name() {
    let tree = fixture(
        PARENT,
        &project(
            "child",
            "nested = true\ninherit_local = ['base_port', 'service_prefix']\n",
        ),
        "base_port = 5000\nservice_prefix = 'mine'\n",
        &["child"],
        CHILD_CONFIG,
    );

    init(&tree, "alpha", 0);

    assert_eq!(
        overlay(&tree, OVERLAY),
        table("base_port = 5030\nservice_prefix = 'mine-alpha-child'\n")
    );
}

#[test]
fn a_capacity_of_environments_is_delegated_with_its_buffer_slot() {
    let tree = fixture(
        PARENT,
        &project("child", "nested = true\nenvs = 2\n"),
        "",
        &["child"],
        CHILD_CONFIG,
    );

    let events = init(&tree, "alpha", 0);

    assert_eq!(
        detail(&events, "child", "nested_overlay_written"),
        "base_port = 4030, service_prefix = \"probe-alpha-child\", env_aliases = [], envs_per_workspace = 3"
    );
}

#[test]
fn the_slice_is_of_the_band_of_the_recorded_index() {
    // The name is no alias, so a recorded index stands, whatever its hash would suggest.
    let tree = one_child();
    fs::write(
        path(&tree, ".winter/state.toml"),
        "[env_index]\nwork = 40\n",
    )
    .expect("a state file");

    init(&tree, "work", 0);

    // 4000 + 40 * 20, and the second half of that band.
    let held = overlay(&tree, "work/child/.winter/config.local.toml");
    assert_eq!(held["base_port"].as_integer(), Some(4810));
}

#[test]
fn a_child_init_that_fails_fails_its_repository_and_the_others_go_on() {
    let tree = fixture(
        PARENT,
        &[
            nested("child"),
            project("web", "cmd = ['echo web-setup']\n"),
        ]
        .concat(),
        "",
        &["child", "web"],
        CHILD_CONFIG,
    );
    fs::write(tree.root().join("ending"), "1").expect("the ending");

    let events = init(&tree, "alpha", 1);

    assert_eq!(
        message(&tree, &events, "child"),
        "nested `winter ws init` exited with code 1 (failed at nested)"
    );
    assert_eq!(
        kinds(&events, "web"),
        [
            "worktree_created",
            "cmd_started",
            "cmd_output_line",
            "cmd_completed"
        ]
    );
}

#[test]
fn a_failing_command_of_the_nested_project_starts_no_winter() {
    let tree = fixture(
        PARENT,
        &project("child", "nested = true\ncmd = ['false']\n"),
        "",
        &["child"],
        CHILD_CONFIG,
    );

    init(&tree, "alpha", 1);

    assert_eq!(calls(&tree), Vec::<String>::new());
    assert!(!path(&tree, OVERLAY).exists());
}

#[test]
fn bare_init_starts_no_winter_and_loads_the_nested_project_as_no_extension() {
    let tree = one_child();

    InProcess::in_tree(&tree, &["ws", "init", "--json"])
        .run()
        .events(0, "ws init");

    assert_eq!(calls(&tree), Vec::<String>::new());
    let workspace = load_workspace(&OsFiles, &tree.workspace_dir()).expect("a configuration");
    assert!(!workspace.config.project_repositories[0].common.extension);
}

#[test]
fn writers_beside_the_step_lose_nothing_and_neither_does_the_step() {
    let tree = one_child();
    let file = path(&tree, OVERLAY);
    let marker = tree.root().join("verified");
    let start = Barrier::new(8);

    thread::scope(|scope| {
        for writer in 0..8 {
            let (file, marker, start) = (&file, &marker, &start);
            scope.spawn(move || {
                // The status read has been answered, so the child exists and the step is about to write.
                let deadline = Instant::now() + Duration::from_secs(60);
                while !marker.exists() {
                    assert!(Instant::now() < deadline, "the child was never verified");
                    thread::sleep(Duration::from_millis(1));
                }
                start.wait();
                let values = [(format!("writer{writer}"), toml::Value::Integer(writer))];
                OsFiles
                    .update(file, &mut |current| {
                        let text = std::str::from_utf8(current.unwrap_or_default()).expect("text");
                        upsert_local_keys(text, &values)
                            .expect("a document")
                            .map(String::into_bytes)
                    })
                    .expect("an update");
            });
        }
        init(&tree, "alpha", 0);
    });

    let held = overlay(&tree, OVERLAY);
    for writer in 0..8 {
        assert_eq!(
            held[&format!("writer{writer}")].as_integer(),
            Some(writer),
            "{held}"
        );
    }
    assert_eq!(held["base_port"].as_integer(), Some(4030));
    assert_eq!(held["service_prefix"].as_str(), Some("probe-alpha-child"));
}
