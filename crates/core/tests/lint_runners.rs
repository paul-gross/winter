//! Direct lint runners, with bounded, pinned real-script fixtures.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Call, CheckStatus, Finished, LintCheckOutcome, LintFinding, LintScope, LintScopeKind, NoTrace,
    OsFiles, OsPrograms, PinPorts, ProcessEnv, RunPrograms, Workspace, load_workspace,
    resolve_extensions, run_extension_lint, run_workspace_lint,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder};

#[macro_use]
#[path = "support/contained.rs"]
mod contained;

struct Fixture {
    tree: TempTree,
    workspace: Workspace,
    programs: OsPrograms,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let tree = TempTree::new().expect("isolated tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(config)
            .build()
            .expect("workspace")
            .root;
        let workspace = load_workspace(&OsFiles, &root).expect("loaded workspace");
        let env = ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        let programs = OsPrograms::new(&env, false);
        Self {
            tree,
            workspace,
            programs,
        }
    }

    fn root(&self) -> &Path {
        &self.workspace.root
    }

    fn manifest(&self, source: &str, body: &str) {
        let directory = self.root().join(source);
        fs::create_dir_all(&directory).expect("extension directory");
        fs::write(directory.join("winter-ext.toml"), body).expect("manifest");
    }

    /// An executable `/bin/sh` script at `path`, relative to the root.
    fn script(&self, path: &str, body: &str) {
        self.tree
            .executable(&self.root().join(path), &format!("#!/bin/sh\n{body}\n"))
            .expect("executable script");
    }

    fn cli(&self) -> PathBuf {
        self.root().join("bin/winter")
    }

    fn workspace_lint(
        &self,
        programs: &dyn RunPrograms,
        scope: &LintScope,
    ) -> Option<LintCheckOutcome> {
        run_workspace_lint(&ports(programs), &self.workspace, &self.cli(), scope)
    }

    fn extension_lint(&self, scope: &LintScope) -> Vec<LintCheckOutcome> {
        let set = resolve_extensions(&OsFiles, &self.workspace);
        run_extension_lint(
            &ports(&self.programs),
            &self.workspace,
            &set,
            &self.cli(),
            scope,
        )
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root().join(path)).expect("observed file")
    }

    fn exists(&self, path: &str) -> bool {
        self.root().join(path).exists()
    }
}

fn ports(programs: &dyn RunPrograms) -> PinPorts<'_> {
    PinPorts {
        files: &OsFiles,
        writer: &OsFiles,
        programs,
        tracer: &NoTrace,
    }
}

fn all() -> LintScope {
    LintScope {
        kind: LintScopeKind::All,
        paths: Vec::new(),
    }
}

fn config(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("[[standalone_repository]]\nname = '{name}'\n"))
        .collect()
}

/// A script body that prints one passing finding with check `check`.
fn passes(check: &str) -> String {
    format!("echo '{{\"check\": \"{check}\", \"status\": \"pass\"}}'")
}

fn finding(
    source: &str,
    check: &str,
    status: CheckStatus,
    message: &str,
    remediation: Option<String>,
) -> LintFinding {
    LintFinding {
        source: source.into(),
        check: check.into(),
        status,
        message: message.into(),
        file: None,
        line: None,
        remediation,
    }
}

fn pass(source: &str, check: &str) -> LintFinding {
    finding(source, check, CheckStatus::Pass, "", None)
}

fn fail(source: &str, message: &str) -> LintFinding {
    finding(source, "lint", CheckStatus::Fail, message, None)
}

case!(
    a_failing_workspace_script_does_not_stop_the_next,
    workspace_order_fixture,
    {
        let f = Fixture::new("lint = ['first.sh', 'second.sh']\n");
        f.script(
            "first.sh",
            &format!("{}\necho bad >&2\nexit 1", passes("one")),
        );
        f.script("second.sh", &passes("two"));

        let outcome = f.workspace_lint(&f.programs, &all());

        assert_eq!(
            outcome,
            Some(LintCheckOutcome {
                source: "project".into(),
                findings: vec![
                    pass("project", "one"),
                    fail("project", "bad"),
                    pass("project", "two"),
                ],
            })
        );
    }
);

case!(
    scripts_observe_the_scope_and_their_context,
    observed_fixture,
    {
        let f = Fixture::new(&format!("lint = 'workspace.sh'\n{}", config(&["ext"])));
        let observe = |to: &str| {
            format!(
                "printf '%s|%s|%s|%s\\n' \"$WINTER_CLI\" \"$WINTER_LINT_SCOPE\" \"$PWD\" \"$WINTER_WORKSPACE_DIR\" > {to}\n\
             printf '%s' \"$WINTER_LINT_PATHS\" > {to}.paths\n\
             printf '%s|%s|%s|%s\\n' \"${{WINTER_EXT_DIR-unset}}\" \"${{WINTER_EXT_PREFIX-unset}}\" \"${{WINTER_EXT_CONFIG_DIR-unset}}\" \"${{WINTER_SERVICE_PREFIX-unset}}\" > {to}.ext"
            )
        };
        f.script("workspace.sh", &observe("workspace-seen"));
        f.manifest("ext", "prefix = 'px'\nlint = ['check.sh']\n");
        f.script("ext/check.sh", &observe("ext-seen"));
        let paths = vec![f.root().join("a"), f.root().join("b/c")];
        let scope = LintScope {
            kind: LintScopeKind::Changed,
            paths: paths.clone(),
        };

        let workspace = f.workspace_lint(&f.programs, &scope);
        let extensions = f.extension_lint(&scope);

        assert_eq!(
            workspace,
            Some(LintCheckOutcome {
                source: "project".into(),
                findings: Vec::new(),
            })
        );
        assert_eq!(
            extensions,
            [LintCheckOutcome {
                source: "px".into(),
                findings: Vec::new(),
            }]
        );
        let root = f.root().display().to_string();
        let common = format!("{}|changed|{root}|{root}\n", f.cli().display());
        let joined = format!("{}\n{}", paths[0].display(), paths[1].display());
        assert_eq!(f.read("workspace-seen"), common);
        assert_eq!(f.read("workspace-seen.paths"), joined);
        assert_eq!(f.read("workspace-seen.ext"), "unset|unset|unset|unset\n");
        assert_eq!(f.read("ext-seen"), common);
        assert_eq!(f.read("ext-seen.paths"), joined);
        assert_eq!(
            f.read("ext-seen.ext"),
            format!(
                "{root}/ext|px|{root}/.winter/config/ext|{}\n",
                f.workspace.config.service_prefix
            )
        );
    }
);

#[test]
fn a_workspace_without_lint_scripts_answers_none() {
    let f = Fixture::new("");

    assert_eq!(f.workspace_lint(&f.programs, &all()), None);
}

case!(silent_and_clean_extensions_stay_apart, clean_fixture, {
    let f = Fixture::new(&config(&["silent", "plain", "clean"]));
    f.manifest("silent", "[hooks]\n");
    fs::create_dir_all(f.root().join("plain")).expect("manifestless source");
    f.script("plain/check.sh", "touch plain-ran");
    f.manifest("clean", "lint = ['check.sh']\n");
    f.script("clean/check.sh", "exit 0");

    let outcomes = f.extension_lint(&all());

    assert_eq!(
        outcomes,
        [LintCheckOutcome {
            source: "clean".into(),
            findings: Vec::new(),
        }]
    );
    assert!(!f.exists("plain-ran"));
});

case!(
    a_failed_manifest_is_one_outcome_and_the_next_runs,
    manifest_fixture,
    {
        let f = Fixture::new(&config(&["broken", "next"]));
        f.manifest("broken", "lint = ['check.sh']\n[provision]\n");
        f.script("broken/check.sh", "touch broken-ran");
        f.manifest("next", "lint = ['check.sh']\n");
        f.script("next/check.sh", &passes("next"));

        let outcomes = f.extension_lint(&all());

        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        assert_eq!(outcomes[0].source, "broken");
        let [failure] = outcomes[0].findings.as_slice() else {
            panic!("one manifest finding: {outcomes:?}");
        };
        assert_eq!(failure.source, "broken");
        assert_eq!(failure.check, "manifest");
        assert_eq!(failure.status, CheckStatus::Fail);
        assert!(failure.message.contains("[provision]"), "{failure:?}");
        assert_eq!(
            outcomes[1],
            LintCheckOutcome {
                source: "next".into(),
                findings: vec![pass("next", "next")],
            }
        );
        assert!(!f.exists("broken-ran"));
    }
);

case!(
    no_adoption_runs_only_the_workspace_scripts,
    unadopted_fixture,
    {
        let f = Fixture::new(&format!(
            "adopt_extensions = 'none'\nlint = 'workspace.sh'\n{}",
            config(&["ext"])
        ));
        f.script("workspace.sh", &passes("workspace"));
        f.manifest("ext", "lint = ['check.sh']\n");
        f.script("ext/check.sh", "touch ext-ran");

        let workspace = f.workspace_lint(&f.programs, &all());
        let extensions = f.extension_lint(&all());

        assert_eq!(
            workspace,
            Some(LintCheckOutcome {
                source: "project".into(),
                findings: vec![pass("project", "workspace")],
            })
        );
        assert_eq!(extensions, []);
        assert!(!f.exists("ext-ran"));
    }
);

case!(
    refused_scripts_fail_alone_and_the_rest_run,
    refusal_fixture,
    {
        let f = Fixture::new(&config(&["ext"]));
        f.manifest(
            "ext",
            "prefix = 'px'\nlint = ['missing.sh', '../outside.sh', 'plain.sh', 'last.sh']\n",
        );
        f.script("outside.sh", "touch outside-ran");
        fs::write(
            f.root().join("ext/plain.sh"),
            "#!/bin/sh\ntouch plain-ran\n",
        )
        .expect("plain file");
        f.script("ext/last.sh", &passes("last"));

        let outcomes = f.extension_lint(&all());

        let resolved = |name: &str| {
            fs::canonicalize(f.root().join("ext"))
                .expect("source")
                .join(name)
        };
        let not_executable = resolved("plain.sh");
        assert_eq!(
            outcomes,
            [LintCheckOutcome {
                source: "px".into(),
                findings: vec![
                    fail(
                        "px",
                        &format!(
                            "lint script not found at {}",
                            resolved("missing.sh").display()
                        )
                    ),
                    fail(
                        "px",
                        "lint path `../outside.sh` escapes the extension directory"
                    ),
                    finding(
                        "px",
                        "lint",
                        CheckStatus::Fail,
                        &format!("lint script not executable: {}", not_executable.display()),
                        Some(format!("chmod +x {}", not_executable.display())),
                    ),
                    pass("px", "last"),
                ],
            }]
        );
        assert!(!f.exists("outside-ran"));
        assert!(!f.exists("plain-ran"));
    }
);

case!(
    refused_workspace_scripts_fail_alone_and_the_rest_run,
    workspace_refusal_fixture,
    {
        let f = Fixture::new("lint = ['../outside.sh', 'missing.sh', 'ok.sh']\n");
        f.script("ok.sh", &passes("ok"));

        let outcome = f.workspace_lint(&f.programs, &all());

        let missing = fs::canonicalize(f.root()).expect("root").join("missing.sh");
        assert_eq!(
            outcome,
            Some(LintCheckOutcome {
                source: "project".into(),
                findings: vec![
                    fail(
                        "project",
                        "lint path `../outside.sh` escapes the workspace directory"
                    ),
                    fail(
                        "project",
                        &format!("lint script not found at {}", missing.display())
                    ),
                    pass("project", "ok"),
                ],
            })
        );
    }
);

/// A program port whose every start fails.
struct Unstartable;
impl RunPrograms for Unstartable {
    fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
        Err(io::Error::other("exec format refused"))
    }
}

#[test]
fn a_script_that_cannot_start_is_one_fail_and_the_next_still_runs() {
    let f = Fixture::new("lint = ['first.sh', 'second.sh']\n");
    f.script("first.sh", "exit 0");
    f.script("second.sh", "exit 0");

    let outcome = f.workspace_lint(&Unstartable, &all());

    let started = |name: &str| {
        fail(
            "project",
            &format!(
                "lint script {} could not be started or did not run to completion: exec format refused",
                fs::canonicalize(f.root())
                    .expect("root")
                    .join(name)
                    .display()
            ),
        )
    };
    assert_eq!(
        outcome,
        Some(LintCheckOutcome {
            source: "project".into(),
            findings: vec![started("first.sh"), started("second.sh")],
        })
    );
}
