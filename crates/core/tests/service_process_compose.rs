//! The built-in process-compose provider through the `service` commands, against a stand-in `process-compose` of
//! the tree: what each command exits with, prints, leaves on disk, and has the supervisor called with. No test
//! starts process-compose or signals a process; the scan for the daemon's session after a launch finds none.

use std::fs;
use std::path::{Path, PathBuf};

use winter_workspace_core::Termination;
use winter_workspace_test_support::{PinnedEnv, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const WORKSPACE: &str = "base_port = 4000\nports_per_env = 20\nservice_prefix = 'winter'\n";
const STATE: &str = "[env_index]\nalpha = 1\n";
const CONFIG: &str = ".winter/config/service-process-compose/config.toml";

/// `api` of every environment, and nothing of the workspace.
const SERVICES: &str = "[[service]]\nname = 'api'\ncmd = 'run-api'\nscope = 'project'\n";

/// `db` of the workspace, and `api` of every environment.
const BOTH_SCOPES: &str = "\
[[service]]\nname = 'db'\ncmd = 'run-db'\nscope = 'workspace'\n\n\
[[service]]\nname = 'api'\ncmd = 'run-api'\nscope = 'project'\n";

/// The stand-in `process-compose`, of shell builtins alone. Each call takes the next free number under `calls/`
/// by creating that file with no clobbering, which only one of several calls at once can, and records its
/// arguments there, each ended by a NUL. `up` leaves a file at the path after its `-u`; a `process list` call
/// prints `list.json` of the tree, or no process when there is none; `version` prints a version the provider
/// drives.
const STUB: &str = r#"#!/bin/sh
tree='@TREE@'
n=1
set -C
while ! true 2>/dev/null >"$tree/calls/$n"; do n=$((n + 1)); done
set +C
for word in "$@"; do printf '%s\0' "$word"; done >>"$tree/calls/$n"
[ "$1" = -U ] && shift 3
case $1 in
    version) printf 'Version: v1.122.0\n' ;;
    up)
        while [ $# -gt 0 ]; do
            [ "$1" = -u ] && : >"$2"
            shift
        done
        ;;
    process)
        if [ "$2" = list ]; then
            if [ -f "$tree/list.json" ]; then
                while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done <"$tree/list.json"
            else
                printf '[]\n'
            fi
        fi
        ;;
esac
exit 0
"#;

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    env: PinnedEnv,
}

/// A workspace with the environment `alpha`, `config` as its process-compose configuration when given, and the
/// stand-in on a `PATH` of the tree's `bin/` alone.
fn fixture(config: Option<&str>) -> Fixture {
    let tree = TempTree::new().expect("a tree");
    let script = STUB.replace("@TREE@", &tree.root().display().to_string());
    tree.executable(&tree.root().join("bin/process-compose"), &script)
        .expect("a stand-in");
    let runtime = tree.root().join("run");
    fs::create_dir(&runtime).expect("the runtime directory");
    let mut builder = WorkspaceBuilder::new(&tree).config(WORKSPACE).state(STATE);
    if let Some(config) = config {
        builder = builder.file(CONFIG, config.as_bytes());
    }
    let root = builder.build().expect("a workspace").root;
    let root = fs::canonicalize(root).expect("a canonical root");
    fs::create_dir(root.join("alpha")).expect("the environment");
    let mut env = tree.env();
    env.set("PATH", tree.root().join("bin").to_str().expect("UTF-8"));
    env.set("XDG_RUNTIME_DIR", runtime.to_str().expect("UTF-8"));
    Fixture { tree, root, env }
}

impl Fixture {
    fn run(&self, args: &[&str]) -> Ended {
        InProcess::new(args).cwd(&self.root).pinned(&self.env).run()
    }

    /// Has a `process list` call answer `processes`.
    fn list(&self, processes: &serde_json::Value) {
        fs::write(self.tree.root().join("list.json"), processes.to_string()).expect("the list");
    }

    /// The arguments of the calls the stand-in recorded since the last reading, in the order they took their
    /// numbers.
    fn calls(&self) -> Vec<Vec<String>> {
        let calls = self.tree.root().join("calls");
        let mut numbers: Vec<u32> = fs::read_dir(&calls)
            .expect("the calls")
            .map(|entry| {
                let name = entry.expect("a call").file_name();
                name.to_str().expect("a number").parse().expect("a number")
            })
            .collect();
        numbers.sort_unstable();
        numbers
            .into_iter()
            .map(|number| {
                let call = calls.join(number.to_string());
                let text = fs::read_to_string(&call).expect("a record");
                fs::remove_file(&call).expect("a call read");
                let mut words: Vec<String> = text.split('\0').map(str::to_owned).collect();
                assert_eq!(words.pop().as_deref(), Some(""), "call {number} is whole");
                words
            })
            .collect()
    }

    /// Runs `service up alpha/api` over no instance, and answers the socket the daemon was launched at.
    fn launched(&self) -> PathBuf {
        let ended = self.run(&["service", "up", "alpha/api"]);
        assert_exit(&ended, 0);
        let calls = self.calls();
        let launch = calls.iter().find(|call| call[0] == "up").expect("a launch");
        let at = launch.iter().position(|word| word == "-u").expect("-u");
        assert_no_session_recorded(&self.root);
        PathBuf::from(&launch[at + 1])
    }
}

/// The scan after a launch recorded no session: with no `state.json`, no later `down` probes or signals a process.
#[track_caller]
fn assert_no_session_recorded(root: &Path) {
    let state = state_dir(root).join("state.json");
    assert!(!state.exists(), "{}", state.display());
}

/// The supervisor subcommand of a call: its words after the `-U -u <socket>` of a call to a daemon.
fn command(call: &[String]) -> Vec<&str> {
    let words = if call[0] == "-U" { &call[3..] } else { call };
    words.iter().map(String::as_str).collect()
}

/// What each call asked the supervisor for: `version`, `up`, or the subcommand and its verb.
fn keys(calls: &[Vec<String>]) -> Vec<String> {
    calls
        .iter()
        .map(|call| {
            let words = command(call);
            match words[0] {
                "process" | "project" => format!("{} {}", words[0], words[1]),
                other => other.to_owned(),
            }
        })
        .collect()
}

#[track_caller]
fn assert_exit(ended: &Ended, code: u8) {
    let held = match ended.termination {
        Termination::Success => 0,
        Termination::Provider(held) => held,
        ref other => panic!("{other:?}: {} {}", ended.stdout, ended.stderr),
    };
    assert_eq!(held, code, "{} {}", ended.stdout, ended.stderr);
}

fn state_dir(root: &Path) -> PathBuf {
    root.join("alpha/.winter/process-compose")
}

#[test]
fn up_of_an_environment_service_writes_the_project_file_and_launches_and_updates_the_daemon() {
    let fixture = fixture(Some(SERVICES));

    let ended = fixture.run(&["service", "up", "alpha/api"]);

    assert_exit(&ended, 0);
    assert_no_session_recorded(&fixture.root);
    let calls = fixture.calls();
    assert_eq!(
        keys(&calls),
        ["version", "up", "process list", "project update"]
    );
    let config = state_dir(&fixture.root).join("config.json");
    let project: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).expect("the project file")).expect("JSON");
    assert!(project["processes"]["api"].is_object(), "{project}");
    assert!(
        project["processes"]["api"].get("disabled").is_none(),
        "{project}"
    );
    let launch = &calls[1];
    let config = config.to_str().expect("UTF-8");
    assert!(
        launch.windows(2).any(|pair| pair == ["-f", config]),
        "{launch:?}"
    );
    assert_eq!(command(&calls[3])[..3], ["project", "update", "-f"]);
    assert_eq!(command(&calls[3])[3], config);
}

#[test]
fn status_prints_the_document_mapped_from_the_process_list() {
    let fixture = fixture(Some(SERVICES));
    fixture.launched();
    fixture.list(&serde_json::json!([
        {"name": "api", "status": "Running", "is_ready": "-", "pid": 4242, "restarts": 1}
    ]));

    let ended = fixture.run(&["service", "status", "alpha", "--json"]);

    assert_exit(&ended, 0);
    assert_eq!(keys(&fixture.calls()), ["process list"]);
    let document: serde_json::Value = serde_json::from_str(&ended.stdout).expect("JSON");
    let envs = document["envs"].as_array().expect("envs");
    assert_eq!(envs.len(), 1, "{document}");
    assert_eq!(envs[0]["env"], "alpha");
    assert_eq!(envs[0]["port_base"], 4020);
    let services = envs[0]["services"].as_array().expect("services");
    assert_eq!(services.len(), 1, "{document}");
    assert_eq!(services[0]["name"], "api");
    assert_eq!(services[0]["state"], "running");
}

#[test]
fn restart_of_a_listed_service_makes_one_restart_call() {
    let fixture = fixture(Some(SERVICES));
    fixture.launched();
    fixture.list(&serde_json::json!([{"name": "api", "status": "Running"}]));

    let ended = fixture.run(&["service", "restart", "alpha/api"]);

    assert_exit(&ended, 0);
    let calls = fixture.calls();
    let restarts: Vec<Vec<&str>> = calls
        .iter()
        .map(|call| command(call))
        .filter(|words| words[..2] == ["process", "restart"])
        .collect();
    assert_eq!(restarts, [["process", "restart", "api"]]);
}

#[test]
fn down_of_an_environment_makes_the_down_call_and_removes_the_socket_and_the_state() {
    let fixture = fixture(Some(SERVICES));
    let socket = fixture.launched();
    fixture.list(&serde_json::json!([{"name": "api", "status": "Running"}]));
    // A state file that names no daemon: down removes it, and probes and signals no process.
    let state = state_dir(&fixture.root).join("state.json");
    fs::write(&state, "{}").expect("the state");
    assert!(socket.exists(), "{}", socket.display());

    let ended = fixture.run(&["service", "down", "alpha"]);

    assert_exit(&ended, 0);
    assert_eq!(keys(&fixture.calls()), ["process list", "down"]);
    assert!(!socket.exists(), "{}", socket.display());
    assert!(!state.exists(), "{}", state.display());
}

#[test]
fn logs_print_the_lines_of_the_log_file_of_the_service() {
    let fixture = fixture(Some(SERVICES));
    let logs = state_dir(&fixture.root).join("logs");
    fs::create_dir_all(&logs).expect("the logs");
    fs::write(logs.join("api.log"), "first\nsecond\n").expect("the log");

    let ended = fixture.run(&["service", "logs", "alpha/api"]);

    assert_exit(&ended, 0);
    assert_eq!(ended.stdout, "first\nsecond\n");
    assert_eq!(fixture.calls(), Vec::<Vec<String>>::new());
}

#[test]
fn catalog_lists_the_workspace_service_and_the_service_of_every_environment() {
    let fixture = fixture(Some(BOTH_SCOPES));

    let ended = fixture.run(&["service", "catalog"]);

    assert_exit(&ended, 0);
    assert!(ended.stdout.contains("workspace/db"), "{}", ended.stdout);
    assert!(ended.stdout.contains("*/api"), "{}", ended.stdout);
    assert_eq!(fixture.calls(), Vec::<Vec<String>>::new());
}

#[test]
fn without_the_configuration_no_service_command_calls_the_supervisor() {
    let fixture = fixture(None);
    let socket = state_dir(&fixture.root).join("pc.sock");
    fs::create_dir_all(socket.parent().expect("a directory")).expect("the state directory");
    fs::write(&socket, "").expect("a socket file");

    for args in [
        &["service", "up", "alpha/api"][..],
        &["service", "status", "--json"],
        &["service", "restart", "alpha/api"],
        &["service", "logs", "alpha/api"],
        &["service", "catalog"],
        &["service", "down", "alpha"],
    ] {
        fixture.run(args);

        assert_eq!(fixture.calls(), Vec::<Vec<String>>::new(), "{args:?}");
    }
}
