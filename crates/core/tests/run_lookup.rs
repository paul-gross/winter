//! The run of one command entry, with real programs in an isolated tree.

use std::time::{Duration, Instant};

use winter_workspace_core::{
    EnvCommand, EnvError, EnvFormat, Exit, Interrupts, LookupError, LookupFailure, LookupRequest,
    OsPrograms, OutputFault, ProcessEnv, ResolutionError, Termination, run_lookup,
};
use winter_workspace_test_support::{PinnedEnv, TempTree};

/// A tree, the programs of its environment, and the interrupt state of the invocation.
struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    interrupts: Interrupts,
}

impl Fixture {
    fn new() -> Self {
        Self::with(|_| {})
    }

    /// A fixture whose snapshot is the pinned environment of its tree, as `change` leaves it.
    fn with(change: impl FnOnce(&mut PinnedEnv)) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let mut env = tree.env();
        change(&mut env);
        let programs = OsPrograms::new(
            &ProcessEnv::from_vars(
                env.variables()
                    .map(|(name, value)| (name.to_owned(), value.to_owned())),
            ),
            false,
        );
        Self {
            tree,
            programs,
            interrupts: Interrupts::new(),
        }
    }

    fn run(
        &self,
        entry: &EnvCommand,
        visible: &[(String, String)],
    ) -> Result<Vec<(String, String)>, LookupError> {
        let request = LookupRequest {
            band: "env.feature.vars",
            key: "TOKEN",
            entry,
            visible,
        };
        run_lookup(
            &self.programs,
            &self.interrupts,
            &self.tree.workspace_dir(),
            &request,
        )
    }

    /// The value a `raw` entry with `command` answers.
    fn value(&self, command: &str, shell: bool, visible: &[(String, String)]) -> String {
        let mut values = self
            .run(&entry(command, shell), visible)
            .unwrap_or_else(|error| panic!("{command:?}: {error:?}"));
        assert_eq!(values.len(), 1, "{command:?}");
        let (name, value) = values.remove(0);
        assert_eq!(name, "TOKEN", "{command:?}");
        value
    }

    fn failure(&self, command: &str) -> LookupFailure {
        self.run(&entry(command, false), &[])
            .expect_err("a failed lookup")
            .failure
    }
}

fn entry(command: &str, shell: bool) -> EnvCommand {
    EnvCommand {
        command: command.to_owned(),
        format: EnvFormat::Raw,
        shell,
        exports: None,
    }
}

fn pairs(variables: &[(&str, &str)]) -> Vec<(String, String)> {
    variables
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// The diagnostic of an invocation that ends on `error`.
fn diagnostic(error: LookupError) -> String {
    Termination::Env(Box::new(EnvError::Resolution(ResolutionError::Lookup(
        error,
    ))))
    .diagnostic()
    .expect("a diagnostic")
}

#[test]
fn a_raw_entry_answers_the_output_of_its_command() {
    let fixture = Fixture::new();

    assert_eq!(fixture.value("printf 'a value\\n'", false, &[]), "a value");
}

#[test]
fn a_value_is_one_argument_and_runs_nothing() {
    let fixture = Fixture::new();
    let calls = fixture.tree.root().join("calls/rm");
    // `bin/` of a tree is first on its pinned `PATH`.
    fixture
        .tree
        .executable(
            &fixture.tree.root().join("bin/rm"),
            &format!("#!/bin/sh\necho \"$@\" >> '{}'\n", calls.display()),
        )
        .expect("a stand-in");
    let visible = pairs(&[("A", "x y;rm")]);

    assert_eq!(
        fixture.value("printf '[%s]' \"${A}\"", false, &visible),
        "[x y;rm]"
    );
    assert!(!calls.exists());
}

#[test]
fn an_unquoted_reference_to_a_value_with_blanks_and_quotes_is_one_argument() {
    let fixture = Fixture::new();
    // Substituted before the split, the value would not tokenize.
    let visible = pairs(&[("A", "x \"y' z")]);

    assert_eq!(
        fixture.value("printf '[%s]' ${A}", false, &visible),
        "[x \"y' z]"
    );
}

#[test]
fn a_shell_entry_expands_the_variables_of_the_snapshot() {
    let fixture = Fixture::new();
    let home = fixture.tree.root().join("home");

    assert_eq!(
        fixture.value("echo \"$HOME\"", true, &[]),
        home.to_str().expect("a tree path")
    );
}

#[test]
fn the_child_sees_the_managed_names_of_the_scope_alone() {
    let fixture = Fixture::with(|env| {
        env.set("WINTER_ENV", "beta");
        env.set("WINTER_PORT_BASE", "9");
    });
    // The workspace scope has no port base of its own.
    let visible = pairs(&[
        ("WINTER_ENV", "workspace"),
        ("WINTER_ENV_INDEX", "0"),
        ("WINTER_WORKSPACE_PORT_BASE", "4000"),
        ("WINTER_SERVICE_PREFIX", "acme"),
    ]);

    assert_eq!(
        fixture.value(
            "echo \"$WINTER_ENV\"; printenv WINTER_PORT_BASE || echo unset",
            true,
            &visible
        ),
        "workspace\nunset"
    );
}

#[test]
fn the_child_runs_in_the_root_and_reads_an_empty_stdin() {
    let fixture = Fixture::new();
    let root = fixture.tree.workspace_dir();

    assert_eq!(
        fixture.value("pwd", false, &[]),
        root.to_str().expect("a tree path")
    );
    assert_eq!(fixture.value("sh -c 'cat; echo end'", false, &[]), "end");
}

#[test]
fn a_command_that_forms_no_words_is_not_run() {
    let fixture = Fixture::new();

    assert_eq!(fixture.failure("'unbalanced"), LookupFailure::Tokenize);
    assert_eq!(fixture.failure(""), LookupFailure::Empty);
}

#[test]
fn an_absent_program_is_a_start_failure_that_names_no_path() {
    let fixture = Fixture::new();

    for command in ["absent-program", "./absent-program"] {
        assert_eq!(
            fixture.failure(command),
            LookupFailure::Start {
                cause: "No such file or directory".to_owned()
            },
            "{command}"
        );
    }
}

#[test]
fn a_non_zero_exit_shows_the_root_the_code_and_the_trimmed_stderr() {
    let fixture = Fixture::new();
    let command = "sh -c 'echo no >&2; exit 3'";

    let error = fixture
        .run(&entry(command, false), &[])
        .expect_err("a failed lookup");

    assert_eq!(
        error.failure,
        LookupFailure::Exit {
            exit: Exit::Code(3),
            stderr: "no".to_owned()
        }
    );
    assert_eq!(
        diagnostic(error),
        format!(
            "error: env.feature.vars key 'TOKEN': command `{command}` failed\
             \n  cwd: {}\n  exit 3\n  stderr: no",
            fixture.tree.workspace_dir().display()
        )
    );
}

#[test]
fn output_that_is_not_of_the_format_is_its_fault_with_exit_0() {
    let fixture = Fixture::new();
    let entry = EnvCommand {
        format: EnvFormat::Json,
        ..entry("printf '[]'", false)
    };

    let error = fixture.run(&entry, &[]).expect_err("a failed lookup");

    assert_eq!(
        error.failure,
        LookupFailure::Output(OutputFault::JsonNotObject { found: "array" })
    );
    let diagnostic = diagnostic(error);
    assert!(diagnostic.ends_with("\n  exit 0"), "{diagnostic}");
}

#[test]
fn an_interrupt_noted_during_a_lookup_ends_it_as_interrupted() {
    let fixture = Fixture::new();
    let ready = fixture.tree.workspace_dir().join("ready");

    let (error, took) = std::thread::scope(|scope| {
        let noted = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready.exists() {
                assert!(Instant::now() < deadline, "the child is ready");
                std::thread::sleep(Duration::from_millis(5));
            }
            let at = Instant::now();
            fixture.interrupts.note();
            at
        });
        let error = fixture
            .run(&entry(": > ready; exec sleep 60", true), &[])
            .expect_err("an interrupted lookup");
        let returned = Instant::now();
        let at = noted.join().expect("the noting thread");
        (error, returned.saturating_duration_since(at))
    });

    assert_eq!(error.failure, LookupFailure::Interrupted);
    assert!(took < Duration::from_secs(2), "{took:?}");
}
