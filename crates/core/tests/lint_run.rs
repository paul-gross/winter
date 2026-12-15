//! `lint::run` over fixture workspaces: the events of each scope in resolution order, the counts, the refusal
//! order, the ending through the sink, and that nothing is written. Every script prints and exits.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;

use winter_workspace_core::{
    Diagnostics, Interrupts, Level, LintEnd, LintError, LintEvent, LintRequest, LintScopeError,
    Log, NoTrace, OsFiles, OsPrograms, OsProviderHost, PinPorts, ProcessEnv, Summary, Termination,
    run_lint,
};
use winter_workspace_test_support::{CommitSpec, TempTree, WorkspaceBuilder, snapshot_outside_git};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::RefusingHttp;

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n";

/// The workspace's lint script.
const LINT: &str = "\n[lint]\nscripts = \"workspace.sh\"\n";

/// A standalone repository `ext` whose manifest carries the prefix `px` and one lint script.
const EXTENSION: &str = "\n[[standalone_repository]]\nname = \"ext\"\n";

const QUIET: Log = Log {
    threshold: Level::Info,
    switched: false,
};

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    cwd: PathBuf,
    env: ProcessEnv,
    host: OsProviderHost<'static>,
}

/// What the sink saw, one line per event.
type Seen = RefCell<Vec<String>>;

impl Fixture {
    /// Environments `alpha` and `beta` holding worktrees of `api` and `web`, and the lint script `workspace.sh`.
    fn new(script: &str) -> Self {
        Self::with(&format!("{CONFIG}{LINT}"), script, |builder| {
            builder
                .seeded_project("api", &["alpha", "beta"])
                .seeded_project("web", &["alpha", "beta"])
        })
    }

    /// [`Fixture::new`] with the adopted standalone `ext`, its manifest carrying `prefix = 'px'` and `lint`
    /// naming `check.sh`, which runs `body`, and `config_tail` after the configuration.
    fn extended(workspace: &str, extension: &str, config_tail: &str) -> Self {
        let f = Self::with(
            &format!("{CONFIG}{EXTENSION}{LINT}{config_tail}"),
            workspace,
            |builder| {
                builder
                    .seeded_project("api", &["alpha", "beta"])
                    .seeded_project("web", &["alpha", "beta"])
            },
        );
        f.manifest("prefix = 'px'\nlint = ['check.sh']\n");
        f.script("ext/check.sh", extension);
        f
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
        let f = Self {
            tree,
            cwd: root.clone(),
            root,
            env,
            host,
        };
        f.script("workspace.sh", script);
        f
    }

    /// An executable `/bin/sh` script at `path`, relative to the root.
    fn script(&self, path: &str, body: &str) {
        self.tree
            .executable(&self.root.join(path), &format!("#!/bin/sh\n{body}\n"))
            .expect("a script");
    }

    fn manifest(&self, body: &str) {
        fs::create_dir_all(self.root.join("ext")).expect("the extension directory");
        fs::write(self.root.join("ext/winter-ext.toml"), body).expect("a manifest");
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
        fs::write(path, content).expect("a file");
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).expect("a file")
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
            &self.cwd,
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
        LintEvent::Finding(finding) => format!(
            "finding {}/{} {:?}",
            finding.source, finding.check, finding.status
        ),
        LintEvent::Ignored(finding, rule) => format!(
            "ignored {}/{} {}",
            finding.source,
            finding.check,
            rule.label()
        ),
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

const ALPHA_EVENTS: [&str; 4] = [
    "started env: alpha",
    "finding project/workspace-check Warn",
    "finding px/ext-check Fail",
    "finished 5/2/1/1/0",
];

#[test]
fn a_scope_reports_its_own_findings_then_the_extensions_then_its_counts() {
    let f = Fixture::extended(
        &finding("workspace-check", "warn"),
        &finding("ext-check", "fail"),
        "",
    );
    let (end, seen) = f.seen(&named(&["alpha"]));
    assert!(completed(end));
    assert_eq!(seen, ALPHA_EVENTS);
}

#[test]
fn names_run_their_scopes_one_after_another_in_the_order_given() {
    let f = Fixture::extended(
        &finding("workspace-check", "warn"),
        &finding("ext-check", "fail"),
        "",
    );
    let (end, seen) = f.seen(&named(&["api", "web"]));
    assert!(completed(end));
    let block = |label: &str| {
        [
            format!("started {label}"),
            "finding project/workspace-check Warn".to_owned(),
            "finding px/ext-check Fail".to_owned(),
            "finished 5/2/1/1/0".to_owned(),
        ]
    };
    let expected: Vec<String> = block("repo: api")
        .into_iter()
        .chain(block("repo: web"))
        .collect();
    assert_eq!(seen, expected);
}

#[test]
fn a_warning_extension_finding_does_not_fail_the_run() {
    let f = Fixture::extended(
        &finding("workspace-check", "warn"),
        &finding("ext-check", "warn"),
        "",
    );
    let (end, seen) = f.seen(&named(&["alpha"]));
    assert!(!completed(end));
    assert_eq!(seen.last().map(String::as_str), Some("finished 5/2/0/2/0"));
}

#[test]
fn a_pass_finding_counts_in_the_total_alone() {
    let f = Fixture::new(&finding("one", "pass"));
    let (end, seen) = f.seen(&all());
    assert!(!completed(end));
    assert_eq!(seen.last().map(String::as_str), Some("finished 4/1/0/0/0"));
}

fn observe(to: &str) -> String {
    format!(
        "printf '%s' \"$WINTER_CLI\" > '{to}.cli'\nprintf '%s' \"$WINTER_LINT_PATHS\" > '{to}.paths'"
    )
}

#[test]
fn scripts_see_the_hosts_executable_and_the_scopes_paths_whatever_a_rule_covers() {
    let root_of = |f: &Fixture, name: &str| f.root.join(name).display().to_string();
    let f = Fixture::extended("", "", "");
    f.script("workspace.sh", &observe(&root_of(&f, "workspace")));
    f.script("ext/check.sh", &observe(&root_of(&f, "ext-seen")));
    let (end, plain) = f.seen(&named(&["alpha"]));
    assert!(!completed(end));
    let cli = f.root.join("never-started/winter").display().to_string();
    let paths = f.read("workspace.paths");
    assert_eq!(f.read("workspace.cli"), cli);
    assert_eq!(f.read("ext-seen.cli"), cli);
    assert_eq!(f.read("ext-seen.paths"), paths);
    assert_eq!(
        paths,
        ["alpha/api", "alpha/web"]
            .map(|dir| f.root.join(dir).display().to_string())
            .join("\n")
    );

    let covered = Fixture::extended("", "", "\n[lint.ignore]\npaths = '**'\n");
    covered.script("workspace.sh", &observe(&root_of(&covered, "workspace")));
    covered.script("ext/check.sh", &observe(&root_of(&covered, "ext-seen")));
    let (end, ruled) = covered.seen(&named(&["alpha"]));
    assert!(!completed(end));
    assert_eq!(
        covered.read("workspace.paths"),
        covered.read("ext-seen.paths")
    );
    assert_eq!(
        covered
            .read("workspace.paths")
            .replace(&covered.root.display().to_string(), ""),
        paths.replace(&f.root.display().to_string(), "")
    );
    assert_eq!(plain.last().map(String::as_str), Some("finished 5/0/0/0/0"));
    assert_eq!(
        ruled.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "started env: alpha",
            "finding core/lint-ignore Warn",
            "finished 5/1/0/1/0"
        ],
        "a rule that matches nothing is reported stale and changes nothing else"
    );
}

#[test]
fn adopt_extensions_none_leaves_the_extension_out() {
    let f = Fixture::extended(
        &finding("workspace-check", "warn"),
        &format!("echo x >> '{}/ran'", "$WINTER_WORKSPACE_DIR"),
        "",
    );
    let config = f.read(".winter/config.toml");
    f.write(
        ".winter/config.toml",
        &format!("adopt_extensions = \"none\"\n{config}"),
    );
    let (end, seen) = f.seen(&named(&["alpha"]));
    assert!(!completed(end));
    assert_eq!(seen.last().map(String::as_str), Some("finished 4/1/0/1/0"));
    assert!(!f.root.join("ran").exists(), "the extension's script ran");
}

#[test]
fn a_manifest_that_does_not_load_adds_a_failing_outcome_and_the_rest_still_report() {
    let f = Fixture::extended(&finding("workspace-check", "warn"), "", "");
    f.manifest("lint = ['check.sh']\n[provision]\n");
    let (end, seen) = f.seen(&named(&["alpha"]));
    assert!(completed(end));
    assert!(
        seen.contains(&"finding project/workspace-check Warn".to_owned()),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|line| line.ends_with("/manifest Fail")),
        "{seen:?}"
    );
    assert_eq!(seen.last().map(String::as_str), Some("finished 5/2/1/1/0"));
}

#[test]
fn a_changed_scope_with_no_changed_file_starts_finishes_in_zeros_and_runs_nothing() {
    let seed = CommitSpec {
        message: "seed".to_owned(),
        files: vec![("README".to_owned(), b"x\n".to_vec())],
        ..CommitSpec::default()
    };
    let mut f = Fixture::with(&format!("{CONFIG}{LINT}"), "", |builder| {
        builder.remote("api", vec![seed]).project("api")
    });
    f.script("workspace.sh", "echo x >> \"$WINTER_WORKSPACE_DIR/marker\"");
    f.cwd = fs::canonicalize(f.root.join("projects/api")).expect("the clone");
    let request = LintRequest {
        changed: true,
        ..LintRequest::default()
    };
    let (end, seen) = f.seen(&request);
    assert!(!completed(end));
    assert_eq!(seen, ["started changed (api)", "finished 0/0/0/0/0"]);
    assert!(!f.root.join("marker").exists(), "a program started");
}

#[test]
fn a_rule_that_matches_a_finding_ignores_it_after_the_findings_and_counts_it_apart() {
    let f = Fixture::extended(
        &format!(
            "{}\n{}",
            finding("workspace-check", "pass"),
            finding("workspace-other", "warn")
        ),
        "echo '{\"check\": \"ext-check\", \"status\": \"fail\", \"file\": \"ext/x.md\"}'",
        "\n[lint.ignore]\npaths = 'ext/**'\n",
    );
    let (end, seen) = f.seen(&all());
    assert!(!completed(end));
    assert_eq!(
        seen[1..],
        [
            "finding project/workspace-check Pass",
            "finding project/workspace-other Warn",
            "ignored px/ext-check workspace [lint.ignore] paths = \"ext/**\"",
            "finished 5/2/0/1/1"
        ]
    );
}

#[test]
fn an_extension_that_references_a_module_it_does_not_declare_or_none_installed_fails_the_check() {
    let f = Fixture::with(
        &format!("{CONFIG}{LINT}\n[[standalone_repository]]\nname = \"winter-bbb\"\n"),
        "",
        |builder| {
            builder
                .seeded_project("api", &["alpha"])
                .seeded_project("web", &["alpha"])
        },
    );
    f.write("winter-bbb/winter-ext.toml", "name = 'winter-bbb'\n");
    f.write("alpha/api/winter-ext.toml", "name = 'winter-aaa'\n");
    f.write(
        "alpha/api/guide.md",
        "winter-bbb:/a.md\nwinter-ghost:/b.md\n",
    );
    let found: RefCell<Vec<String>> = RefCell::default();
    let end = f.run(&named(&["alpha"]), &mut |event| {
        if let LintEvent::Finding(finding) = event
            && finding.check == "extractability"
        {
            found.borrow_mut().push(finding.message.clone());
        }
        Ok(())
    });
    assert!(completed(end));
    assert_eq!(
        found.into_inner(),
        [
            "`winter-aaa` references `winter-bbb` but does not declare it in `requires`",
            "`winter-aaa` references unknown / uninstalled module `winter-ghost`"
        ]
    );
}

#[test]
fn a_glob_that_matches_nothing_ends_with_the_names_as_given() {
    let f = Fixture::new(&finding("one", "pass"));
    let (end, seen) = f.seen(&named(&["zz*"]));
    match end.expect("a run") {
        LintEnd::NoMatch(names) => assert_eq!(names, ["zz*"]),
        other => panic!("not NoMatch: {other:?}"),
    }
    assert!(seen.is_empty());
}

#[test]
fn a_bad_name_is_refused_before_a_configuration_that_does_not_parse_is_read() {
    let f = Fixture::new(&finding("one", "pass"));
    f.write(".winter/config.toml", "this is = not [ toml\n");
    let (end, seen) = f.seen(&named(&["a/b"]));
    assert!(matches!(end, Err(LintError::Selection(_))), "{end:?}");
    assert!(seen.is_empty());
}

#[test]
fn a_configuration_that_does_not_parse_is_a_config_error() {
    let f = Fixture::new(&finding("one", "pass"));
    f.write(".winter/config.toml", "this is = not [ toml\n");
    let (end, seen) = f.seen(&all());
    assert!(matches!(end, Err(LintError::Config(_))), "{end:?}");
    assert!(seen.is_empty());
}

#[test]
fn every_scope_is_resolved_before_the_first_one_runs() {
    let f = Fixture::new("echo x >> \"$WINTER_WORKSPACE_DIR/ran\"");
    let (end, seen) = f.seen(&named(&["api", "ghost"]));
    match end {
        Err(LintError::Scope(LintScopeError::Unknown { name })) => assert_eq!(name, "ghost"),
        other => panic!("an unknown scope expected: {other:?}"),
    }
    assert!(seen.is_empty());
    assert!(
        !f.root.join("ran").exists(),
        "a program started before resolution ended"
    );
}

#[test]
fn an_err_of_the_first_started_ends_the_run_before_a_script_starts() {
    let f = Fixture::new("echo x >> \"$WINTER_WORKSPACE_DIR/ran\"");
    let end = f.run(&named(&["alpha", "beta"]), &mut |event| match event {
        LintEvent::Started(_) => Err(Termination::Aborted { interrupted: true }),
        _ => Ok(()),
    });
    assert!(matches!(
        end.expect("a run"),
        LintEnd::Stopped(Termination::Aborted { interrupted: true })
    ));
    assert!(!f.root.join("ran").exists(), "a script started");
}

#[test]
fn an_err_of_the_sink_stops_the_run_and_nothing_more_runs() {
    let f = Fixture::new(&format!(
        "echo x >> \"$WINTER_WORKSPACE_DIR/ran\"\n{}\n{}",
        finding("one", "pass"),
        finding("two", "pass")
    ));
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
        ["started env: alpha", "finding project/one Pass"]
    );
    assert_eq!(f.read("ran").lines().count(), 1, "a second scope started");
}

#[test]
fn runs_that_write_nothing_change_no_file_of_the_fixture() {
    let f = Fixture::extended(
        &finding("workspace-check", "warn"),
        &finding("ext-check", "fail"),
        "\n[lint.ignore]\npaths = 'ext/**'\n",
    );
    let before = snapshot_outside_git(f.tree.root());
    for request in [named(&["alpha", "beta"]), named(&["api", "web"]), all()] {
        let _ = f.seen(&request);
    }
    assert_eq!(snapshot_outside_git(f.tree.root()), before);
}
