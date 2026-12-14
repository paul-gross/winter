//! The run of one leg of a provision handler, with real programs in an isolated tree.

use std::fs;
use winter_workspace_core::{
    ENV_ATTRIBUTE, EXIT_CODE_ATTRIBUTE, HANDLER_ATTRIBUTE, REPO_ATTRIBUTE,
};

use winter_workspace_core::{
    CommandTracer, Computed, Diagnostics, HandlerOutcome, Interrupts, Log, NoTrace, OsFiles,
    OsPrograms, PhaseScope, ProcessEnv, ProvisionAction, ProvisionEvent, ScopeEnv, Workspace,
    load_workspace, parse_handlers, run_leg,
};
use winter_workspace_test_support::TempTree;

#[path = "support/spans.rs"]
mod spans;
use spans::{Spans, traceparent};

/// A workspace that declares `web` and `api`, with the directory of each in the environment `alpha`.
struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let programs = OsPrograms::new(
            &ProcessEnv::from_vars(
                tree.env()
                    .variables()
                    .map(|(name, value)| (name.to_owned(), value.to_owned())),
            ),
            false,
        );
        for repo in ["web", "api"] {
            fs::create_dir_all(tree.workspace_dir().join("alpha").join(repo)).expect("a directory");
        }
        Self { tree, programs }
    }

    /// The workspace whose one handler holds the lines `handler`.
    fn workspace(&self, handler: &str) -> Workspace {
        let root = self.tree.workspace_dir();
        let projects: String = ["web", "api"]
            .iter()
            .map(|name| {
                format!(
                    "[[project_repository]]\nname = '{name}'\n\
                     url = 'https://fixture.invalid/{name}.git'\n"
                )
            })
            .collect();
        fs::create_dir_all(root.join(".winter")).expect(".winter/");
        fs::write(
            root.join(".winter/config.toml"),
            format!("{projects}[[provision.dependency]]\n{handler}"),
        )
        .expect("the configuration");
        load_workspace(&OsFiles, &root).expect("a workspace")
    }

    /// The `apply` leg of the handler of `handler` in the environment `alpha`, and what it sent.
    fn apply(&self, handler: &str, tracer: &dyn CommandTracer) -> (HandlerOutcome, Vec<Sent>) {
        let workspace = self.workspace(handler);
        let handler = parse_handlers(
            &workspace.config.provision,
            &workspace.config.project_repositories,
        )
        .expect("handlers")
        .remove(0);
        let mut sent = Vec::new();
        let mut err = Vec::new();
        let outcome = run_leg(
            &self.programs,
            tracer,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &workspace,
            &PhaseScope::Env("alpha".to_owned()),
            &handler,
            ProvisionAction::Apply,
            &Computed::Complete(ScopeEnv { vars: Vec::new() }),
            &Interrupts::new(),
            &mut |event, _| {
                match event {
                    ProvisionEvent::ExecutionOutputLine { line, .. } => {
                        sent.push(Sent::Line(line.clone()));
                    }
                    ProvisionEvent::ExecutionError { error, .. } => {
                        sent.push(Sent::Error(error.clone()));
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .expect("an outcome");
        (outcome, sent)
    }
}

/// The text a leg sent: a line of a command, or why a command could not start.
#[derive(Debug, PartialEq, Eq)]
enum Sent {
    Line(String),
    Error(String),
}

fn line(text: &str) -> Sent {
    Sent::Line(text.to_owned())
}

#[test]
fn each_command_is_a_fresh_shell_and_its_stderr_is_read_as_lines() {
    let fixture = Fixture::new();

    let (outcome, sent) = fixture.apply(
        "scope = 'feature-environment'\n\
         apply = ['export CARRIED=yes; cd web', 'echo \"${CARRIED:-unset} ${PWD##*/}\"', \
         'echo to-stderr >&2']\n",
        &NoTrace,
    );

    assert_eq!(sent, [line("unset alpha"), line("to-stderr")]);
    assert!(outcome.ok(), "{outcome:?}");
}

#[test]
fn a_working_directory_that_does_not_exist_is_a_command_that_cannot_start() {
    let fixture = Fixture::new();
    fs::remove_dir(fixture.tree.workspace_dir().join("alpha/web")).expect("removed");

    let spans = Spans::default();

    let (outcome, sent) = fixture.apply("scope = 'feature-worktree'\napply = 'echo ran'\n", &spans);

    let error = outcome.error.clone().expect("an error");
    assert!(error.starts_with("provision command — "), "{error}");
    // `api`, which follows `web`, is not attempted.
    assert_eq!(sent, [Sent::Error(error)]);
    assert!(outcome.runs.is_empty(), "{outcome:?}");
    assert_eq!(
        *spans.1.lock().expect("the failed spans"),
        [(0, "RepoError".to_owned())]
    );
    let opened = spans.0.lock().expect("the spans");
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(
        opened[0]
            .1
            .iter()
            .all(|(key, _)| key != EXIT_CODE_ATTRIBUTE),
        "{opened:?}"
    );
}

#[test]
fn each_working_directory_has_one_span_whose_context_its_commands_continue() {
    let fixture = Fixture::new();
    let spans = Spans::default();

    let (outcome, sent) = fixture.apply(
        "scope = 'feature-worktree'\n\
         apply = ['echo \"$TRACEPARENT\"', 'test \"${PWD##*/}\" != web']\n",
        &spans,
    );

    let span = |repo: &str, exit: &str| {
        let attributes = [
            (HANDLER_ATTRIBUTE, "project/dependency[feature-worktree]"),
            (ENV_ATTRIBUTE, "alpha"),
            (REPO_ATTRIBUTE, repo),
            (EXIT_CODE_ATTRIBUTE, exit),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()));
        ("provision handler apply".to_owned(), attributes.to_vec())
    };
    assert_eq!(
        *spans.0.lock().expect("the spans"),
        [span("web", "1"), span("api", "0")]
    );
    assert_eq!(
        *spans.1.lock().expect("the failed spans"),
        [(0, "RepoError".to_owned())]
    );
    assert_eq!(sent, [line(&traceparent(0)), line(&traceparent(1))]);
    assert_eq!(
        outcome.runs.iter().map(|run| run.exit).collect::<Vec<_>>(),
        [1, 0]
    );
}
