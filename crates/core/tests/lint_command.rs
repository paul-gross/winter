//! `winter lint` through the library: the arguments, the JSON events, the human report, the endings, and what
//! the run reads, over fixture workspaces whose lint scripts print and exit.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use winter_workspace_core::ENV_ATTRIBUTE;

use serde_json::{Value, json};
use winter_workspace_core::Termination;
use winter_workspace_test_support::{CommitSpec, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess};

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\
    [lint]\nscripts = \"workspace.sh\"\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n";

struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

impl Fixture {
    /// Environments `alpha` and `beta` holding worktrees of `api` and `web`, the workspace lint script `workspace.sh`
    /// running `script`, and `config_tail` after the configuration.
    fn new(script: &str, config_tail: &str) -> Self {
        Self::with(&format!("{CONFIG}{config_tail}"), script, |builder| {
            builder
                .seeded_project("api", &["alpha", "beta"])
                .seeded_project("web", &["alpha", "beta"])
        })
    }

    fn with(
        config: &str,
        script: &str,
        build: impl FnOnce(WorkspaceBuilder<'_>) -> WorkspaceBuilder<'_>,
    ) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let root = build(WorkspaceBuilder::new(&tree).config(config))
            .build()
            .expect("a workspace")
            .root;
        tree.executable(
            &root.join("workspace.sh"),
            &format!("#!/bin/sh\n{script}\n"),
        )
        .expect("a script");
        Self { tree, root }
    }

    fn run(&self, args: &[&str]) -> Ended {
        let mut full = vec!["lint"];
        full.extend_from_slice(args);
        InProcess::in_tree(&self.tree, &full).cwd(&self.root).run()
    }
}

fn finding(check: &str, status: &str) -> String {
    format!("echo '{{\"check\": \"{check}\", \"status\": \"{status}\"}}'")
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

#[test]
fn the_json_events_of_a_scope_run_from_started_to_finished_with_exactly_their_keys() {
    let f = Fixture::new(&finding("workspace-check", "fail"), "");

    let ended = f.run(&["alpha", "--json"]);

    let events = ended.events(1, "lint alpha --json");
    assert!(matches!(ended.termination, Termination::Reported));
    let started = &events[0];
    assert_eq!(keys(started), ["label", "paths", "scope", "type"]);
    assert_eq!(started["type"], "started");
    assert_eq!(started["scope"], "env");
    assert_eq!(started["label"], "env: alpha");
    let paths: Vec<String> = ["alpha/api", "alpha/web"]
        .iter()
        .map(|dir| f.root.join(dir).display().to_string())
        .collect();
    assert_eq!(started["paths"], json!(paths));
    let findings: Vec<&Value> = events.iter().filter(|e| e["type"] == "finding").collect();
    assert_eq!(findings.len(), 1);
    assert_eq!(
        keys(findings[0]),
        [
            "check",
            "file",
            "line",
            "message",
            "remediation",
            "source",
            "status",
            "type"
        ]
    );
    assert_eq!(findings[0]["file"], Value::Null);
    assert_eq!(findings[0]["line"], Value::Null);
    assert_eq!(findings[0]["remediation"], Value::Null);
    let finished = events.last().expect("an event");
    assert_eq!(
        keys(finished),
        ["contributors", "fails", "ignored", "total", "type", "warns"]
    );
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["fails"], 1);
}

#[test]
fn an_ignored_event_is_written_only_with_show_ignored_and_the_count_is_always_given() {
    let script = "echo '{\"check\": \"x\", \"status\": \"fail\", \"file\": \"workspace/x.md\"}'";
    let f = Fixture::new(script, "\n[lint.ignore]\npaths = 'workspace/**'\n");

    let hidden = f.run(&["alpha", "--json"]);
    let events = hidden.events(0, "without --show-ignored");
    assert!(events.iter().all(|e| e["type"] != "ignored"));
    assert_eq!(events.last().expect("an event")["ignored"], 1);

    let shown = f.run(&["alpha", "--json", "--show-ignored"]);
    let events = shown.events(0, "with --show-ignored");
    let ignored: Vec<&Value> = events.iter().filter(|e| e["type"] == "ignored").collect();
    assert_eq!(ignored.len(), 1);
    assert_eq!(ignored[0]["check"], "x");
    assert_eq!(ignored[0]["file"], "workspace/x.md");
    assert_eq!(
        ignored[0]["rule"],
        "workspace [lint.ignore] paths = \"workspace/**\""
    );
    assert_eq!(
        keys(ignored[0]),
        [
            "check",
            "file",
            "line",
            "message",
            "remediation",
            "rule",
            "source",
            "status",
            "type"
        ]
    );
}

#[test]
fn every_scope_is_reported_before_a_failure_ends_the_run_and_warnings_alone_succeed() {
    let failing = Fixture::new(&finding("workspace-check", "fail"), "");
    let ended = failing.run(&["api", "web", "--json"]);
    let events = ended.events(1, "two failing scopes");
    let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "started", "finding", "finished", "started", "finding", "finished"
        ]
    );
    assert_eq!(events[0]["label"], "repo: api");
    assert_eq!(events[3]["label"], "repo: web");
    assert!(matches!(ended.termination, Termination::Reported));

    let warning = Fixture::new(&finding("workspace-check", "warn"), "");
    let ended = warning.run(&["api", "web", "--json"]);
    ended.events(0, "two warning scopes");
    assert!(matches!(ended.termination, Termination::Success));
}

#[test]
fn a_refused_selection_ends_as_a_command_with_stdout_empty_and_one_error_line() {
    let f = Fixture::with(
        "main_branch = \"main\"\nenv_aliases = [\"api\", \"alpha\"]\n\n\
         [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n",
        "",
        |builder| {
            builder
                .seeded_project("api", &["alpha"])
                .seeded_project("web", &["api", "alpha"])
        },
    );
    for args in [
        &["a/b"][..],
        &[""],
        &["api", "--all"],
        &["ghost"],
        &["api"],
        &["--changed"],
    ] {
        for json in [false, true] {
            let mut full = args.to_vec();
            if json {
                full.push("--json");
            }
            let ended = f.run(&full);
            let subject = format!("lint {full:?}");
            assert!(
                matches!(ended.termination, Termination::Command(_)),
                "{subject}: {:?}",
                ended.termination
            );
            assert_eq!(ended.termination.exit_code(), 1, "{subject}");
            assert_eq!(ended.stdout, "", "{subject}: stdout");
            let diagnostic = ended.termination.diagnostic().expect("a diagnostic");
            assert_eq!(diagnostic.lines().count(), 1, "{subject}: {diagnostic}");
            assert!(diagnostic.starts_with("error: "), "{subject}: {diagnostic}");
        }
    }
}

#[test]
fn a_configuration_that_does_not_parse_ends_as_a_config_failure() {
    let f = Fixture::with("not = [valid\n", "", |builder| builder);

    let ended = f.run(&["--all"]);

    assert!(
        matches!(ended.termination, Termination::Config(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
}

#[test]
fn globs_that_match_nothing_write_one_line_and_succeed_under_json_too() {
    let f = Fixture::new("", "");

    for json in [false, true] {
        let mut args = vec!["zz*", "yy*"];
        if json {
            args.push("--json");
        }
        let ended = f.run(&args);
        ended.assert_success("no match");
        assert_eq!(ended.stdout, "No scope matched: zz* yy*\n");
    }
}

#[test]
fn the_human_report_puts_a_warning_footer_on_stdout_and_a_failing_one_on_stderr() {
    let warning = Fixture::new(&finding("workspace-check", "warn"), "");
    let ended = warning.run(&["alpha"]);
    ended.assert_success("a warning scope");
    assert!(
        ended.stdout.starts_with("lint scope: env: alpha\n"),
        "{}",
        ended.stdout
    );
    assert!(
        ended.stdout.contains("\n[project]\n  ! workspace-check\n"),
        "{}",
        ended.stdout
    );
    assert!(
        ended.stdout.ends_with("\n! 1 warn / 1 finding(s)\n"),
        "{}",
        ended.stdout
    );

    let failing = Fixture::new(&finding("workspace-check", "fail"), "");
    let ended = failing.run(&["alpha"]);
    ended.assert_reported_report("a failing scope");
    assert!(
        ended.stdout.contains("  ✗ workspace-check\n"),
        "{}",
        ended.stdout
    );
    assert!(!ended.stdout.contains("finding(s)"), "{}", ended.stdout);
    assert_eq!(ended.stderr, "\n✗ 1 fail / 0 warn / 1 finding(s)\n");
}

trait Reported {
    fn assert_reported_report(&self, subject: &str);
}

impl Reported for Ended {
    fn assert_reported_report(&self, subject: &str) {
        assert!(
            matches!(self.termination, Termination::Reported),
            "{subject}: {:?}",
            self.termination
        );
    }
}

/// A workspace whose one project `api` is cloned at `projects/api`, with the stand-in git recording.
fn changed_fixture(tail: &str) -> Fixture {
    let seed = CommitSpec {
        message: "seed".to_owned(),
        files: vec![("README".to_owned(), b"x\n".to_vec())],
        ..CommitSpec::default()
    };
    let f = Fixture::with(&format!("{CONFIG}{tail}"), "", |builder| {
        builder.remote("api", vec![seed]).project("api")
    });
    stand_in_git::record(&f.tree, "");
    f
}

fn in_api(f: &Fixture, args: &[&str]) -> Ended {
    let mut full = vec!["lint"];
    full.extend_from_slice(args);
    let api = fs::canonicalize(f.root.join("projects/api")).expect("the clone");
    InProcess::in_tree(&f.tree, &full).cwd(&api).run()
}

#[test]
fn an_empty_changed_scope_writes_its_header_and_its_notice_and_no_footer() {
    let f = changed_fixture("");

    let ended = in_api(&f, &["--changed"]);

    ended.assert_success("--changed without changes");
    assert_eq!(
        ended.stdout,
        "lint scope: changed (api)\nno lint checks are contributed by any installed extension\n"
    );
}

#[test]
fn a_changed_run_reads_git_through_four_calls_and_changes_no_file() {
    let f = changed_fixture("");
    fs::write(f.root.join("projects/api/README"), "edited\n").expect("an edit");
    let before = snapshot(&f.root.join("projects/api"));

    let ended = in_api(&f, &["--changed", "--json"]);
    ended.events(0, "--changed --json");

    for (_, args) in stand_in_git::calls(&f.tree, &f.root) {
        let words: Vec<&str> = args.split(' ').collect();
        let words: Vec<&str> = match words.as_slice() {
            ["--no-optional-locks", "-C", _, rest @ ..] => {
                [&["--no-optional-locks"][..], rest].concat()
            }
            ["-C", _, rest @ ..] => rest.to_vec(),
            _ => words,
        };
        let allowed = words.first() == Some(&"rev-parse")
            || words.starts_with(&["--no-optional-locks", "status"])
            || words.starts_with(&["diff", "--name-only"])
            || words.first() == Some(&"check-ignore");
        assert!(allowed, "git {args}");
    }
    assert_eq!(snapshot(&f.root.join("projects/api")), before);
    assert!(!f.root.join("projects/api/.git/index.lock").exists());
}

/// The files below `dir` with their contents, but for the git directory's volatile parts.
fn snapshot(dir: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).expect("a directory").flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push((path.clone(), fs::read(&path).unwrap_or_default()));
            }
        }
    }
    files.sort();
    files
}

#[test]
fn the_command_records_the_env_it_targets_even_when_it_refuses() {
    let f = Fixture::new("", "");

    let selected = f.run(&["alpha"]);
    assert_eq!(
        selected.command_attributes,
        [(ENV_ATTRIBUTE, "alpha".to_owned())]
    );

    let refused = f.run(&["alpha/x"]);
    assert!(matches!(refused.termination, Termination::Command(_)));
    assert_eq!(
        refused.command_attributes,
        [(ENV_ATTRIBUTE, "alpha".to_owned())]
    );
}

#[test]
fn an_environment_directory_that_cannot_be_listed_ends_the_run_as_an_internal_failure() {
    let f = Fixture::new("", "");
    let alpha = f.root.join("alpha");
    let mode = |mode| fs::set_permissions(&alpha, fs::Permissions::from_mode(mode));
    mode(0o000).expect("a mode");
    if fs::read_dir(&alpha).is_ok() {
        // This user may read any directory.
        mode(0o755).expect("the mode restored");
        return;
    }

    let ended = f.run(&["--all"]);
    mode(0o755).expect("the mode restored");

    assert!(
        matches!(ended.termination, Termination::Internal(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    assert_eq!(ended.stderr, "");
    let diagnostic = ended.termination.diagnostic().expect("a diagnostic");
    assert_eq!(diagnostic.lines().count(), 1, "{diagnostic}");
    assert!(diagnostic.starts_with("error: "), "{diagnostic}");
}
