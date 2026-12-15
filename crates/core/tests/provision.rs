//! `provision` through its command, with real programs in an isolated tree: what it runs and in which order,
//! what it refuses before running anything, which feature envs it reaches, and how a run ends.

use std::fs;
use std::io::{self, Write};

use serde_json::{Value, json};
use winter_workspace_core::{
    CommandError, ConfigError, ProvisionCommandError, ProvisionEntryError, Termination,
};
use winter_workspace_test_support::TempTree;

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess, parsed};

const DISCLAIMER: &str = "Commands run through sh -c with the caller's permissions; a working directory is \
                          where a command starts, not a limit on what it can reach.\n";

/// One handler of `stage` and `scope`, whose commands each append their action, `stage`, and scope name to
/// `log`. `extra` are further lines of the entry.
fn handler(log: &str, stage: &str, scope: &str, actions: &[&str], extra: &str) -> String {
    let mut entry = format!("[[provision.{stage}]]\nscope = '{scope}'\n{extra}");
    for action in actions {
        entry.push_str(&format!(
            "{action} = 'echo {action} {stage} ${{WINTER_ENV:-workspace}} >>{log}'\n"
        ));
    }
    entry
}

/// A workspace with the feature envs `alpha` and `beta`, and no handler yet.
struct Fixture {
    tree: TempTree,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let root = tree.workspace_dir();
        fs::create_dir_all(root.join(".winter")).expect(".winter/");
        fs::write(
            root.join(".winter/state.toml"),
            "[env_index]\nalpha = 1\nbeta = 2\n",
        )
        .expect("the state file");
        for env in ["alpha", "beta"] {
            fs::create_dir_all(root.join(env)).expect("a feature env");
        }
        let fixture = Self { tree };
        fixture.configure("");
        fixture
    }

    /// A workspace whose handlers are one of every stage, and a workspace-scope resource handler.
    fn staged() -> Self {
        let fixture = Self::new();
        let log = fixture.log_path();
        let table = [
            handler(&log, "data", "feature-environment", &["apply"], ""),
            handler(
                &log,
                "resource",
                "workspace",
                &["apply", "destroy"],
                "name = 'db'\n",
            ),
            handler(
                &log,
                "resource",
                "feature-environment",
                &["apply", "destroy", "clean"],
                "",
            ),
            handler(&log, "dependency", "feature-environment", &["apply"], ""),
        ];
        fixture.configure(&table.concat());
        fixture
    }

    fn configure(&self, text: &str) {
        fs::write(self.tree.workspace_dir().join(".winter/config.toml"), text)
            .expect("the configuration");
    }

    fn log_path(&self) -> String {
        self.tree.root().join("tmp/log").display().to_string()
    }

    /// The lines the handlers wrote, and forgets them.
    fn log(&self) -> Vec<String> {
        let path = self.log_path();
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(path);
        text.lines().map(str::to_owned).collect()
    }

    fn invocation(&self, arguments: &[&str]) -> InProcess {
        InProcess::in_tree(&self.tree, &[&["provision"], arguments].concat())
    }

    fn run(&self, arguments: &[&str]) -> Ended {
        self.invocation(arguments).run()
    }
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().expect("a type"))
        .collect()
}

fn of_kind<'e>(events: &'e [Value], kind: &str) -> Vec<&'e Value> {
    events
        .iter()
        .filter(|event| event["type"] == kind)
        .collect()
}

/// The refusal of an invocation that wrote and ran nothing.
fn refusal(fixture: &Fixture, arguments: &[&str]) -> Termination {
    let ended = fixture
        .run(arguments)
        .wrote_nothing(1, &arguments.join(" "));
    assert_eq!(fixture.log(), [""; 0], "{arguments:?}");
    ended
}

#[test]
fn the_chain_runs_dependency_resource_data_after_the_shared_handler() {
    let fixture = Fixture::staged();

    let ended = fixture.run(&["alpha"]);

    ended.assert_success("provision alpha");
    assert_eq!(
        fixture.log(),
        [
            "apply resource workspace",
            "apply dependency alpha",
            "apply resource alpha",
            "apply data alpha",
        ]
    );

    let events = fixture.run(&["alpha", "--json"]).events(0, "--json");
    let finished = events.last().expect("a closing event");
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["status"], "ok");
}

#[test]
fn seed_runs_the_resource_stage_and_then_the_data_stage() {
    let fixture = Fixture::staged();

    fixture
        .run(&["alpha", "--stage", "resource", "--seed"])
        .assert_success("--seed");

    assert_eq!(
        fixture.log(),
        [
            "apply resource workspace",
            "apply resource alpha",
            "apply data alpha",
        ]
    );
}

#[test]
fn each_refused_combination_or_pattern_runs_nothing() {
    let fixture = Fixture::staged();
    for (arguments, message) in [
        (
            &["alpha", "--reset", "--destroy"][..],
            "--reset and --destroy are mutually exclusive",
        ),
        (&["alpha", "--seed"], "--seed requires --stage resource"),
        (
            &["alpha", "--stage", "resource", "--seed", "--reset"],
            "--seed cannot be used with --reset",
        ),
        (
            &[
                "alpha",
                "--stage",
                "resource",
                "--seed",
                "--name",
                "feature.x",
            ],
            "--seed cannot be used with --name",
        ),
        (
            &["alpha", "--destroy"],
            "--destroy requires --stage or --name",
        ),
        (&["a/b"], "'a/b'"),
    ] {
        let ended = refusal(&fixture, arguments);
        let diagnostic = ended.diagnostic().expect("a diagnostic");
        assert!(
            diagnostic.starts_with("error: ") && diagnostic.contains(message),
            "{arguments:?}: {diagnostic}"
        );
    }
}

#[test]
fn a_literal_name_the_rule_refuses_runs_nothing() {
    let fixture = Fixture::staged();
    for (name, message) in [
        ("workspace", "is reserved"),
        ("projects", "is reserved"),
        ("HEAD", "it is 'HEAD'"),
        ("a..b", "it holds '..'"),
        (".hidden", "starts with '.'"),
    ] {
        // The rule refuses the name before the feature env is looked for, also after a good one.
        let ended = refusal(&fixture, &["alpha", name]);

        assert!(
            matches!(&ended, Termination::Command(error) if matches!(**error, CommandError::EnvName(_))),
            "{name}: {ended:?}"
        );
        let diagnostic = ended.diagnostic().expect("a diagnostic");
        assert!(
            diagnostic.contains(&format!("{name:?}")) && diagnostic.contains(message),
            "{diagnostic}"
        );
    }
}

#[test]
fn a_name_a_glob_selects_is_refused_by_the_rule() {
    let fixture = Fixture::new();
    let log = fixture.log_path();
    let project = "[[project_repository]]\nname = 'web'\nurl = 'https://fixture.invalid/web.git'\n";
    let entry = handler(&log, "dependency", "feature-environment", &["apply"], "");
    fixture.configure(&format!("{project}{entry}"));
    let root = fixture.tree.workspace_dir();
    fs::write(root.join(".winter/state.toml"), "[env_index]\nHEAD = 1\n").expect("the state file");
    fs::create_dir_all(root.join("HEAD/web")).expect("a feature env");

    let ended = refusal(&fixture, &["H*"]);

    assert!(
        matches!(&ended, Termination::Command(error) if matches!(**error, CommandError::EnvName(_))),
        "{ended:?}"
    );
}

#[test]
fn a_shape_refusal_comes_before_anything_is_read() {
    let fixture = Fixture::new();
    fixture.configure("not a configuration");

    let ended = refusal(&fixture, &["alpha", "a/b"]);

    assert!(
        matches!(&ended, Termination::Command(error) if matches!(**error, CommandError::Selection(_))),
        "{ended:?}"
    );
}

#[test]
fn literal_names_run_sorted_and_once_each() {
    let fixture = Fixture::staged();

    fixture
        .run(&["beta", "alpha", "alpha", "--stage", "dependency"])
        .assert_success("beta alpha alpha");

    assert_eq!(
        fixture.log(),
        ["apply dependency alpha", "apply dependency beta"]
    );
}

#[test]
fn a_glob_adds_the_feature_envs_present_after_the_literals() {
    let fixture = Fixture::new();
    let log = fixture.log_path();
    let project = "[[project_repository]]\nname = 'web'\nurl = 'https://fixture.invalid/web.git'\n";
    let entry = handler(&log, "dependency", "feature-environment", &["apply"], "");
    fixture.configure(&format!("{project}{entry}"));
    // A feature env is present once it holds a project's directory.
    for env in ["alpha", "beta"] {
        fs::create_dir_all(fixture.tree.workspace_dir().join(env).join("web"))
            .expect("a directory");
    }

    fixture.run(&["beta", "*a"]).assert_success("beta *a");

    assert_eq!(
        fixture.log(),
        ["apply dependency beta", "apply dependency alpha"]
    );
}

#[test]
fn a_glob_that_matches_nothing_says_so_whatever_the_table_holds() {
    let fixture = Fixture::staged();
    for table in ["", "[[provision.other]]\n"] {
        fixture.configure(table);
        for json in [&[][..], &["--json"]] {
            let ended = fixture.run(&[&["zz*", "y?"][..], json].concat());

            ended.assert_success("zz*");
            assert_eq!(ended.stdout, "No environments matched: zz* y?\n");
        }
    }
}

#[test]
fn only_missing_feature_envs_are_refused_before_the_table_is_read() {
    let fixture = Fixture::staged();
    for table in ["", "[[provision.other]]\n"] {
        fixture.configure(table);
        for arguments in [
            &["typo"][..],
            &["typo", "--json"],
            &["typo", "--dry-run"],
            &["typo", "--name", "workspace.db", "--destroy"],
        ] {
            let ended = refusal(&fixture, arguments);

            let diagnostic = ended.diagnostic().expect("a diagnostic");
            assert!(
                diagnostic.contains("run `winter-workspace env create typo`"),
                "{diagnostic}"
            );
        }
    }
}

#[test]
fn a_missing_feature_env_is_reported_after_the_others_have_run() {
    let fixture = Fixture::staged();

    let events = fixture
        .run(&["alpha", "typo", "--stage", "dependency", "--json"])
        .events(1, "alpha typo");

    assert_eq!(fixture.log(), ["apply dependency alpha"]);
    let [.., started, finished] = &events[..] else {
        panic!("too few events: {events:?}");
    };
    assert_eq!(
        (&started["type"], &started["env"]),
        (&json!("started"), &json!("typo"))
    );
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["status"], "error");
}

#[test]
fn a_malformed_table_is_a_configuration_error() {
    let fixture = Fixture::new();
    fixture.configure("[[provision.other]]\n");

    let ended = refusal(&fixture, &["alpha"]);

    assert!(
        matches!(
            &ended,
            Termination::Config(error) if matches!(
                **error,
                ConfigError::ProvisionEntry(ProvisionEntryError::UnknownSubtarget { .. })
            )
        ),
        "{ended:?}"
    );
}

#[test]
fn a_malformed_service_token_is_refused_before_any_phase() {
    let fixture = Fixture::new();
    let log = fixture.log_path();
    let table = [
        handler(&log, "dependency", "feature-environment", &["apply"], ""),
        handler(
            &log,
            "resource",
            "feature-environment",
            &["apply"],
            "required_services = ['broken']\n",
        ),
    ];
    fixture.configure(&table.concat());

    let ended = refusal(&fixture, &["alpha"]);

    assert!(
        matches!(
            &ended,
            Termination::Command(error) if matches!(
                **error,
                CommandError::Provision(ProvisionCommandError::ServiceToken { .. })
            )
        ),
        "{ended:?}"
    );
}

#[test]
fn a_shared_destroy_is_skipped_without_a_question() {
    let fixture = Fixture::staged();

    let events = fixture
        .run(&[
            "alpha",
            "beta",
            "--destroy",
            "--stage",
            "resource",
            "--json",
        ])
        .events(0, "--destroy");

    assert_eq!(
        fixture.log(),
        ["destroy resource alpha", "destroy resource beta"]
    );
    let warnings = of_kind(&events, "handler_warn");
    assert_eq!(warnings.len(), 1, "{events:?}");
    assert_eq!(warnings[0]["notice"], "shared_skipped");
    assert_eq!(warnings[0]["name"], "db");
}

#[test]
fn a_preview_runs_nothing_and_fails_on_a_service_no_provider_declares() {
    let fixture = Fixture::new();
    let log = fixture.log_path();
    fixture.configure(&handler(
        &log,
        "resource",
        "feature-environment",
        &["apply"],
        "required_services = ['workspace/db']\n",
    ));

    let events = fixture
        .run(&["alpha", "--dry-run", "--json"])
        .events(1, "--dry-run --json");

    assert_eq!(fixture.log(), [""; 0]);
    assert_eq!(of_kind(&events, "service_check")[0]["status"], "failed");

    let events = fixture
        .run(&["alpha", "--dry-run", "--no-service-check", "--json"])
        .events(0, "--no-service-check");
    assert_eq!(of_kind(&events, "plan_handler").len(), 1, "{events:?}");
}

#[test]
fn a_text_preview_ends_with_the_disclaimer_and_a_json_one_holds_none() {
    let fixture = Fixture::staged();

    let text = fixture.run(&["alpha", "--dry-run"]);
    let json = fixture
        .run(&["alpha", "--dry-run", "--json"])
        .events(0, "--dry-run --json");

    text.assert_success("--dry-run");
    assert!(text.stdout.ends_with(DISCLAIMER), "{}", text.stdout);
    assert_eq!(of_kind(&json, "plan_handler").len(), 4, "{json:?}");
    assert_eq!(fixture.log(), [""; 0]);

    // A preview that fails says what a command can reach all the same.
    let failed = fixture.run(&["alpha", "typo", "--dry-run"]);
    failed.assert_reported("alpha typo --dry-run");
    assert!(failed.stdout.ends_with(DISCLAIMER), "{}", failed.stdout);
}

#[test]
fn a_run_writes_no_disclaimer() {
    let fixture = Fixture::staged();

    let ended = fixture.run(&["alpha"]);

    ended.assert_success("provision alpha");
    assert!(!ended.stdout.contains(DISCLAIMER), "{}", ended.stdout);
}

#[test]
fn a_failed_handler_ends_the_run_as_reported() {
    let fixture = Fixture::new();
    fixture
        .configure("[[provision.dependency]]\nscope = 'feature-environment'\napply = 'exit 3'\n");

    let events = fixture
        .run(&["alpha", "--json"])
        .events(1, "a failed handler");

    assert_eq!(events.last().expect("an event")["status"], "aborted");
}

#[test]
fn a_pending_interrupt_starts_nothing_and_closes_every_phase() {
    let fixture = Fixture::staged();

    let ended = fixture
        .invocation(&["alpha", "beta", "--json"])
        .interrupt_pending()
        .run();

    assert!(
        matches!(
            ended.termination,
            Termination::Aborted { interrupted: true }
        ),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.termination.diagnostic().as_deref(), Some("aborted"));
    assert_eq!(fixture.log(), [""; 0]);
    let events = parsed(&ended.stdout);
    assert!(!kinds(&events).contains(&"execution_started"), "{events:?}");
    let left: Vec<usize> = of_kind(&events, "finished")
        .iter()
        .map(|finished| finished["not_attempted"].as_array().expect("a list").len())
        .collect();
    assert_eq!(left, [1, 3, 3], "{events:?}");
}

#[test]
fn a_preview_does_not_read_the_interrupt() {
    let fixture = Fixture::staged();

    let ended = fixture
        .invocation(&["alpha", "--dry-run"])
        .interrupt_pending()
        .run();

    ended.assert_success("--dry-run");
}

#[test]
fn a_chain_runs_up_to_the_first_missing_project_worktree() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.tree.workspace_dir().join("alpha/web")).expect("a directory");
    let handler = |stage: &str, project: &str| {
        format!(
            "[[provision.{stage}]]\nscope = 'feature-environment'\nproject = '{project}'\n\
             apply = 'echo \"{project} $WINTER_ENV\"'\n"
        )
    };
    let projects: String = ["web", "api"]
        .iter()
        .map(|name| {
            format!(
                "[[project_repository]]\nname = '{name}'\n\
                 url = 'https://fixture.invalid/{name}.git'\n"
            )
        })
        .collect();
    fixture.configure(&(projects + &handler("dependency", "web") + &handler("resource", "api")));

    let events = fixture
        .run(&["alpha", "--json"])
        .events(1, "a missing project worktree");

    assert_eq!(
        kinds(&events),
        [
            "started",
            "subtarget_started",
            "execution_started",
            "execution_output_line",
            "execution_completed",
            "handler_result",
            "subtarget_started",
            "finished",
        ]
    );
    assert_eq!(events[3]["line"], "web alpha");
    let finished = &events[7];
    assert_eq!(finished["status"], "error");
    let absent = fixture.tree.workspace_dir().join("alpha/api");
    assert_eq!(
        finished["stop"],
        json!({
            "kind": "precondition",
            "message": format!(
                "project/resource[feature-environment]: project worktree api does not exist (expected {})",
                absent.display()
            ),
        })
    );
    assert_eq!(
        finished["not_attempted"].as_array().expect("a list").len(),
        1,
        "{finished}"
    );
}

/// A stdout whose reader is gone.
struct Gone;

impl Write for Gone {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_stdout_that_cannot_be_written_ends_the_run_with_nothing_started() {
    let fixture = Fixture::staged();
    for arguments in [
        &["alpha"][..],
        &["alpha", "--json"],
        &["alpha", "--dry-run"],
        &["zz*"],
    ] {
        let ended = fixture.invocation(arguments).run_with_stdout(&mut Gone);

        assert!(
            matches!(ended.termination, Termination::BrokenPipe),
            "{arguments:?}: {:?}",
            ended.termination
        );
        assert_eq!(fixture.log(), [""; 0], "{arguments:?}");
    }
}
