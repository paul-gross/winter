//! The built-in docker provider through the `service` commands, against a stand-in `docker` of the tree: what
//! each command exits with, writes to both streams, and has docker called with.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustix::fs::{CWD, Mode, mkfifoat};
use serde_json::{Value, json};
use winter_workspace_core::Termination;
use winter_workspace_test_support::{PinnedEnv, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

/// The workspace configuration of every fixture: `alpha`, of index 1, has the port base 4020.
const WORKSPACE: &str = "base_port = 4000\nports_per_env = 20\nservice_prefix = 'winter'\n";
const STATE: &str = "[env_index]\nalpha = 1\n";

const CONFIG: &str = ".winter/config/service-docker/config.toml";
const COMPOSE: &str = ".winter/config/service-docker/compose.yaml";

/// A docker configuration that declares `api` and `db` for the environment compose file.
const API_AND_DB: &str = "environment_compose_file = 'compose.yaml'\n\n\
    [[service]]\nname = 'api'\n\n[[service]]\nname = 'db'\n";

/// What `service up` notes of the workspace scope of a fixture, which declares nothing there.
const NO_WORKSPACE_SERVICE: &str = "no workspace services declared, nothing started\n";

/// The variables the shell of the stand-in sets for itself, which no caller gave it.
const OF_THE_SHELL: [&str; 4] = ["OLDPWD", "PWD", "SHLVL", "_"];

/// The stand-in `docker`. Each call takes the next free number under `calls/` by making that directory, which
/// only one of several calls at once can, and records its arguments and its environment there, each entry ended
/// by a NUL. It then answers what the files of `answers/` hold for its key: `compose-<subcommand>` for a
/// compose call, else the subcommand, with `-<service>` appended for a `ps` filtered to one compose service.
/// A call that holds `--follow` instead opens the FIFO `witness` for writing, writes `r` to it, and prints a line
/// naming its last argument every 50 ms until it is killed.
const STUB: &str = r#"#!/bin/sh
tree='@TREE@'
n=1
while ! mkdir "$tree/calls/$n" 2>/dev/null; do n=$((n + 1)); done
call="$tree/calls/$n"
for word in "$@"; do printf '%s\0' "$word"; done >"$call/args"
env -0 >"$call/env"
: >"$call/recorded"

key=$1
follow=
if [ "$1" = compose ]; then
    shift
    while [ $# -gt 0 ]; do
        case $1 in
            -p | -f) shift 2 ;;
            *) break ;;
        esac
    done
    key=compose-$1
fi
for word in "$@"; do
    case $word in
        --follow) follow=1 ;;
        label=com.docker.compose.service=*) key=$key-${word##*=} ;;
    esac
done

if [ -n "$follow" ]; then
    last=
    for word in "$@"; do last=$word; done
    exec 3>"$tree/witness"
    printf r >&3
    while :; do
        printf '2026-01-01T00:00:00.000000000Z line of %s\n' "$last"
        sleep 0.05
    done
fi

answer="$tree/answers/$key"
[ -f "$answer.out" ] && cat "$answer.out"
[ -f "$answer.err" ] && cat "$answer.err" >&2
[ -f "$answer.code" ] && exit "$(cat "$answer.code")"
exit 0
"#;

/// One call the stand-in recorded.
#[derive(Debug, PartialEq, Eq)]
struct Recorded {
    args: Vec<String>,
    /// What the call was started with, without the variables of [`OF_THE_SHELL`].
    env: BTreeMap<String, String>,
}

/// An isolated tree whose `bin/docker` is the stand-in, first on the pinned `PATH`, and whose workspace holds a
/// docker configuration.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

/// The fixture every test starts from: the stand-in is written before anything can run, so no call of a test
/// reaches a docker of the host. The workspace holds the docker configuration `config`, and the compose file
/// beside it when `compose_file` says so.
fn fixture(config: &str, compose_file: bool) -> Fixture {
    let tree = TempTree::new().expect("a tree");
    let script = STUB.replace("@TREE@", &tree.root().display().to_string());
    tree.executable(&tree.root().join("bin/docker"), &script)
        .expect("the stand-in docker");
    fs::create_dir(tree.root().join("answers")).expect("the answers");
    let mut builder = WorkspaceBuilder::new(&tree)
        .config(WORKSPACE)
        .state(STATE)
        .file(CONFIG, config.as_bytes());
    if compose_file {
        builder = builder.file(COMPOSE, b"services: {}\n");
    }
    let root = builder.build().expect("a workspace").root;
    Fixture { tree, root }
}

impl Fixture {
    /// Has the stand-in answer a call of `key` with `stdout`, `stderr`, and the exit code `code`.
    fn answer(&self, key: &str, stdout: &str, stderr: &str, code: u8) {
        let answers = self.tree.root().join("answers");
        fs::write(answers.join(format!("{key}.out")), stdout).expect("the stdout");
        fs::write(answers.join(format!("{key}.err")), stderr).expect("the stderr");
        fs::write(answers.join(format!("{key}.code")), code.to_string()).expect("the code");
    }

    /// Has the stand-in list `containers`, lines of [`container`], for `compose ps`.
    fn holds(&self, containers: &[String]) {
        self.answer("compose-ps", &containers.concat(), "", 0);
    }

    /// Has the stand-in answer the containers call of `service` with the container `id`, created from the
    /// compose file of this workspace.
    fn runs(&self, service: &str, id: &str) {
        let line = format!("{id} 1 {}\n", json!(self.compose_file()));
        self.answer(&format!("ps-{service}"), &line, "", 0);
    }

    fn compose_file(&self) -> String {
        self.root.join(COMPOSE).display().to_string()
    }

    fn config_file(&self) -> String {
        self.root.join(CONFIG).display().to_string()
    }

    fn invocation(&self, args: &[&str], env: &PinnedEnv) -> InProcess {
        InProcess::new(args).cwd(&self.root).pinned(env)
    }

    /// One run of `args` in the workspace under the pinned environment of the tree.
    fn run(&self, args: &[&str]) -> Ended {
        self.run_under(args, &self.tree.env())
    }

    /// The same under `env`, the pinned environment of the tree with what a test added.
    fn run_under(&self, args: &[&str], env: &PinnedEnv) -> Ended {
        self.invocation(args, env).run()
    }

    /// The calls the stand-in recorded since the last reading, in the order they took their numbers.
    fn calls(&self) -> Vec<Recorded> {
        let calls = self.tree.root().join("calls");
        let mut numbers: Vec<u32> = fs::read_dir(&calls)
            .expect("the calls")
            .map(|entry| {
                let name = entry.expect("a call").file_name();
                let name = name.to_str().expect("a number");
                name.parse().expect("a number")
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
                    .filter(|(name, _)| !OF_THE_SHELL.contains(&name.as_str()))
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

    /// The arguments of [`Fixture::calls`].
    fn args(&self) -> Vec<Vec<String>> {
        self.calls().into_iter().map(|call| call.args).collect()
    }

    /// The pinned environment of the tree as a call that is handed nothing else records it: with the ssh
    /// command the program port gives every child of a caller that holds none.
    fn pinned(&self) -> BTreeMap<String, String> {
        let text = |value: &std::ffi::OsStr| value.to_str().expect("text").to_owned();
        let mut env: BTreeMap<String, String> = self
            .tree
            .env()
            .variables()
            .map(|(name, value)| (text(name), text(value)))
            .collect();
        let ssh = "ssh -o ConnectTimeout=10 -o ServerAliveInterval=30 -o ServerAliveCountMax=3";
        assert_eq!(
            env.insert("GIT_SSH_COMMAND".to_owned(), ssh.to_owned()),
            None
        );
        env
    }

    /// The pinned environment with the variables of the scope `alpha` and of its compose project, as a compose
    /// call records it.
    fn compose_environment(&self) -> BTreeMap<String, String> {
        let mut env = self.pinned();
        for (name, value) in [
            ("WINTER_ENV", "alpha"),
            ("WINTER_ENV_INDEX", "1"),
            ("WINTER_PORT_BASE", "4020"),
            ("WINTER_WORKSPACE_PORT_BASE", "4000"),
            ("WINTER_SERVICE_PREFIX", "winter"),
            ("COMPOSE_PROJECT_NAME", "winter-alpha"),
            ("WSD_PORT_API", "4020"),
            ("WSD_PORT_DB", "4021"),
        ] {
            env.insert(name.to_owned(), value.to_owned());
        }
        env
    }

    /// The arguments of `docker compose <tail…>` on the project of `alpha`.
    fn compose(&self, tail: &[&str]) -> Vec<String> {
        let file = self.compose_file();
        let head = ["compose", "-p", "winter-alpha", "-f", &file];
        words(&[&head, tail].concat())
    }
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|&word| word.to_owned()).collect()
}

/// The arguments of the project check of `alpha`.
fn project_check() -> Vec<String> {
    words(&[
        "ps",
        "--all",
        "--no-trunc",
        "--filter",
        "label=com.docker.compose.project=winter-alpha",
        "--format",
        r#"{{json (.Label "com.docker.compose.project.config_files")}}"#,
    ])
}

/// The arguments of the containers call of `service` of `alpha`.
fn containers_call(service: &str) -> Vec<String> {
    words(&[
        "ps",
        "--all",
        "--no-trunc",
        "--filter",
        "label=com.docker.compose.project=winter-alpha",
        "--filter",
        &format!("label=com.docker.compose.service={service}"),
        "--filter",
        "label=com.docker.compose.oneoff=False",
        "--format",
        r#"{{.ID}} {{.Label "com.docker.compose.container-number"}} {{json (.Label "com.docker.compose.project.config_files")}}"#,
    ])
}

/// One line of `compose ps`: the container `name` of `service`, running with `health`, or with no healthcheck
/// when that is empty.
fn container(service: &str, name: &str, health: &str) -> String {
    let line = json!({"Service": service, "Name": name, "State": "running", "Health": health});
    format!("{line}\n")
}

/// The entry of a status document for the running container `handle` of `name`.
fn running(name: &str, handle: &str, health: &str) -> Value {
    json!({
        "name": name, "state": "running", "health": health, "ports": [], "handle": handle,
        "log_path": null, "since": null,
    })
}

/// The entry of a status document for a service with no container.
fn stopped(name: &str) -> Value {
    json!({
        "name": name, "state": "stopped", "health": "unknown", "ports": [], "handle": null,
        "log_path": null, "since": null,
    })
}

/// The status document of `alpha` with `services`.
fn status_of_alpha(services: &[Value]) -> Value {
    json!({"envs": [{"env": "alpha", "session": null, "port_base": 4020, "services": services}]})
}

/// Asserts that `ended` failed with the exit code `code` of the provider.
#[track_caller]
fn assert_provider_failure(ended: &Ended, code: u8) {
    assert!(
        matches!(ended.termination, Termination::Provider(held) if held == code),
        "{:?}: {} {}",
        ended.termination,
        ended.stdout,
        ended.stderr
    );
    assert_eq!(ended.termination.exit_code(), code);
}

fn undeclared_warning(service: &str) -> String {
    format!(
        "warning: service {service:?} of compose project winter-alpha is not declared in config.toml, so no \
         target selects it and no gate covers it\n"
    )
}

#[test]
fn catalog_lists_the_declared_services_of_each_scope_with_no_docker_call() {
    let config = "[[service]]\nname = 'api'\n\n[[service]]\nname = 'db'\nscope = 'workspace'\n\n\
                  [[service]]\nname = 'web'\n";
    let fixture = fixture(config, false);

    let ended = fixture.run(&["service", "catalog"]);

    assert_eq!(
        ended.document("catalog"),
        json!({"services": ["workspace/db", "*/api", "*/web"]})
    );
    assert_eq!(fixture.calls(), []);
}

#[test]
fn the_old_compose_file_key_leaves_docker_out_of_the_catalog_and_fails_status_naming_the_file() {
    let fixture = fixture(
        "compose_file = 'compose.yaml'\n\n[[service]]\nname = 'api'\n",
        true,
    );
    let fault = format!(
        "{}: `compose_file` is no longer read; name the compose files with `environment_compose_file` and \
         `workspace_compose_file`\n",
        fixture.config_file()
    );

    let catalog = fixture.run(&["service", "catalog"]);

    catalog.assert_succeeded("catalog");
    assert_eq!(catalog.stdout, "{\"services\":[]}\n");
    assert_eq!(
        catalog.stderr,
        format!("warning: docker service provider — {fault}")
    );

    let status = fixture.run(&["service", "status", "alpha"]);

    assert_provider_failure(&status, 1);
    assert_eq!(status.stdout, "no services\n");
    assert_eq!(
        status.stderr,
        format!("error: docker service provider — alpha/*: exit 1: {fault}")
    );
    assert_eq!(fixture.calls(), []);
}

#[test]
fn a_declared_service_of_the_compose_file_is_started_reported_and_removed() {
    let fixture = fixture(API_AND_DB, true);
    fixture.holds(&[
        container("api", "winter-alpha-api-1", "healthy"),
        container("db", "winter-alpha-db-1", ""),
    ]);
    let listing = fixture.compose(&["ps", "--all", "--format", "json"]);

    let up = fixture.run(&["service", "up", "alpha"]);

    up.assert_succeeded("up");
    assert_eq!(up.stdout, "");
    assert_eq!(
        up.stderr,
        format!(
            "{NO_WORKSPACE_SERVICE}winter-alpha: api, db ready; the services compose started as their \
             dependencies were not covered\n"
        )
    );
    assert_eq!(
        fixture.args(),
        [
            project_check(),
            fixture.compose(&["up", "-d"]),
            listing.clone()
        ]
    );

    let status = fixture.run(&["service", "status", "--json", "alpha"]);

    assert_eq!(
        status.document("status"),
        status_of_alpha(&[
            running("api", "winter-alpha-api-1", "healthy"),
            running("db", "winter-alpha-db-1", "unknown"),
        ])
    );
    assert_eq!(
        fixture.args(),
        [
            project_check(),
            fixture.compose(&["ps", "--all", "--no-trunc", "--format", "json"])
        ]
    );

    let down = fixture.run(&["service", "down", "alpha"]);

    down.assert_success("down");
    assert_eq!(down.stdout, "");
    assert_eq!(
        fixture.args(),
        [project_check(), fixture.compose(&["down"])]
    );
}

#[test]
fn a_declared_service_the_compose_file_lacks_fails_its_start_with_dockers_code_and_is_reported_stopped()
 {
    let config = "environment_compose_file = 'compose.yaml'\n\n\
                  [[service]]\nname = 'api'\n\n[[service]]\nname = 'web'\n";
    let fixture = fixture(config, true);
    fixture.answer("compose-up", "", "no such service: web\n", 17);
    fixture.holds(&[container("api", "winter-alpha-api-1", "healthy")]);

    let up = fixture.run(&["service", "up", "alpha/web"]);

    assert_provider_failure(&up, 17);
    assert_eq!(up.stdout, "");
    assert_eq!(
        up.stderr,
        format!(
            "{NO_WORKSPACE_SERVICE}starting web in project winter-alpha\nno such service: web\n\
             error: docker service provider — alpha/web: exit 17: docker exited with code 17\n"
        )
    );
    assert_eq!(
        fixture.args(),
        [project_check(), fixture.compose(&["up", "-d", "web"])]
    );

    let status = fixture.run(&["service", "status", "--json", "alpha"]);

    assert_eq!(
        status.document("status"),
        status_of_alpha(&[
            running("api", "winter-alpha-api-1", "healthy"),
            stopped("web")
        ])
    );
}

#[test]
fn an_undeclared_service_is_reported_last_with_one_warning_and_matched_by_no_target() {
    let fixture = fixture(API_AND_DB, true);
    fixture.holds(&[
        container("extra", "winter-alpha-extra-1", ""),
        container("api", "winter-alpha-api-1", "healthy"),
        container("db", "winter-alpha-db-1", ""),
    ]);
    let listing = fixture.compose(&["ps", "--all", "--no-trunc", "--format", "json"]);

    let status = fixture.run(&["service", "status", "--json", "alpha"]);

    status.assert_succeeded("status");
    assert_eq!(status.stderr, undeclared_warning("extra"));
    assert_eq!(
        serde_json::from_str::<Value>(&status.stdout).expect("a document"),
        status_of_alpha(&[
            running("api", "winter-alpha-api-1", "healthy"),
            running("db", "winter-alpha-db-1", "unknown"),
            running("extra", "winter-alpha-extra-1", "unknown"),
        ])
    );
    assert_eq!(fixture.args(), [project_check(), listing]);

    let up = fixture.run(&["service", "up", "alpha/extra"]);

    up.assert_succeeded("up");
    assert_eq!(up.stdout, "");
    assert_eq!(
        up.stderr,
        format!("{NO_WORKSPACE_SERVICE}no service matched alpha/extra, nothing started\n")
    );
    assert_eq!(fixture.calls(), []);

    let down = fixture.run(&["service", "down", "alpha/extra"]);

    down.assert_succeeded("down");
    assert_eq!(down.stdout, "");
    assert_eq!(
        down.stderr,
        "no service matched alpha/extra, nothing stopped\n"
    );
    assert_eq!(fixture.args(), [project_check()]);

    for command in ["restart", "logs"] {
        let ended = fixture.run(&["service", command, "alpha/extra"]);

        assert_provider_failure(&ended, 1);
        assert_eq!(ended.stdout, "", "{command}");
        assert_eq!(
            ended.stderr,
            "error: docker service provider — alpha/extra: exit 1: no service matched alpha/extra\n",
            "{command}"
        );
        assert_eq!(fixture.calls(), [], "{command}");
    }
}

#[test]
fn two_replicas_of_a_declared_service_are_two_status_entries() {
    let fixture = fixture(API_AND_DB, true);
    fixture.holds(&[
        container("api", "winter-alpha-api-2", "healthy"),
        container("api", "winter-alpha-api-1", "unhealthy"),
    ]);

    let status = fixture.run(&["service", "status", "--json", "alpha"]);

    assert_eq!(
        status.document("status"),
        status_of_alpha(&[
            running("api", "winter-alpha-api-2", "healthy"),
            running("api", "winter-alpha-api-1", "unhealthy"),
            stopped("db"),
        ])
    );
    assert_eq!(
        fixture.args(),
        [
            project_check(),
            fixture.compose(&["ps", "--all", "--no-trunc", "--format", "json"])
        ]
    );
}

#[test]
fn a_scope_with_no_service_and_no_compose_file_is_started_and_stopped_with_no_docker_call() {
    let fixture = fixture("", false);

    let up = fixture.run(&["service", "up", "alpha"]);

    up.assert_succeeded("up");
    assert_eq!(up.stdout, "");
    assert_eq!(
        up.stderr,
        format!("{NO_WORKSPACE_SERVICE}no alpha services declared, nothing started\n")
    );

    let down = fixture.run(&["service", "down", "alpha"]);

    down.assert_succeeded("down");
    assert_eq!(down.stdout, "");
    assert_eq!(down.stderr, "no alpha services declared, nothing stopped\n");

    let status = fixture.run(&["service", "status", "--json", "alpha"]);

    assert_eq!(
        status.document("status"),
        json!({"envs": [{"env": "alpha", "session": null, "port_base": null, "services": []}]})
    );
    assert_eq!(fixture.calls(), []);
}

#[test]
fn up_hands_docker_the_compose_environment_of_the_scope_and_its_output_to_stderr() {
    let fixture = fixture(API_AND_DB, true);
    fixture.answer(
        "compose-up",
        "Container api  Started\n",
        "Network created\n",
        0,
    );
    fixture.holds(&[
        container("api", "winter-alpha-api-1", "healthy"),
        container("db", "winter-alpha-db-1", ""),
    ]);
    // What a caller inside another environment holds: no call may be handed it.
    let mut env = fixture.tree.env();
    env.set("WINTER_ENV", "stale");

    let ended = fixture.run_under(&["service", "up", "alpha"], &env);

    ended.assert_succeeded("up");
    assert_eq!(ended.stdout, "");
    assert_eq!(
        ended.stderr,
        format!(
            "{NO_WORKSPACE_SERVICE}Container api  Started\nNetwork created\n\
             winter-alpha: api, db ready; the services compose started as their dependencies were not covered\n"
        )
    );
    let calls = fixture.calls();
    let expected = fixture.compose_environment();
    assert_eq!(expected["WINTER_ENV"], "alpha");
    assert_eq!(
        calls.iter().map(|call| &call.args).collect::<Vec<_>>(),
        [
            &project_check(),
            &fixture.compose(&["up", "-d"]),
            &fixture.compose(&["ps", "--all", "--format", "json"])
        ]
    );
    for call in &calls {
        assert_eq!(call.env, expected, "{:?}", call.args);
    }
}

/// The pinned environment of `fixture` with a poll interval well under a budget of one second.
fn polling_fast(fixture: &Fixture) -> PinnedEnv {
    let mut env = fixture.tree.env();
    env.set("WSD_UP_POLL_INTERVAL", "0.05");
    env
}

#[test]
fn up_fails_naming_the_timeout_while_a_container_is_starting() {
    let fixture = fixture(API_AND_DB, true);
    fixture.holds(&[
        container("api", "winter-alpha-api-1", "starting"),
        container("db", "winter-alpha-db-1", ""),
    ]);

    let ended = fixture.run_under(
        &["service", "up", "alpha", "--timeout", "1"],
        &polling_fast(&fixture),
    );

    assert_provider_failure(&ended, 1);
    assert_eq!(ended.stdout, "");
    assert_eq!(
        ended.stderr,
        format!(
            "{NO_WORKSPACE_SERVICE}error: docker service provider — alpha: exit 1: winter-alpha: not ready \
             after 1s: api, db: api: winter-alpha-api-1 is not ready\n"
        )
    );
    let calls = fixture.args();
    let poll = fixture.compose(&["ps", "--all", "--format", "json"]);
    assert_eq!(
        calls[..2],
        [project_check(), fixture.compose(&["up", "-d"])]
    );
    // An interval of 50 ms polls about twenty times in the second; one poll alone would be the default interval.
    assert!(calls.len() > 3, "{}", calls.len());
    assert!(calls[2..].iter().all(|call| *call == poll), "{calls:?}");
}

#[test]
fn up_succeeds_at_the_first_poll_that_finds_every_container_healthy() {
    let fixture = fixture(API_AND_DB, true);
    fixture.holds(&[
        container("api", "winter-alpha-api-1", "healthy"),
        container("db", "winter-alpha-db-1", "healthy"),
    ]);

    let ended = fixture.run_under(
        &["service", "up", "alpha", "--timeout", "1"],
        &polling_fast(&fixture),
    );

    ended.assert_succeeded("up");
    assert_eq!(ended.stdout, "");
    assert_eq!(
        ended.stderr,
        format!(
            "{NO_WORKSPACE_SERVICE}winter-alpha: api, db ready; the services compose started as their \
             dependencies were not covered\n"
        )
    );
    assert_eq!(
        fixture.args(),
        [
            project_check(),
            fixture.compose(&["up", "-d"]),
            fixture.compose(&["ps", "--all", "--format", "json"])
        ]
    );
}

#[test]
fn a_whole_down_takes_the_project_down_without_its_volumes_and_succeeds_twice() {
    let fixture = fixture(API_AND_DB, true);

    // The call the dispatch makes for `env destroy alpha`, and the same again once nothing is left.
    for round in ["first", "second"] {
        let ended = fixture.run(&["service", "down", "alpha"]);

        ended.assert_success(round);
        assert_eq!(ended.stdout, "", "{round}");
        let calls = fixture.calls();
        assert_eq!(
            calls.iter().map(|call| &call.args).collect::<Vec<_>>(),
            [&project_check(), &fixture.compose(&["down"])],
            "{round}"
        );
        let flags = ["-v", "--volumes", "--rmi"];
        assert!(
            calls
                .iter()
                .flat_map(|call| &call.args)
                .all(|word| !flags.contains(&word.as_str())),
            "{round}: {calls:?}"
        );
        for call in &calls {
            assert_eq!(call.env, fixture.compose_environment(), "{round}");
        }
    }
}

#[test]
fn a_down_of_two_services_stops_and_removes_each_and_takes_nothing_else_down() {
    let fixture = fixture(API_AND_DB, true);

    let ended = fixture.run(&["service", "down", "alpha/api", "alpha/db"]);

    ended.assert_success("down");
    assert_eq!(ended.stdout, "");
    assert_eq!(
        fixture.args(),
        [
            project_check(),
            fixture.compose(&["stop", "api"]),
            fixture.compose(&["rm", "-f", "api"]),
            project_check(),
            fixture.compose(&["stop", "db"]),
            fixture.compose(&["rm", "-f", "db"]),
        ]
    );
}

#[test]
fn a_project_of_another_workspaces_compose_file_is_neither_taken_down_nor_reported() {
    let fixture = fixture(API_AND_DB, true);
    fixture.answer("ps", "\"/elsewhere/compose.yaml\"\n", "", 0);
    let refusal = format!(
        "exit 1: compose project winter-alpha holds a container created from `/elsewhere/compose.yaml`, not \
         from `{}`, so it is not this workspace's; if the containers are this workspace's after all, remove \
         them by hand with `docker compose -p winter-alpha down` or `docker rm -f <id>…`; winter runs neither\n",
        fixture.compose_file()
    );

    let down = fixture.run(&["service", "down", "alpha"]);

    assert_provider_failure(&down, 1);
    assert_eq!(down.stdout, "");
    assert_eq!(
        down.stderr,
        format!("error: docker service provider — alpha: {refusal}")
    );
    assert_eq!(fixture.args(), [project_check()]);

    let status = fixture.run(&["service", "status", "--json", "alpha"]);

    assert_provider_failure(&status, 1);
    assert_eq!(status.stdout, "{\"envs\":[]}\n");
    assert_eq!(
        status.stderr,
        format!("error: docker service provider — alpha/*: {refusal}")
    );
    assert_eq!(fixture.args(), [project_check()]);
}

#[test]
fn restart_and_logs_act_on_the_collected_container_in_the_callers_environment_alone() {
    let fixture = fixture(API_AND_DB, true);
    fixture.runs("api", "c0ffee");
    fixture.answer("restart", "c0ffee\n", "", 0);
    fixture.answer("logs", "2026-01-01T00:00:00.5Z listening\n", "", 0);
    // The environment of the caller reaches both calls as it is, with nothing of a scope or a compose project
    // laid over it.
    let pinned = fixture.pinned();
    let managed = |name: &String| {
        name.starts_with("WINTER_") || name.starts_with("WSD_") || name.starts_with("COMPOSE_")
    };
    assert!(!pinned.keys().any(managed), "{pinned:?}");

    let restart = fixture.run(&["service", "restart", "alpha/api"]);

    restart.assert_succeeded("restart");
    assert_eq!(restart.stdout, "");
    assert_eq!(restart.stderr, "c0ffee\n");
    let calls = fixture.calls();
    assert_eq!(
        calls.iter().map(|call| &call.args).collect::<Vec<_>>(),
        [&containers_call("api"), &words(&["restart", "c0ffee"])]
    );
    for call in &calls {
        assert_eq!(call.env, pinned, "{:?}", call.args);
    }

    let logs = fixture.run(&["service", "logs", "alpha/api"]);

    logs.assert_success("logs");
    assert_eq!(logs.stdout, "listening\n");
    let calls = fixture.calls();
    assert_eq!(
        calls.iter().map(|call| &call.args).collect::<Vec<_>>(),
        [
            &containers_call("api"),
            &words(&["logs", "--timestamps", "--tail", "200", "c0ffee"])
        ]
    );
    for call in &calls {
        assert_eq!(call.env, pinned, "{:?}", call.args);
    }
}

#[test]
fn restart_and_logs_refuse_a_scope_that_is_a_glob_with_no_docker_call() {
    let fixture = fixture(API_AND_DB, true);

    for command in ["restart", "logs"] {
        let ended = fixture.run(&["service", command, "*/api"]);

        assert_provider_failure(&ended, 1);
        assert_eq!(ended.stdout, "", "{command}");
        assert_eq!(
            ended.stderr,
            format!(
                "error: docker service provider — */api: exit 1: the scope of a {command} pattern is no glob: \
                 */api\n"
            )
        );
        assert_eq!(fixture.calls(), [], "{command}");
    }
}

/// A stdout that takes what it is written until it holds a line of each of `awaited`, and refuses every write
/// after that as a pipe whose reader is gone.
struct ClosesAfter {
    awaited: [&'static str; 2],
    taken: Vec<u8>,
}

impl ClosesAfter {
    fn text(&self) -> String {
        String::from_utf8(self.taken.clone()).expect("UTF-8 on stdout")
    }
}

impl Write for ClosesAfter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = self.text();
        if self.awaited.iter().all(|line| text.contains(line)) {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        self.taken.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_follow_of_two_services_whose_stdout_closes_ends_with_a_broken_pipe_and_leaves_no_docker_running()
 {
    let fixture = fixture(API_AND_DB, true);
    fixture.runs("api", "a1");
    fixture.runs("db", "d1");
    // Each followed stand-in holds this FIFO open for writing. A reader opens at once while another handle
    // holds it, and reads end of file once no writer is left.
    let path = fixture.tree.root().join("witness");
    mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).expect("a FIFO");
    let anchor = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("a witness anchor");
    let mut witness = File::open(&path).expect("a witness reader");
    rustix::io::ioctl_fionbio(&witness, true).expect("a nonblocking witness");
    drop(anchor);
    let mut stdout = ClosesAfter {
        awaited: ["line of a1\n", "line of d1\n"],
        taken: Vec::new(),
    };

    let ended = fixture
        .invocation(
            &["service", "logs", "alpha/api", "alpha/db", "--follow"],
            &fixture.tree.env(),
        )
        .run_with_stdout(&mut stdout);

    assert!(
        matches!(ended.termination, Termination::BrokenPipe),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stderr, "");
    let written = stdout.text();
    assert!(written.ends_with('\n'), "{written:?}");
    for line in written.lines() {
        assert!(
            ["alpha/api | line of a1", "alpha/db | line of d1"].contains(&line),
            "{written:?}"
        );
    }
    let mut calls = fixture.args();
    let mut follows = calls.split_off(2);
    follows.sort();
    assert_eq!(calls, [containers_call("api"), containers_call("db")]);
    let follow = |id: &str| words(&["logs", "--timestamps", "--tail", "200", "--follow", id]);
    assert_eq!(follows, [follow("a1"), follow("d1")]);

    // Both stand-ins wrote to the FIFO before their first lines, so end of file after those two bytes says
    // that neither is left, nor a child of either.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ready = Vec::new();
    loop {
        let mut byte = [0];
        match witness.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => ready.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "a followed docker still runs");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("the witness: {error}"),
        }
    }
    assert_eq!(ready, b"rr");
}
