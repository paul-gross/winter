//! `cargo dev bless`, run with a stand-in for the `winter-workspace` binary: a shell script in a tree the test
//! makes of its own. No test builds the binary, and no test changes the environment of its process: the
//! command is given its executable, its `PATH`, and its scenarios root.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

use winter_workspace_dev::bless::{self, Refusal, Request, Verdict, refusals};
use winter_workspace_test_support::scenario::Meta;
use winter_workspace_test_support::{Exit, Git, TempTree, invoke};

/// The id of the scenario every stage holds.
const ID: &str = "env-index/basic";

/// A second scenario, which a test adds.
const OTHER: &str = "env-index/other";

/// One step, whose argument the stand-in is given.
const ONE_STEP: &str = "[[step]]\nargs = [\"index\"]\n";

/// Names the fixture a child test process was started to run. A fixture does nothing without its own name here.
const FIXTURE_VARIABLE: &str = "WINTER_TEST_FIXTURE";

/// Names the scenarios root a fixture runs the command over.
const ROOT_VARIABLE: &str = "WINTER_TEST_BLESS_ROOT";

/// Names the stand-in a fixture records with.
const STAND_IN_VARIABLE: &str = "WINTER_TEST_BLESS_STAND_IN";

/// Names the directory a fixture writes the exit code and the report of the command to.
const OUT_VARIABLE: &str = "WINTER_TEST_BLESS_OUT";

/// Set, it has a fixture ask for both trees of the record to be kept.
const KEEP_VARIABLE: &str = "WINTER_TEST_BLESS_KEEP";

/// Set, it has a fixture ask for the scenario to be recorded again.
const AGAIN_VARIABLE: &str = "WINTER_TEST_BLESS_AGAIN";

/// What a fixture writes as the exit code of a command that panicked.
const PANICKED: u8 = 101;

/// The test of this file that runs the command in a child test process, whose trees are made in a directory
/// the test that started it reads.
const FIXTURE: &str = "fixture_the_command_runs_where_its_trees_are_seen";

/// The directory of the first `git` on the `PATH` of this process.
fn directory_of_git() -> PathBuf {
    let path = std::env::var_os("PATH").expect("a PATH");
    std::env::split_paths(&path)
        .find(|directory| directory.is_absolute() && directory.join("git").is_file())
        .expect("git on PATH")
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a path that is text")
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("a file has a parent")).expect("directories");
    std::fs::write(path, content).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}

/// Every file under `directory` with its bytes, by its path from `directory`.
fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).expect("a directory") {
            let entry = entry.expect("an entry");
            if entry.file_type().expect("a file type").is_dir() {
                pending.push(entry.path());
            } else {
                let relative = entry.path();
                let relative = relative
                    .strip_prefix(directory)
                    .expect("below the directory");
                let content = std::fs::read(entry.path()).unwrap_or_default();
                found.insert(text(relative).to_owned(), content);
            }
        }
    }
    found
}

/// The names of the entries of `directory`.
fn entries(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("a directory")
        .map(|entry| text(&entry.expect("an entry").path()).to_owned())
        .collect();
    names.sort();
    names
}

/// What a run of the command answered and reported.
#[derive(Debug)]
struct Outcome {
    code: u8,
    report: String,
}

impl Outcome {
    fn has_line(&self, line: &str) -> bool {
        self.report.lines().any(|reported| reported == line)
    }
}

/// A tree that holds a stand-in for the binary and a scenarios root with one scenario.
struct Stage {
    host: TempTree,
    /// The stand-in.
    stand_in: PathBuf,
    root: PathBuf,
}

impl Stage {
    /// A stage whose stand-in runs `body` for every call. In `body`, `@HOST@` is a directory outside every
    /// tree a step runs in.
    fn new(body: &str) -> Self {
        Self::with_root(body, "tmp/scenarios", None)
    }

    /// As [`Stage::new`], with the scenarios root at `root` of the tree, inside the git repository made at
    /// `repository` of the tree when one is named.
    fn with_root(body: &str, root: &str, repository: Option<&str>) -> Self {
        let host = TempTree::new().expect("a tree for the stage");
        let outside = host.root().join("cache");
        let script = format!(
            "#!/bin/sh\necho run >> {marker}\n{body}\n",
            marker = text(&outside.join("marker")),
        )
        .replace("@HOST@", text(&outside));
        let stand_in = host.root().join("tmp/stand-in/winter-workspace");
        host.executable(&stand_in, &script).expect("an executable");
        if let Some(repository) = repository {
            Git::new(&host)
                .expect("git")
                .init(&host.root().join(repository), "main")
                .expect("the repository of the scenarios");
        }
        let root = host.root().join(root);
        let stage = Self {
            host,
            stand_in,
            root,
        };
        stage.scenario(ID, ONE_STEP);
        stage
    }

    /// Writes the scenario `id` with `description` after its summary.
    fn scenario(&self, id: &str, description: &str) {
        let description = format!("summary = \"s\"\n{description}");
        write(&self.dir(id).join("scenario.toml"), &description);
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    fn has_record(&self, id: &str) -> bool {
        self.dir(id).join("record").symlink_metadata().is_ok()
    }

    /// The bytes of `path` of the record of [`ID`].
    fn stored(&self, path: &str) -> Vec<u8> {
        let file = self.dir(ID).join("record").join(path);
        std::fs::read(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()))
    }

    /// A directory outside every tree a step runs in.
    fn outside(&self) -> PathBuf {
        self.host.root().join("cache")
    }

    /// Whether the stand-in was started.
    fn started(&self) -> bool {
        self.outside().join("marker").exists()
    }

    /// Runs the command with `args` and the stand-in.
    fn run(&self, args: &[&str]) -> Outcome {
        self.run_with(args, directory_of_git().as_os_str())
    }

    /// Runs the command with `args`, the stand-in, and `path` as the caller's `PATH`.
    fn run_with(&self, args: &[&str], path: &OsStr) -> Outcome {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let request = Request::parse(&args).expect("arguments that read");
        let mut report = Vec::new();
        let code = bless::bless(
            &request,
            &self.stand_in,
            Some(path),
            &self.root,
            &mut report,
        );
        Outcome {
            code,
            report: String::from_utf8(report).expect("a report that is text"),
        }
    }

    /// Runs the command for [`ID`] in a child test process whose trees are made in a new directory of this
    /// stage. Answers the outcome and the entries of that directory.
    fn run_in_child(&self) -> (Outcome, Vec<String>) {
        let (outcome, trees, _) = self.run_in_child_keeping(false);
        (outcome, trees)
    }

    /// As [`Stage::run_in_child`], asking for both trees of the record to be kept when `keep`. Answers also
    /// what the child process wrote to its stderr.
    fn run_in_child_keeping(&self, keep: bool) -> (Outcome, Vec<String>, String) {
        let variables: &[&str] = if keep { &[KEEP_VARIABLE] } else { &[] };
        self.run_in_child_with(variables)
    }

    /// As [`Stage::run_in_child`], with every one of `variables` set for the child. Answers also what the
    /// child process wrote to its stderr.
    fn run_in_child_with(&self, variables: &[&str]) -> (Outcome, Vec<String>, String) {
        let trees = self.host.root().join("tmp/trees");
        let out = self.host.root().join("tmp/out");
        for directory in [&trees, &out] {
            std::fs::create_dir_all(directory).expect("a directory inside the stage");
        }
        let this_test_binary = std::env::current_exe().expect("the path of the test executable");
        let mut invocation = self.host.invocation(&this_test_binary);
        invocation.args = [FIXTURE, "--ignored", "--exact", "--nocapture"]
            .iter()
            .map(Into::into)
            .collect();
        invocation.env.set("WINTER_TEST_TMPDIR", text(&trees));
        invocation.env.set(FIXTURE_VARIABLE, FIXTURE);
        invocation.env.set(ROOT_VARIABLE, text(&self.root));
        invocation.env.set(OUT_VARIABLE, text(&out));
        invocation.env.set(STAND_IN_VARIABLE, text(&self.stand_in));
        for variable in variables {
            invocation.env.set(variable, "1");
        }
        let observation = invoke(invocation).expect("a child test run");
        assert_eq!(observation.exit, Exit::Code(0), "{observation:?}");
        let read =
            |name: &str| std::fs::read_to_string(out.join(name)).expect("what the child wrote");
        let outcome = Outcome {
            code: read("code").parse().expect("an exit code"),
            report: read("report"),
        };
        let stderr = String::from_utf8_lossy(&observation.stderr).into_owned();
        (outcome, entries(&trees), stderr)
    }
}

/// Asserts that the run was refused with a report that holds every one of `named`, and that the stand-in
/// was never started.
#[track_caller]
fn assert_refused(stage: &Stage, outcome: &Outcome, named: &[&str]) {
    assert_eq!(outcome.code, 1, "{outcome:?}");
    for named in named {
        assert!(outcome.report.contains(named), "{named}: {outcome:?}");
    }
    assert!(!stage.started(), "the stand-in was started: {outcome:?}");
}

#[test]
#[ignore = "runs the command for the test that starts it in a child process"]
fn fixture_the_command_runs_where_its_trees_are_seen() {
    if std::env::var_os(FIXTURE_VARIABLE).is_none_or(|fixture| fixture != FIXTURE) {
        return;
    }
    let variable = |name: &str| std::env::var_os(name);
    let root = PathBuf::from(variable(ROOT_VARIABLE).expect("a scenarios root"));
    let out = PathBuf::from(variable(OUT_VARIABLE).expect("a directory to write to"));
    let stand_in = PathBuf::from(variable(STAND_IN_VARIABLE).expect("a stand-in"));
    let path = variable("PATH");
    let mut report = Vec::new();

    let mut args = vec![OsString::from(ID)];
    if variable(KEEP_VARIABLE).is_some() {
        args.push(OsString::from("--keep"));
    }

    if variable(AGAIN_VARIABLE).is_some() {
        args.push(OsString::from("--rerecord"));
    }

    let request = Request::parse(&args).expect("arguments that read");
    let ran =
        AssertUnwindSafe(|| bless::bless(&request, &stand_in, path.as_deref(), &root, &mut report));
    let code = std::panic::catch_unwind(ran).unwrap_or(PANICKED);

    std::fs::write(out.join("code"), code.to_string()).expect("the exit code is written");
    std::fs::write(out.join("report"), report).expect("the report is written");
}

#[test]
fn arguments_that_do_not_read_are_an_argument_error_and_start_nothing() {
    let stage = Stage::new("");
    let root = stage.host.root().join("not-the-repository");

    for args in [
        &["--all-missing", "--rerecord"][..],
        &["--all-missing", ID],
        &[],
        &["--unknown", ID],
        &[ID, "--reference", "x"],
        &[ID, ID],
        &[ID, OTHER, "--rerecord", ID],
    ] {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut report = Vec::new();

        let code = bless::run(&args, &|_| None, &root, &mut report);

        let report = String::from_utf8(report).expect("a report that is text");
        assert_eq!(code, 2, "{args:?}: {report}");
        assert!(report.contains("usage:"), "{report}");
    }
    assert!(!stage.started());
    assert!(!stage.has_record(ID));
}

#[test]
fn a_run_without_cargo_builds_nothing_and_fails() {
    let root = Path::new("/nowhere");
    let args = vec![OsString::from(ID)];
    let mut report = Vec::new();

    let code = bless::run(&args, &|_| None, root, &mut report);

    assert_eq!(code, 1);
    assert!(String::from_utf8(report).unwrap().contains("CARGO"));
}

#[test]
fn a_scenario_that_has_a_record_is_refused_unless_it_is_recorded_again() {
    let stage = Stage::new("");
    write(&stage.dir(ID).join("record/placed-by-the-test"), "");

    let outcome = stage.run(&[ID]);

    assert_refused(&stage, &outcome, &[ID, "record/", "--rerecord"]);

    let outcome = stage.run(&[ID, "--rerecord"]);

    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert!(!stage.dir(ID).join("record/placed-by-the-test").exists());
    assert!(stage.dir(ID).join("record/meta.toml").exists());
}

#[test]
fn a_scenario_with_what_a_run_that_did_not_end_left_is_refused_and_keeps_it() {
    let stage = Stage::new("");
    // What a run leaves that is killed while the record it replaces is set aside.
    write(
        &stage.dir(ID).join("record-Ab12Cd/record/meta.toml"),
        "kept",
    );
    let before = files(&stage.dir(ID));

    for args in [&[ID][..], &[ID, "--rerecord"], &["--all-missing"]] {
        let outcome = stage.run(args);

        let named = [ID, "record-Ab12Cd/, which", "is record-Ab12Cd/record"];
        assert_refused(&stage, &outcome, &named);
        assert_eq!(files(&stage.dir(ID)), before, "{args:?}");
    }
}

#[test]
fn a_scenario_with_a_stub_is_recorded_with_its_calls() {
    let stage = Stage::new("docker compose up -d");
    let description = format!("{ONE_STEP}[[stub]]\nname = \"docker\"\nexit = 0\nenv = []\n");
    stage.scenario(ID, &description);

    let outcome = stage.run(&[ID]);

    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert!(stage.has_record(ID));
    let call = std::fs::read_to_string(stage.dir(ID).join("record/steps/01/calls/001.json"))
        .expect("the call is stored");
    assert!(call.contains("\"compose\""), "{call}");
    assert!(call.contains("<ROOT>/workspace"), "{call}");
}

/// Asserts that the scenario of a stage described by `description` is refused as not confined at `key`,
/// with nothing started, no record, and no tree.
#[track_caller]
fn assert_not_confined(description: &str, key: &str) {
    let stage = Stage::new("");
    stage.scenario(ID, description);

    let (outcome, trees) = stage.run_in_child();

    assert_refused(&stage, &outcome, &[ID, key]);
    assert!(
        outcome.report.contains(&format!("`{key}`")) || outcome.report.contains(&format!("{key}:")),
        "{outcome:?}"
    );
    assert!(!stage.has_record(ID));
    assert_eq!(trees, [] as [&str; 0]);
}

#[test]
fn a_step_whose_working_directory_is_an_absolute_path_is_refused_before_anything_is_started() {
    assert_not_confined(&format!("{ONE_STEP}cwd = \"/tmp\"\n"), "cwd");
}

#[test]
fn a_step_whose_working_directory_leaves_the_tree_is_refused_before_anything_is_started() {
    assert_not_confined(&format!("{ONE_STEP}cwd = \"../..\"\n"), "cwd");
}

#[test]
fn a_checkout_whose_path_leaves_the_tree_is_refused_before_anything_is_started() {
    let description = format!(
        "[[fixture.remote]]\nname = \"alpha\"\n[[fixture.remote.commit]]\nmessage = \"m\"\n\
         files = {{ \"a\" = \"a\" }}\n\
         [[fixture.checkout]]\nremote = \"alpha\"\npath = \"../outside\"\n{ONE_STEP}"
    );

    assert_not_confined(&description, "path");
}

#[test]
fn a_step_that_sets_a_variable_git_reads_is_refused_before_anything_is_started() {
    assert_not_confined(&format!("{ONE_STEP}env = {{ GIT_DIR = \"x\" }}\n"), "env");
}

#[test]
fn a_step_whose_option_names_an_absolute_path_is_refused_before_anything_is_started() {
    let description = "[[step]]\nargs = [\"index\", \"--out=/tmp/x\"]\n";

    assert_not_confined(description, "args");
}

#[test]
fn both_trees_of_a_record_are_left_and_named_when_they_are_kept() {
    let stage = Stage::new("echo recorded-step");

    let (outcome, trees, stderr) = stage.run_in_child_keeping(true);

    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert!(stage.has_record(ID));
    assert_eq!(trees.len(), 2, "{trees:?}");
    for tree in &trees {
        let line = format!("kept the isolated tree {tree}");
        assert!(stderr.lines().any(|written| written == line), "{stderr}");
        assert!(Path::new(tree).join("workspace").is_dir(), "{tree}");
    }

    let stage = Stage::new("echo recorded-step");
    let (outcome, trees, stderr) = stage.run_in_child_keeping(false);
    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert_eq!(trees, [] as [&str; 0]);
    assert!(!stderr.contains("kept the isolated tree"), "{stderr}");
}

#[test]
fn a_scenario_is_recorded_with_what_the_stand_in_did() {
    let stage = Stage::new("echo recorded-step");

    let outcome = stage.run(&[ID]);

    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert!(outcome.has_line(&format!("recorded {ID}")), "{outcome:?}");
    let meta = Meta::load(&stage.dir(ID)).expect("a meta.toml that reads");
    assert_eq!(meta.environment, stage.host.env().digest());
    assert!(!meta.git_version.is_empty(), "{meta:?}");
    assert_eq!(stage.stored("steps/01/stdout"), b"recorded-step\n");
    assert_eq!(stage.stored("steps/01/exit-code"), b"0\n");
}

#[test]
fn scenarios_that_cannot_be_listed_refuse_the_run() {
    let stage = Stage::new("");
    let closed = stage.root.join("closed");
    std::fs::create_dir_all(&closed).expect("a command directory");
    std::fs::set_permissions(&closed, Permissions::from_mode(0o000)).expect("no permission");
    if std::fs::read_dir(&closed).is_ok() {
        // Whoever runs this reads every directory, so no listing fails.
        return;
    }
    let request = Request {
        all_missing: true,
        ..Request::default()
    };

    let refusal = refusals(Some(directory_of_git().as_os_str()), &stage.root, &request);

    std::fs::set_permissions(&closed, Permissions::from_mode(0o755)).expect("permission again");
    let refusal = refusal.expect_err("scenarios that are not listed");
    assert!(matches!(refusal, Refusal::Scenarios { .. }), "{refusal:?}");
    assert!(!stage.started());
}

#[test]
fn every_missing_record_is_made_and_a_record_that_is_there_is_left_as_it_is() {
    let stage = Stage::new("echo \"$1\"");
    assert_eq!(stage.run(&[ID]).code, 0);
    let record = stage.dir(ID).join("record");
    let modified = |path: &Path| path.metadata().unwrap().modified().unwrap();
    let before = (files(&record), modified(&record.join("meta.toml")));
    stage.scenario(OTHER, "[[step]]\nargs = [\"other\"]\n");

    let outcome = stage.run(&["--all-missing"]);

    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert!(
        outcome.has_line(&format!("recorded {OTHER}")),
        "{outcome:?}"
    );
    assert!(!outcome.report.contains(ID), "{outcome:?}");
    assert_eq!(
        std::fs::read(stage.dir(OTHER).join("record/steps/01/stdout")).unwrap(),
        b"other\n"
    );
    assert_eq!(
        (files(&record), modified(&record.join("meta.toml"))),
        before
    );
}

#[test]
fn a_scenario_that_needs_a_facility_the_runner_lacks_is_skipped_and_fails_nothing() {
    let stage = Stage::new("");
    stage.scenario(ID, &format!("needs = [\"network\"]\n{ONE_STEP}"));

    let outcome = stage.run(&[ID]);

    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert!(
        outcome.has_line(&format!(
            "skipped {ID}: it needs network, which the runner lacks"
        )),
        "{outcome:?}"
    );
    assert!(!stage.started());
    assert!(!stage.has_record(ID));
}

#[test]
fn a_refused_scenario_fails_the_run_and_the_others_are_recorded() {
    let stage = Stage::new("");
    stage.scenario(OTHER, &format!("{ONE_STEP}cwd = \"../..\"\n"));

    let outcome = stage.run(&[OTHER, ID, "env-index"]);

    assert_eq!(outcome.code, 1, "{outcome:?}");
    assert!(outcome.report.contains(&format!("refused {OTHER}: ")));
    assert!(
        outcome.report.contains("refused env-index: "),
        "{outcome:?}"
    );
    assert!(outcome.has_line(&format!("recorded {ID}")), "{outcome:?}");
    assert!(stage.has_record(ID) && !stage.has_record(OTHER));
}

#[test]
fn a_comparison_rule_that_relaxes_nothing_is_reported_as_a_malformed_scenario() {
    let stage = Stage::new("echo plain");
    stage.scenario(
        ID,
        &format!("{ONE_STEP}[[compare.fan_out]]\ntypes = [\"progress\"]\nkey = \"/repo\"\n"),
    );

    let outcome = stage.run(&[ID]);

    assert_eq!(outcome.code, 1, "{outcome:?}");
    assert!(
        outcome.report.contains(&format!(
            "refused {ID}: the scenario {ID} is malformed at the comparison rule `fan_out progress`"
        )),
        "{outcome:?}"
    );
    assert!(!outcome.report.contains("stable"), "{outcome:?}");
    assert!(!stage.has_record(ID));
}

/// A stage whose scenarios root lies in a git repository of the stage, and whose stand-in writes a file
/// under `.GIT` for the argument `odd` and prints for every other.
fn stage_in_a_repository() -> Stage {
    let body = "if [ \"$1\" = \"odd\" ]; then mkdir -p .GIT; echo x > .GIT/config; fi\necho done";
    Stage::with_root(
        body,
        "workspace/repository/scenarios",
        Some("workspace/repository"),
    )
}

#[test]
fn a_record_the_repository_of_the_scenarios_would_not_take_is_removed_and_fails_the_scenario() {
    let stage = stage_in_a_repository();
    stage.scenario(OTHER, "[[step]]\nargs = [\"odd\"]\n");

    let outcome = stage.run(&[ID, OTHER]);

    assert_eq!(outcome.code, 1, "{outcome:?}");
    assert!(outcome.has_line(&format!("recorded {ID}")), "{outcome:?}");
    let refused =
        format!("refused {OTHER}: the repository of the scenarios would not take record/");
    let line = outcome
        .report
        .lines()
        .find(|line| line.starts_with(&refused));
    let line = line.unwrap_or_else(|| panic!("{outcome:?}"));
    assert!(line.contains("/.GIT/config"), "{line}");
    assert!(stage.has_record(ID) && !stage.has_record(OTHER));
    let status = Git::new(&stage.host)
        .unwrap()
        .run(
            &stage.host.root().join("workspace/repository"),
            &["status", "--porcelain"],
        )
        .unwrap();
    assert_eq!(status, "?? scenarios/\n", "nothing was staged");
}

#[test]
fn a_record_an_ignore_rule_of_the_repository_matches_is_removed_and_fails_the_scenario() {
    let stage = stage_in_a_repository();
    write(
        &stage.host.root().join("workspace/repository/.gitignore"),
        "stderr\n",
    );

    let outcome = stage.run(&[ID]);

    assert_eq!(outcome.code, 1, "{outcome:?}");
    assert!(
        outcome
            .report
            .contains("record/steps/01/stderr: an ignore rule matches it"),
        "{outcome:?}"
    );
    assert!(!stage.has_record(ID));
}

/// The directories beside `record/` of the scenario [`ID`] that a record is set aside in.
fn asides(stage: &Stage) -> Vec<PathBuf> {
    let entries = entries(&stage.dir(ID)).into_iter().map(PathBuf::from);
    entries
        .filter(|entry| text(Path::new(entry.file_name().expect("a name"))).starts_with("record-"))
        .collect()
}

#[test]
fn a_record_that_was_there_is_back_as_it_was_when_the_one_that_replaces_it_is_not_taken() {
    let stage = stage_in_a_repository();
    let outcome = stage.run(&[ID]);
    assert_eq!(outcome.code, 0, "{outcome:?}");
    let before = files(&stage.dir(ID));
    write(
        &stage.host.root().join("workspace/repository/.gitignore"),
        "stderr\n",
    );

    let outcome = stage.run(&["--rerecord", ID]);

    assert_eq!(outcome.code, 1, "{outcome:?}");
    assert!(
        outcome
            .report
            .contains("record/steps/01/stderr: an ignore rule matches it"),
        "{outcome:?}"
    );
    assert!(
        outcome
            .report
            .contains("the one before it is back in its place"),
        "{outcome:?}"
    );
    assert!(before.contains_key("record/meta.toml"), "{before:?}");
    assert_eq!(files(&stage.dir(ID)), before);
    assert_eq!(asides(&stage), [] as [PathBuf; 0]);
}

#[test]
fn a_record_that_replaces_one_leaves_nothing_beside_it() {
    let stage = stage_in_a_repository();
    let outcome = stage.run(&[ID]);
    assert_eq!(outcome.code, 0, "{outcome:?}");
    write(&stage.dir(ID).join("record/placed-by-the-test"), "");

    let outcome = stage.run(&["--rerecord", ID]);

    assert_eq!(outcome.code, 0, "{outcome:?}");
    let after = files(&stage.dir(ID));
    assert!(after.contains_key("record/meta.toml"), "{after:?}");
    assert!(
        !after.contains_key("record/placed-by-the-test"),
        "{after:?}"
    );
    assert_eq!(asides(&stage), [] as [PathBuf; 0]);
}

/// Gives the owner every permission on every directory under `directory`.
fn unlock(directory: &Path) {
    for entry in std::fs::read_dir(directory).expect("a directory") {
        let entry = entry.expect("an entry");
        if entry.file_type().expect("a file type").is_dir() {
            std::fs::set_permissions(entry.path(), Permissions::from_mode(0o755))
                .expect("permission again");
            unlock(&entry.path());
        }
    }
}

/// Records [`ID`], then records it again in a child test process with a stand-in that leaves a directory
/// in its tree that cannot be emptied, and runs `step` after that, so the record step panics when it drops
/// the tree. Answers the stage, the files of the first record, and the outcome of the second run; `None`
/// when that run did not panic.
fn panic_while_a_record_is_aside(
    step: &str,
) -> Option<(Stage, BTreeMap<String, Vec<u8>>, Outcome)> {
    let body = format!(
        "if [ -e @HOST@/again ]; then mkdir -p locked/held; chmod 555 locked; {step}; fi\necho done"
    );
    let stage = Stage::with_root(
        &body,
        "workspace/repository/scenarios",
        Some("workspace/repository"),
    );
    let outcome = stage.run(&[ID]);
    assert_eq!(outcome.code, 0, "{outcome:?}");
    let before = files(&stage.dir(ID).join("record"));
    assert!(before.contains_key("meta.toml"), "{before:?}");
    write(&stage.outside().join("again"), "");

    let (outcome, _, stderr) = stage.run_in_child_with(&[AGAIN_VARIABLE]);

    unlock(&stage.host.root().join("tmp/trees"));
    if outcome.code != PANICKED {
        eprintln!(
            "not tested: whoever runs this empties a directory that may not be written to, so the \
             record step did not panic: {outcome:?}"
        );
        return None;
    }
    assert!(stderr.contains("could not be removed"), "{stderr}");
    Some((stage, before, outcome))
}

#[test]
fn a_panic_after_the_step_wrote_no_record_puts_the_record_that_was_set_aside_back() {
    // The two runs of the step end with another exit code each, so no record is written.
    let step = "echo run >> @HOST@/runs; exit $(wc -l < @HOST@/runs)";
    let Some((stage, before, outcome)) = panic_while_a_record_is_aside(step) else {
        return;
    };

    assert_eq!(files(&stage.dir(ID).join("record")), before, "{outcome:?}");
    assert_eq!(asides(&stage), [] as [PathBuf; 0]);
}

#[test]
fn a_panic_after_the_step_wrote_a_record_leaves_the_one_set_aside_whole_and_the_next_run_names_it()
{
    let Some((stage, before, outcome)) = panic_while_a_record_is_aside("echo again") else {
        return;
    };

    let asides = asides(&stage);
    let [aside] = &asides[..] else {
        panic!("{asides:?}: {outcome:?}");
    };
    assert_eq!(files(&aside.join("record")), before);
    assert_eq!(entries(aside), [text(&aside.join("record"))]);
    assert!(stage.has_record(ID));
    let name = text(Path::new(aside.file_name().expect("a name")));
    for args in [&[ID][..], &["--rerecord", ID], &["--all-missing"]] {
        let next = stage.run(args);
        assert_eq!(next.code, 1, "{args:?}: {next:?}");
        assert!(next.report.contains(&format!("{name}/record")), "{next:?}");
        assert_eq!(files(&aside.join("record")), before, "{args:?}");
    }
}

#[test]
fn a_record_that_cannot_be_put_back_is_kept_beside_its_place_and_named() {
    let stage = stage_in_a_repository();
    // A directory that may not be written to is not moved to another parent, unless whoever runs this
    // writes to every directory.
    let probe = stage.outside().join("probe");
    std::fs::create_dir_all(probe.join("from/moved")).expect("a directory to move");
    std::fs::set_permissions(probe.join("from/moved"), Permissions::from_mode(0o555)).unwrap();
    let moves = std::fs::rename(probe.join("from/moved"), probe.join("moved")).is_ok();
    for moved in [probe.join("from/moved"), probe.join("moved")] {
        let _ = std::fs::set_permissions(moved, Permissions::from_mode(0o755));
    }
    if moves {
        eprintln!(
            "not tested: whoever runs this moves a directory that may not be written to, so a record \
             set aside cannot be kept from being put back"
        );
        return;
    }
    let outcome = stage.run(&[ID]);
    assert_eq!(outcome.code, 0, "{outcome:?}");
    let before = files(&stage.dir(ID).join("record"));
    assert!(before.contains_key("meta.toml"), "{before:?}");
    write(
        &stage.host.root().join("workspace/repository/.gitignore"),
        "stderr\n",
    );
    // A `git` that takes the write permission from the record set aside when the new one is checked.
    let closing = stage.outside().join("closing");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *check-ignore*) chmod a-w {}/record-*/record ;; esac\nexec {} \"$@\"\n",
        text(&stage.dir(ID)),
        text(&directory_of_git().join("git"))
    );
    stage
        .host
        .executable(&closing.join("git"), &script)
        .expect("an executable");

    let outcome = stage.run_with(&["--rerecord", ID], closing.as_os_str());

    let asides = asides(&stage);
    let [aside] = &asides[..] else {
        panic!("{asides:?}: {outcome:?}");
    };
    let kept = aside.join("record");
    std::fs::set_permissions(&kept, Permissions::from_mode(0o755)).expect("permission again");
    assert_eq!(outcome.code, 1, "{outcome:?}");
    assert!(
        outcome
            .report
            .contains("record/steps/01/stderr: an ignore rule matches it"),
        "{outcome:?}"
    );
    assert!(
        outcome.report.contains("could not be put back: "),
        "{outcome:?}"
    );
    let named = format!("it is kept at {}\n", text(&kept));
    assert!(outcome.report.contains(&named), "{outcome:?}");
    assert!(!stage.has_record(ID));
    assert_eq!(files(&kept), before);
    assert_eq!(entries(aside), [text(&kept)]);
}

#[test]
fn the_refusals_are_decided_over_the_inputs_they_are_given() {
    let stage = Stage::new("");
    let request = Request {
        ids: vec![ID.to_owned()],
        ..Request::default()
    };
    let git = directory_of_git();

    let admission =
        refusals(Some(git.as_os_str()), &stage.root, &request).expect("a run that may start");

    let [scenario] = &admission.scenarios[..] else {
        panic!("{:?}", admission.scenarios)
    };
    assert_eq!(
        (scenario.id.as_str(), &scenario.verdict),
        (ID, &Verdict::Record)
    );

    let refusal = refusals(None, &stage.root, &request).expect_err("no git");
    assert!(matches!(refusal, Refusal::NoGit), "{refusal:?}");
    assert!(!stage.started());
}
