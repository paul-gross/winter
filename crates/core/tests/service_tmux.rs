//! The built-in tmux provider through the `service` commands, against stand-in `tmux`, `pgrep`, and `ps` of the
//! tree: what each command exits with, writes to both streams, and has those programs called with. No test
//! starts tmux or signals a process.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use winter_workspace_core::Termination;
use winter_workspace_test_support::{PinnedEnv, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const WORKSPACE: &str = "base_port = 4000\nports_per_env = 20\nservice_prefix = 'winter'\n";
const STATE: &str = "[env_index]\nalpha = 1\na = 2\n";
const CONFIG: &str = ".winter/config/service-tmux/config.toml";

/// `api` captured to a log file and `web` shown in its pane, both of the workspace.
const WORKSPACE_SERVICES: &str = "\
[[service]]\nname = 'api'\ntarget = '0.0'\nscope = 'workspace'\ncmd = 'run-api'\nlog = 'file'\n\n\
[[service]]\nname = 'web'\ntarget = '0.1'\nscope = 'workspace'\ncmd = 'run-web'\nlog = 'pane'\n";

/// `api` of every environment.
const PROJECT_SERVICE: &str =
    "[[service]]\nname = 'api'\ntarget = '0.0'\nscope = 'project'\ncmd = 'run-api'\nlog = 'file'\n";

/// The stand-in of one program. Each call takes the next free number under `calls/` by making that directory,
/// and records its program, arguments, and environment there, each entry ended by a NUL. It then answers what
/// the files of `answers/` hold for its key: `tmux-<subcommand>` for tmux, else the program's name.
const STUB: &str = r#"#!/bin/sh
tree='@TREE@'
program='@PROGRAM@'
n=1
while ! mkdir "$tree/calls/$n" 2>/dev/null; do n=$((n + 1)); done
call="$tree/calls/$n"
{ printf '%s\0' "$program"; for word in "$@"; do printf '%s\0' "$word"; done; } >"$call/args"
env -0 >"$call/env"
: >"$call/recorded"
key=$program
[ "$program" = tmux ] && key=tmux-$3
answer="$tree/answers/$key"
[ -f "$answer.out" ] && cat "$answer.out"
[ -f "$answer.err" ] && cat "$answer.err" >&2
[ -f "$answer.code" ] && exit "$(cat "$answer.code")"
exit 0
"#;

/// One call a stand-in recorded.
#[derive(Debug)]
struct Recorded {
    /// The program, then its arguments.
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Recorded {
    /// `tmux-<subcommand>` of a tmux call, else the program.
    fn key(&self) -> String {
        match self.args[0].as_str() {
            "tmux" => format!("tmux-{}", self.args[3]),
            program => program.to_owned(),
        }
    }
}

struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

fn fixture(config: &str) -> Fixture {
    let tree = TempTree::new().expect("a tree");
    for program in ["tmux", "pgrep", "ps"] {
        let script = STUB
            .replace("@TREE@", &tree.root().display().to_string())
            .replace("@PROGRAM@", program);
        tree.executable(&tree.root().join("bin").join(program), &script)
            .expect("a stand-in");
    }
    fs::create_dir(tree.root().join("answers")).expect("the answers");
    let root = WorkspaceBuilder::new(&tree)
        .config(WORKSPACE)
        .state(STATE)
        .file(CONFIG, config.as_bytes())
        .build()
        .expect("a workspace")
        .root;
    let root = fs::canonicalize(root).expect("a canonical root");
    Fixture { tree, root }
}

impl Fixture {
    fn answer(&self, key: &str, stdout: &str, stderr: &str, code: u8) {
        let answers = self.tree.root().join("answers");
        fs::write(answers.join(format!("{key}.out")), stdout).expect("the stdout");
        fs::write(answers.join(format!("{key}.err")), stderr).expect("the stderr");
        fs::write(answers.join(format!("{key}.code")), code.to_string()).expect("the code");
    }

    /// Has tmux list `rows`, each a session of this workspace's root and scope, or unmarked when the scope is
    /// empty.
    fn sessions(&self, rows: &[(&str, &str)]) {
        let text: String = rows
            .iter()
            .map(|(name, scope)| {
                let root = if scope.is_empty() {
                    String::new()
                } else {
                    self.root.display().to_string()
                };
                format!("{name}\t{root}\t{scope}\n")
            })
            .collect();
        self.answer("tmux-list-sessions", &text, "", 0);
    }

    /// Has tmux list the two panes of the layout, of the pids 101 and 102.
    fn panes(&self) {
        self.answer("tmux-list-panes", "0.0 101\n0.1 102\n", "", 0);
    }

    /// Has `pgrep` answer that no pane holds a child.
    fn childless(&self) {
        self.answer("pgrep", "", "", 1);
    }

    fn run_under(&self, args: &[&str], env: &PinnedEnv) -> Ended {
        InProcess::new(args).cwd(&self.root).pinned(env).run()
    }

    fn run(&self, args: &[&str]) -> Ended {
        self.run_under(args, &self.tree.env())
    }

    /// The calls the stand-ins recorded since the last reading, in the order they took their numbers.
    fn calls(&self) -> Vec<Recorded> {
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
                assert!(call.join("recorded").exists(), "call {number} is whole");
                let entries = |name: &str| -> Vec<String> {
                    let text = fs::read_to_string(call.join(name)).expect("a record");
                    let mut entries: Vec<String> = text.split('\0').map(str::to_owned).collect();
                    assert_eq!(entries.pop().as_deref(), Some(""), "{name} of {number}");
                    entries
                };
                let env = entries("env")
                    .iter()
                    .map(|entry| {
                        let (name, value) = entry.split_once('=').expect("a variable");
                        (name.to_owned(), value.to_owned())
                    })
                    .collect();
                let recorded = Recorded {
                    args: entries("args"),
                    env,
                };
                fs::remove_dir_all(&call).expect("a call read");
                recorded
            })
            .collect()
    }

    fn keys(&self) -> Vec<String> {
        self.calls().iter().map(Recorded::key).collect()
    }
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

#[test]
fn up_of_the_workspace_creates_the_marked_session_and_sends_one_line_per_service() {
    let fixture = fixture(WORKSPACE_SERVICES);
    fixture.sessions(&[]);
    fixture.panes();

    let ended = fixture.run(&["service", "up", "workspace"]);

    assert_exit(&ended, 0);
    assert_eq!(ended.stdout, "");
    let calls = fixture.calls();
    let keys: Vec<String> = calls.iter().map(Recorded::key).collect();
    assert_eq!(
        keys,
        [
            "tmux-list-sessions",
            "tmux-new-session",
            "tmux-list-panes",
            "tmux-send-keys",
            "tmux-send-keys"
        ]
    );
    let root = fixture.root.display().to_string();
    let creation = calls[1].args.join(" ");
    assert!(creation.contains("-s winter-workspace"), "{creation}");
    assert!(
        creation.contains(&format!(
            "set-option -t =winter-workspace: @winter-workspace {root}"
        )),
        "{creation}"
    );
    assert!(
        creation.contains("set-option -t =winter-workspace: @winter-scope workspace"),
        "{creation}"
    );
    let (file_mode, pane_mode) = (&calls[3].args, &calls[4].args);
    assert_eq!(file_mode[4..6], ["-t", "=winter-workspace:0.0"]);
    assert_eq!(pane_mode[4..6], ["-t", "=winter-workspace:0.1"]);
    assert!(file_mode[6].contains("run-api"), "{file_mode:?}");
    assert!(
        file_mode[6].contains("service tmux-log-writer"),
        "{file_mode:?}"
    );
    assert!(pane_mode[6].contains("run-web"), "{pane_mode:?}");
    assert!(!pane_mode[6].contains("tmux-log-writer"), "{pane_mode:?}");
}

#[test]
fn up_of_an_environment_launches_in_its_scope_and_leaves_nothing_but_logs() {
    let fixture = fixture(PROJECT_SERVICE);
    fixture.sessions(&[]);
    fixture.answer("tmux-list-panes", "0.0 101\n", "", 0);
    // What a caller inside another environment holds: no tmux call may be handed it.
    let mut env = fixture.tree.env();
    env.set("WINTER_ENV", "stale");

    let ended = fixture.run_under(&["service", "up", "alpha"], &env);

    assert_exit(&ended, 0);
    let calls = fixture.calls();
    let sent: Vec<&Recorded> = calls
        .iter()
        .filter(|c| c.key() == "tmux-send-keys")
        .collect();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].args[6].contains("winter env alpha --resolve"),
        "{:?}",
        sent[0].args
    );
    for call in &calls {
        assert!(!call.env.contains_key("WINTER_ENV"), "{:?}", call.args);
    }
    let scope = fixture.root.join("alpha");
    let held = |directory: &PathBuf| -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .expect("a directory")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    };
    assert_eq!(held(&scope), [".winter"]);
    assert_eq!(held(&scope.join(".winter")), ["logs"]);
}

#[test]
fn status_of_an_owned_session_reports_each_service_running_with_its_pane() {
    let fixture = fixture(WORKSPACE_SERVICES);
    fixture.sessions(&[("winter-workspace", "workspace")]);
    fixture.panes();
    fixture.answer("pgrep", "9001\n", "", 0);

    let ended = fixture.run(&["service", "status", "workspace", "--json"]);

    assert_exit(&ended, 0);
    let document: serde_json::Value = serde_json::from_str(&ended.stdout).expect("JSON");
    let services = &document["envs"][0]["services"];
    let summary: Vec<(&str, &str, &str)> = services
        .as_array()
        .expect("services")
        .iter()
        .map(|service| {
            (
                service["name"].as_str().expect("a name"),
                service["state"].as_str().expect("a state"),
                service["handle"].as_str().expect("a handle"),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("api", "running", "winter-workspace:0.0"),
            ("web", "running", "winter-workspace:0.1")
        ]
    );
}

#[test]
fn logs_print_the_timestamped_entries_of_the_log_file_of_the_service() {
    let fixture = fixture(WORKSPACE_SERVICES);
    let logs = fixture.root.join(".winter/logs");
    fs::create_dir_all(&logs).expect("the logs");
    fs::write(
        logs.join("api.log"),
        "2026-01-01T00:00:00Z\tfirst\n2026-01-01T00:00:01Z\tsecond\n",
    )
    .expect("the log");

    let ended = fixture.run(&["service", "logs", "workspace/api", "--timestamps"]);

    assert_exit(&ended, 0);
    assert_eq!(
        ended.stdout,
        "2026-01-01T00:00:00Z first\n2026-01-01T00:00:01Z second\n"
    );
}

#[test]
fn restart_walks_the_children_of_the_pane_and_sends_the_line_again() {
    let fixture = fixture(WORKSPACE_SERVICES);
    fixture.sessions(&[("winter-workspace", "workspace")]);
    fixture.panes();
    fixture.childless();

    let ended = fixture.run(&["service", "restart", "workspace/api"]);

    assert_exit(&ended, 0);
    let calls = fixture.calls();
    let keys: Vec<String> = calls.iter().map(Recorded::key).collect();
    assert_eq!(keys.first().map(String::as_str), Some("tmux-list-sessions"));
    assert_eq!(keys.last().map(String::as_str), Some("tmux-send-keys"));
    let walked: Vec<&Vec<String>> = calls
        .iter()
        .filter(|call| call.key() == "pgrep")
        .map(|call| &call.args)
        .collect();
    assert!(!walked.is_empty());
    for walk in walked {
        assert_eq!(walk[..], ["pgrep", "-P", "101"]);
    }
    assert_eq!(
        keys.iter().filter(|key| *key == "tmux-send-keys").count(),
        1
    );
    let sent = calls.last().expect("a call");
    assert_eq!(sent.args[4..6], ["-t", "=winter-workspace:0.0"]);
    assert!(sent.args[6].contains("run-api"));
}

#[test]
fn down_kills_the_session_and_succeeds_again_with_no_server() {
    let fixture = fixture(WORKSPACE_SERVICES);
    fixture.sessions(&[("winter-workspace", "workspace")]);
    fixture.panes();
    fixture.childless();

    let ended = fixture.run(&["service", "down", "workspace"]);

    assert_exit(&ended, 0);
    let calls = fixture.calls();
    let kill = calls
        .iter()
        .find(|call| call.key() == "tmux-kill-session")
        .expect("a kill");
    assert_eq!(kill.args[3..], ["kill-session", "-t", "=winter-workspace:"]);

    fixture.answer(
        "tmux-list-sessions",
        "",
        "no server running on /tmp/tmux-1000/winter\n",
        1,
    );
    let again = fixture.run(&["service", "down", "workspace"]);

    assert_exit(&again, 0);
    assert_eq!(fixture.keys(), ["tmux-list-sessions"]);
}

#[test]
fn a_session_of_the_name_with_no_mark_is_neither_started_in_nor_stopped() {
    let fixture = fixture(WORKSPACE_SERVICES);
    fixture.sessions(&[("winter-workspace", "")]);
    fixture.panes();
    fixture.childless();

    for command in ["up", "down"] {
        let ended = fixture.run(&["service", command, "workspace"]);

        assert_exit(&ended, 1);
        let keys = fixture.keys();
        for forbidden in ["tmux-new-session", "tmux-send-keys", "tmux-kill-session"] {
            assert!(
                !keys.iter().any(|key| key == forbidden),
                "{command}: {keys:?}"
            );
        }
    }
}

#[test]
fn down_of_an_environment_never_names_the_session_of_another_whose_name_it_prefixes() {
    let fixture = fixture(PROJECT_SERVICE);
    fixture.sessions(&[("winter-alpha", "alpha")]);
    fixture.panes();
    fixture.childless();

    let ended = fixture.run(&["service", "down", "a"]);

    assert_exit(&ended, 0);
    assert!(
        ended.stderr.contains("no running session winter-a"),
        "{}",
        ended.stderr
    );
    let calls = fixture.calls();
    assert_eq!(
        calls.iter().map(Recorded::key).collect::<Vec<_>>(),
        ["tmux-list-sessions"]
    );
    for call in &calls {
        assert!(
            !call.args.iter().any(|word| word.contains("winter-alpha")),
            "{:?}",
            call.args
        );
    }
}
