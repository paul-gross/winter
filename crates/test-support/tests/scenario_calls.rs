//! The programs a scenario stubs and the calls they leave: what a stub records, how the calls are stored,
//! and how replay and the stability check of a record compare them.
//!
//! The executable of every test is `/bin/sh`, and the stand-in it runs is a script of the scenario's
//! `files/`. What the stand-in does differently between a record and a replay is read from a file outside
//! every tree a step runs in.

use std::path::{Path, PathBuf};

use winter_workspace_test_support::scenario::Scenario;
use winter_workspace_test_support::scenario::compare::{self, Dimension};
use winter_workspace_test_support::scenario::fixture::build;
use winter_workspace_test_support::scenario::record::{RecordError, RecordOptions, record};
use winter_workspace_test_support::scenario::runner::{ReplayOptions, replay_all, run_steps};
use winter_workspace_test_support::scenario::stub::Call;
use winter_workspace_test_support::{Exit, TempTree};

const COMMIT: &str = "b57b020e99e10a04d8bb621d0b03ddb2c983a090";
const ID: &str = "a-cmd/calls";

/// A scenarios root, with one scenario that has one step running the stand-in.
struct Root {
    host: TempTree,
    root: PathBuf,
}

impl Root {
    fn new(stubs: &str, script: &str) -> Self {
        let host = TempTree::new().expect("a tree for the scenarios root");
        let root = host.root().join("tmp/scenarios");
        std::fs::create_dir_all(&root).expect("the root is created");
        let this = Self { host, root };
        this.file("reference.toml", &format!("commit = \"{COMMIT}\"\n"));
        let description = format!("summary = \"s\"\n[[step]]\nargs = [\"stand-in\"]\n{stubs}");
        this.file(&format!("{ID}/scenario.toml"), &description);
        let script = script.replace("@HOST@", this.outside().to_str().expect("text"));
        this.file(&format!("{ID}/files/stand-in"), &script);
        this
    }

    fn file(&self, path: &str, content: &str) {
        let file = self.root.join(path);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("the directories");
        std::fs::write(file, content).expect("the file is written");
    }

    fn outside(&self) -> PathBuf {
        let outside = self.host.root().join("cache/outside");
        std::fs::create_dir_all(&outside).expect("the outside directory");
        outside
    }

    fn dir(&self) -> PathBuf {
        self.root.join(ID)
    }

    fn record(&self) -> Result<(), RecordError> {
        record(&self.dir(), &options())
    }

    fn scenario(&self) -> Scenario {
        Scenario::load(&self.dir()).expect("the description parses")
    }

    fn calls_file(&self, name: &str) -> String {
        let path = self.dir().join("record/steps/01/calls").join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn replay(&self) -> (Vec<(String, Vec<compare::Difference>)>, String, usize) {
        let mut out = Vec::new();
        let report = replay_all(
            &ReplayOptions {
                executable: PathBuf::from("/bin/sh"),
                scenarios_root: self.root.clone(),
                filters: Vec::new(),
                jobs: 1,
            },
            &mut out,
        );
        (
            report.failed,
            String::from_utf8(out).expect("text"),
            report.passed.len(),
        )
    }
}

fn options() -> RecordOptions {
    RecordOptions {
        executable: PathBuf::from("/bin/sh"),
        extra_env: Vec::new(),
        redactions: Vec::new(),
        reference_commit: COMMIT.to_owned(),
        reference_runtime: "stand-in 1".to_owned(),
        rerecord: false,
        keep: false,
    }
}

const DOCKER: &str =
    "[[stub]]\nname = \"docker\"\nexit = 0\nenv = [\"WINTER_ENV\", \"EMPTY\", \"UNSET\"]\n";

/// Runs the steps of `scenario` in a fresh tree with the stand-in, and answers the calls of the first step.
fn calls_of(scenario: &Scenario) -> Vec<Call> {
    run_in(scenario).1.remove(0)
}

fn run_in(scenario: &Scenario) -> (TempTree, Vec<Vec<Call>>) {
    let tree = build(scenario).expect("the fixture is built");
    let extra = [
        ("WINTER_ENV".to_owned(), "feature-one".to_owned()),
        ("EMPTY".to_owned(), String::new()),
        ("UNLISTED".to_owned(), "x".to_owned()),
    ];
    let steps = run_steps(scenario, &tree, Path::new("/bin/sh"), &extra).expect("the steps run");
    let calls = steps.into_iter().map(|step| step.calls).collect();
    (tree, calls)
}

#[test]
fn two_calls_are_recorded_in_start_order_with_their_facts() {
    let root = Root::new(DOCKER, "docker compose up -d\ndocker compose up -d\n");

    root.record().expect("the scenario records");

    let first = Call::from_json(&root.calls_file("001.json")).expect("a call");
    assert_eq!(first.program, "docker");
    assert_eq!(first.argv, ["compose", "up", "-d"]);
    assert_eq!(first.cwd, "<ROOT>/ws");
    assert_eq!(first.stdin_bytes, 0);
    Call::from_json(&root.calls_file("002.json")).expect("a second call");
    assert!(!root.dir().join("record/steps/01/calls/003.json").exists());
}

#[test]
fn an_argument_with_a_space_a_quote_and_a_newline_round_trips() {
    let root = Root::new(DOCKER, "docker 'a b\"c'\"'\"'d\n e' ''\n");

    let calls = calls_of(&root.scenario());

    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].argv, ["a b\"c'd\n e", ""]);
}

#[test]
fn an_unset_listed_variable_and_an_unlisted_one_are_absent_and_an_empty_one_is_kept() {
    let root = Root::new(DOCKER, "docker\n");

    let calls = calls_of(&root.scenario());

    let env: Vec<(&str, &str)> = calls[0]
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(env, [("EMPTY", ""), ("WINTER_ENV", "feature-one")]);
}

#[test]
fn the_declared_exit_and_stdout_are_what_the_caller_sees() {
    let stub = "[[stub]]\nname = \"docker\"\nexit = 3\nstdout = \"it's done\\n\"\n";
    let root = Root::new(stub, "docker; echo \"code $?\"\n");
    let scenario = root.scenario();
    let tree = build(&scenario).expect("built");

    let steps = run_steps(&scenario, &tree, Path::new("/bin/sh"), &[]).expect("runs");

    assert_eq!(steps[0].stdout, b"it's done\ncode 3\n");
    assert_eq!(steps[0].exit, Exit::Code(0));
}

#[test]
fn a_call_with_no_argument_records_an_empty_argv() {
    let root = Root::new(DOCKER, "docker\n");

    let calls = calls_of(&root.scenario());

    assert_eq!(calls[0].argv, [] as [&str; 0]);
}

#[test]
fn the_stdin_of_a_call_is_counted() {
    let root = Root::new(DOCKER, "printf 'abcde' | docker\n");

    let calls = calls_of(&root.scenario());

    assert_eq!(calls[0].stdin_bytes, 5);
}

#[test]
fn a_scenario_without_a_stub_records_no_calls_directory() {
    let root = Root::new("", "echo hi\n");

    root.record().expect("the scenario records");

    assert!(!root.dir().join("record/steps/01/calls").exists());
}

#[test]
fn a_calls_directory_in_a_record_of_a_scenario_without_a_stub_is_malformed() {
    let root = Root::new("", "echo hi\n");
    root.record().expect("the scenario records");
    root.file(ID_CALL, "{}");

    let (failed, _, _) = root.replay();

    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].1[0].dimension, Dimension::Malformed);
}

const ID_CALL: &str = "a-cmd/calls/record/steps/01/calls/001.json";

#[test]
fn a_replay_with_one_different_argument_has_one_difference_naming_the_call() {
    let root = Root::new(
        DOCKER,
        "docker compose up -d\ndocker one \"$(cat @HOST@/extra)\"\n",
    );
    std::fs::write(root.outside().join("extra"), "x").expect("written");
    root.record().expect("the scenario records");
    std::fs::write(root.outside().join("extra"), "y").expect("written");

    let (failed, output, _) = root.replay();

    assert_eq!(failed.len(), 1, "{output}");
    let [found] = &failed[0].1[..] else {
        panic!("{:?}", failed[0].1)
    };
    assert_eq!(
        (found.dimension, found.subject.as_str()),
        (Dimension::Calls, "002")
    );
    assert!(output.contains("Calls"), "{output}");
    assert!(output.contains("002"), "{output}");
}

#[test]
fn a_replay_with_one_call_fewer_has_one_count_difference() {
    let root = Root::new(
        DOCKER,
        "docker a\nif [ -f @HOST@/skip ]; then :; else docker b; fi\n",
    );
    root.record().expect("the scenario records");
    std::fs::write(root.outside().join("skip"), "").expect("written");

    let (failed, output, _) = root.replay();

    let [found] = &failed[0].1[..] else {
        panic!("{output}")
    };
    assert_eq!(
        (found.dimension, found.subject.as_str()),
        (Dimension::Calls, "count")
    );
    assert_eq!(
        (found.recorded.as_str(), found.observed.as_str()),
        ("2", "1")
    );
}

#[test]
fn a_record_that_is_unstable_only_in_its_calls_is_refused() {
    let root = Root::new(DOCKER, "docker \"$$\"\n");

    let error = root.record().expect_err("the two runs differ in a call");

    match error {
        RecordError::Unstable(difference) => assert_eq!(difference.dimension, Dimension::Calls),
        other => panic!("{other:?}"),
    }
    assert!(!root.dir().join("record").exists());
}

#[test]
fn a_record_replays_unchanged() {
    let root = Root::new(DOCKER, "docker compose up -d\n");
    root.record().expect("the scenario records");

    let (failed, output, passed) = root.replay();

    assert_eq!((failed.len(), passed), (0, 1), "{output}");
}

#[test]
fn a_repeated_stub_name_or_a_variable_that_is_no_name_is_malformed() {
    for stubs in [
        format!("{DOCKER}{DOCKER}"),
        "[[stub]]\nname = \"docker\"\nexit = 0\nenv = [\"A-B\"]\n".to_owned(),
        "[[stub]]\nname = \"docker\"\nexit = 0\nenv = [\"1A\"]\n".to_owned(),
    ] {
        let root = Root::new(&stubs, "docker\n");

        assert!(Scenario::load(&root.dir()).is_err(), "{stubs}");
    }
}
