//! `lint::run` over fixture workspaces: the events of each scope in resolution order, the counts, the refusal
//! order, the ending through the sink, and that nothing is written. Every script prints and exits.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Diagnostics, Interrupts, Level, LintEnd, LintError, LintEvent, LintRequest, Log, NoTrace,
    OsFiles, OsPrograms, OsProviderHost, PinPorts, ProcessEnv, Summary, Termination, run_lint,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::RefusingHttp;

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\
    lint = \"ws.sh\"\n\n[[project_repository]]\nname = \"api\"\n";

const QUIET: Log = Log {
    threshold: Level::Info,
    switched: false,
};

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    env: ProcessEnv,
    host: OsProviderHost<'static>,
}

/// What the sink saw, one line per event.
type Seen = RefCell<Vec<String>>;

impl Fixture {
    fn new(script: &str) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(CONFIG)
            .seeded_project("api", &["alpha", "beta"])
            .build()
            .expect("a workspace")
            .root;
        tree.executable(&root.join("ws.sh"), &format!("#!/bin/sh\n{script}\n"))
            .expect("the lint script");
        let env = ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        let host = OsProviderHost::new(
            root.clone(),
            root.join("never-started/winter"),
            &RefusingHttp,
        );
        Self {
            tree,
            root,
            env,
            host,
        }
    }

    fn run(
        &self,
        request: &LintRequest,
        sink: &mut dyn FnMut(&LintEvent<'_>) -> Result<(), Termination>,
    ) -> Result<LintEnd, LintError> {
        let programs = OsPrograms::new(&self.env, false);
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: QUIET,
        };
        run_lint(
            &ports,
            &self.host,
            &Interrupts::new(),
            &self.env,
            &mut diagnostics,
            &self.root,
            request,
            &mut |event, _| sink(event),
        )
    }

    /// The run's end and one line per event.
    fn seen(&self, request: &LintRequest) -> (Result<LintEnd, LintError>, Vec<String>) {
        let seen: Seen = RefCell::default();
        let end = self.run(request, &mut |event| {
            seen.borrow_mut().push(describe(event));
            Ok(())
        });
        (end, seen.into_inner())
    }
}

fn describe(event: &LintEvent<'_>) -> String {
    match event {
        LintEvent::Started(resolved) => format!("started {}", resolved.label),
        LintEvent::Finding(finding) => format!("finding {} {:?}", finding.check, finding.status),
        LintEvent::Ignored(finding, rule) => format!("ignored {} {}", finding.check, rule.label()),
        LintEvent::Finished(summary) => format!("finished {}", counts(summary)),
    }
}

fn counts(summary: &Summary) -> String {
    format!(
        "{}/{}/{}/{}/{}",
        summary.contributors, summary.total, summary.fails, summary.warns, summary.ignored
    )
}

fn named(names: &[&str]) -> LintRequest {
    LintRequest {
        names: names.iter().map(|name| (*name).to_owned()).collect(),
        ..LintRequest::default()
    }
}

fn all() -> LintRequest {
    LintRequest {
        all: true,
        ..LintRequest::default()
    }
}

fn finding(check: &str, status: &str) -> String {
    format!("echo '{{\"check\": \"{check}\", \"status\": \"{status}\"}}'")
}

fn completed(end: Result<LintEnd, LintError>) -> bool {
    match end.expect("a run") {
        LintEnd::Completed { failed } => failed,
        other => panic!("not completed: {other:?}"),
    }
}

#[test]
fn a_scope_reports_started_its_findings_then_its_counts() {
    let f = Fixture::new(&format!(
        "{}\n{}\n{}",
        finding("one", "pass"),
        finding("two", "warn"),
        finding("three", "fail")
    ));
    let (end, seen) = f.seen(&all());
    assert!(completed(end));
    assert_eq!(seen.first().map(String::as_str), Some("started all envs"));
    assert_eq!(
        &seen[1..],
        [
            "finding one Pass",
            "finding two Warn",
            "finding three Fail",
            "finished 4/3/1/1/0"
        ]
    );
}

#[test]
fn warnings_and_passes_do_not_fail_the_run() {
    let f = Fixture::new(&format!(
        "{}\n{}",
        finding("one", "pass"),
        finding("two", "warn")
    ));
    let (end, seen) = f.seen(&all());
    assert!(!completed(end));
    assert_eq!(seen.last().map(String::as_str), Some("finished 4/2/0/1/0"));
}

#[test]
fn named_scopes_run_one_after_another_in_resolution_order() {
    let f = Fixture::new(&finding("one", "fail"));
    let (end, seen) = f.seen(&named(&["beta", "alpha"]));
    assert!(completed(end));
    let started: Vec<&str> = seen
        .iter()
        .filter(|line| line.starts_with("started"))
        .map(String::as_str)
        .collect();
    assert_eq!(started.len(), 2, "{seen:?}");
    assert_eq!(
        seen.iter()
            .map(|line| line.split(' ').next().expect("a word"))
            .collect::<Vec<_>>(),
        [
            "started", "finding", "finished", "started", "finding", "finished"
        ]
    );
}

#[test]
fn a_glob_that_matches_nothing_ends_with_the_names_as_given() {
    let f = Fixture::new(&finding("one", "pass"));
    let (end, seen) = f.seen(&named(&["zz*", "yy?"]));
    match end.expect("a run") {
        LintEnd::NoMatch(names) => assert_eq!(names, ["zz*", "yy?"]),
        other => panic!("not NoMatch: {other:?}"),
    }
    assert!(seen.is_empty());
}

#[test]
fn a_finding_a_rule_matches_is_ignored_and_counted() {
    let f = Fixture::new(
        "echo '{\"check\": \"big\", \"status\": \"fail\", \"file\": \"alpha/fixtures/a.md\"}'",
    );
    fs::create_dir_all(f.root.join("alpha")).expect("the project");
    fs::write(
        f.root.join("alpha/winter-ext.toml"),
        "name = 'alpha'\n[lint.ignore]\npaths = 'fixtures/**'\n",
    )
    .expect("the rule");
    let (end, seen) = f.seen(&named(&["alpha"]));
    let failed = completed(end);
    assert!(!failed, "{seen:?}");
    assert!(
        seen.iter()
            .any(|line| line.starts_with("ignored big alpha [lint.ignore]")),
        "{seen:?}"
    );
    assert!(!seen.iter().any(|line| line.starts_with("finding big")));
    assert_eq!(seen.last().map(String::as_str), Some("finished 4/0/0/0/1"));
}

#[test]
fn a_bad_name_is_refused_before_the_workspace_loads() {
    let tree = TempTree::new().expect("an isolated tree");
    let f = Fixture::new(&finding("one", "pass"));
    let mut bare = Fixture {
        root: tree.root().to_path_buf(),
        ..f
    };
    bare.tree = tree;
    let (end, seen) = bare.seen(&named(&["a/b"]));
    assert!(matches!(end, Err(LintError::Selection(_))), "{end:?}");
    assert!(seen.is_empty());
}

#[test]
fn a_workspace_that_does_not_load_is_a_config_error() {
    let tree = TempTree::new().expect("an isolated tree");
    let f = Fixture::new(&finding("one", "pass"));
    let bare = Fixture {
        root: tree.root().to_path_buf(),
        tree,
        ..f
    };
    let (end, seen) = bare.seen(&all());
    assert!(matches!(end, Err(LintError::Config(_))), "{end:?}");
    assert!(seen.is_empty());
}

#[test]
fn every_scope_is_resolved_before_the_first_one_runs() {
    let marker = |f: &Fixture| f.root.join("ran");
    let f = Fixture::new("");
    let script = format!("#!/bin/sh\necho x >> '{}'\n", marker(&f).display());
    f.tree
        .executable(&f.root.join("ws.sh"), &script)
        .expect("the lint script");
    let (end, seen) = f.seen(&named(&["alpha", "nope"]));
    assert!(matches!(end, Err(LintError::Scope(_))), "{end:?}");
    assert!(seen.is_empty());
    assert!(
        !marker(&f).exists(),
        "a program started before resolution ended"
    );
}

#[test]
fn an_err_of_the_sink_stops_the_run_and_nothing_more_runs() {
    let f = Fixture::new("");
    let marker = f.root.join("ran");
    let script = format!(
        "#!/bin/sh\necho x >> '{}'\n{}\n{}",
        marker.display(),
        finding("one", "pass"),
        finding("two", "pass")
    );
    f.tree
        .executable(&f.root.join("ws.sh"), &script)
        .expect("the lint script");
    let seen: Seen = RefCell::default();
    let end = f.run(&named(&["alpha", "beta"]), &mut |event| {
        seen.borrow_mut().push(describe(event));
        match event {
            LintEvent::Finding(finding) if finding.check == "one" => {
                Err(Termination::Aborted { interrupted: true })
            }
            _ => Ok(()),
        }
    });
    assert!(matches!(
        end.expect("a run"),
        LintEnd::Stopped(Termination::Aborted { interrupted: true })
    ));
    assert_eq!(
        seen.into_inner(),
        ["started env: alpha", "finding one Pass"]
            .iter()
            .map(|line| (*line).to_owned())
            .collect::<Vec<_>>()
    );
    let ran = fs::read_to_string(&marker).expect("the first scope's program");
    assert_eq!(ran.lines().count(), 1, "a second scope started");
}

#[test]
fn the_programs_see_the_hosts_executable_as_winter_cli() {
    let f = Fixture::new(
        "printf '{\"check\": \"cli\", \"status\": \"pass\", \"message\": \"%s\"}\\n' \"$WINTER_CLI\"",
    );
    let messages: RefCell<Vec<String>> = RefCell::default();
    let end = f.run(&all(), &mut |event| {
        if let LintEvent::Finding(finding) = event
            && finding.check == "cli"
        {
            messages.borrow_mut().push(finding.message.clone());
        }
        Ok(())
    });
    assert!(!completed(end));
    let expected = Path::new(&f.root).join("never-started/winter");
    assert_eq!(messages.into_inner(), [expected.display().to_string()]);
}

#[test]
fn a_run_changes_no_file_of_the_fixture() {
    let f = Fixture::new(&finding("one", "fail"));
    let before = snapshot(f.tree.root());
    let (end, _) = f.seen(&named(&["alpha", "beta"]));
    assert!(completed(end));
    assert_eq!(snapshot(f.tree.root()), before);
}
