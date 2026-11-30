//! The run of a provision plan: the launch of one handler's commands, and how each handler and each phase
//! ended, with why a phase ended before its plan did.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use crate::config_model::Workspace;
use crate::diagnostics::Diagnostics;
use crate::git::REPO_ERROR_TYPE;
use crate::programs::{Call, Exit, Group, Program, RunPrograms, Stdin};
use crate::provision::events::{ProvisionEvent, ProvisionSink};
use crate::provision::plan::PhaseScope;
use crate::provision::{Action, Handler, HandlerScope, Stage};
use crate::scope_env::{Computed, launch_environment};
use crate::termination::{EnvError, Termination};
use crate::trace::{CommandTracer, OperationSpan, TRACEPARENT, TRACESTATE};

/// How a phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Aborted,
    Error,
}

/// How one phase of a run ended.
#[derive(Debug)]
pub struct PhaseOutcome {
    pub scope: PhaseScope,
    pub status: Status,
    /// `Some` exactly when `status` is [`Status::Aborted`].
    pub aborted_at: Option<Stage>,
    /// Why the phase ended before its plan did.
    pub stop: Option<Stop>,
    /// The acting steps that never started a command, in plan order.
    pub not_attempted: Vec<StepRef>,
}

/// One handler of a plan, as an outcome names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRef {
    pub stage: Stage,
    pub label: String,
    pub name: Option<String>,
}

/// Why a phase ended before its plan did.
#[derive(Debug)]
pub enum Stop {
    Precondition(Precondition),
    Interrupted,
    NotAttempted(NotAttempted),
}

/// Something a phase needs that is not there.
#[derive(Debug)]
pub enum Precondition {
    /// `path`, `<root>/<env>`, is not a directory.
    EnvMissing { env: String, path: PathBuf },
    /// `path`, the worktree a handler's `project` names, is not a directory.
    ProjectWorktreeMissing {
        label: String,
        name: Option<String>,
        project: String,
        path: PathBuf,
    },
    /// The variables of the scope could not be computed. An interrupted computation is no precondition.
    Scope { scope: String, error: Box<EnvError> },
}

/// Why a phase was not attempted at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotAttempted {
    /// The Workspace phase did not end [`Status::Ok`].
    WorkspacePhase,
    /// An earlier phase, that of `scope`, stopped on a precondition.
    EarlierPrecondition {
        scope: String,
    },
    Interrupted,
}

/// How one leg of a handler ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerOutcome {
    pub stage: Stage,
    pub scope: HandlerScope,
    pub label: String,
    pub name: Option<String>,
    /// The leg.
    pub action: Action,
    /// The summary of the service check made for the leg's stage.
    pub service_check: Option<String>,
    /// One per working directory that ran, in order.
    pub runs: Vec<CwdRun>,
    /// A command that could not start.
    pub error: Option<String>,
}

/// How the commands of one working directory exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdRun {
    pub cwd: PathBuf,
    /// Negative when a signal ended the command.
    pub exit: i32,
}

impl HandlerOutcome {
    /// No command failed to start, and every working directory that ran exited 0.
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.runs.iter().all(|run| run.exit == 0)
    }
}

/// A directory a handler runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkingDirectory {
    pub(crate) path: PathBuf,
    /// The project repository whose directory it is, when it is one's.
    pub(crate) repo: Option<String>,
}

/// The directories `handler` runs in under `scope`, in the order it runs in them: the root for a workspace
/// handler; the environment, or its `project` directory, for a feature-environment handler; the directory of
/// every declared project repository in the environment, in declaration order, for a feature-worktree handler.
/// A handler of a feature scope has none under [`PhaseScope::Workspace`]. Nothing is looked at on disk.
pub(crate) fn working_directories(
    workspace: &Workspace,
    scope: &PhaseScope,
    handler: &Handler,
) -> Vec<WorkingDirectory> {
    let directory = |path: PathBuf, repo: Option<&str>| WorkingDirectory {
        path,
        repo: repo.map(str::to_owned),
    };
    let env = match (handler.scope, scope) {
        (HandlerScope::Workspace, _) => return vec![directory(workspace.root.clone(), None)],
        (_, PhaseScope::Workspace) => return Vec::new(),
        (_, PhaseScope::Env(env)) => workspace.root.join(env),
    };
    match (handler.scope, handler.project.as_deref()) {
        (HandlerScope::Worktree, _) => workspace
            .config
            .project_repositories
            .iter()
            .map(|project| {
                let name = project.common.name.as_str();
                directory(env.join(name), Some(name))
            })
            .collect(),
        (_, Some(project)) => vec![directory(env.join(project), Some(project))],
        (_, None) => vec![directory(env, None)],
    }
}

/// Runs the commands `handler` declares for `action` in each of its [`working_directories`], one shell per
/// command, under the variables of `computed`. In each directory the first command that does not exit 0 ends
/// the run of that directory, and the next directory still runs. A command that cannot start ends the leg: it
/// is reported as [`ProvisionEvent::ExecutionError`] and held in [`HandlerOutcome::error`]. Each directory has
/// one operation span, whose context its commands continue.
///
/// The answer holds no service check, and no [`ProvisionEvent::HandlerResult`] is sent: both are the caller's.
///
/// The error is that of a `sink` that refused an event, and it is the only one. Nothing is sent after the
/// refusal and no later command or directory starts; a command already running is read to its end.
///
/// Precondition: `scope` is that of `handler`, [`PhaseScope::Workspace`] for a workspace handler and
/// [`PhaseScope::Env`] otherwise, and `computed` is its variables. `handler` declares commands for `action`;
/// for an action it does not declare, nothing runs and nothing is sent.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a separate input of the leg, and no two travel together elsewhere"
)]
pub fn run_leg(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    scope: &PhaseScope,
    handler: &Handler,
    action: Action,
    computed: &Computed,
    sink: &mut ProvisionSink<'_>,
) -> Result<HandlerOutcome, Termination> {
    let label = handler.label();
    let mut outcome = HandlerOutcome {
        stage: handler.stage,
        scope: handler.scope,
        label: label.clone(),
        name: handler.name.clone(),
        action,
        service_check: None,
        runs: Vec::new(),
        error: None,
    };
    let commands = match action {
        Action::Apply => Some(&handler.apply),
        Action::Destroy => handler.destroy.as_ref(),
        Action::Reset => handler.reset.as_ref(),
        Action::Clean => handler.clean.as_ref(),
    };
    let Some(commands) = commands else {
        return Ok(outcome);
    };
    let span_name = match action {
        Action::Apply => "provision handler apply",
        Action::Destroy => "provision handler destroy",
        Action::Reset => "provision handler reset",
        Action::Clean => "provision handler clean",
    };

    for directory in working_directories(workspace, scope, handler) {
        let mut attributes = vec![("winter.handler", label.as_str())];
        if handler.scope != HandlerScope::Workspace
            && let PhaseScope::Env(env) = scope
        {
            attributes.push(("winter.env", env));
        }
        if let Some(repo) = &directory.repo {
            attributes.push(("winter.repo", repo));
        }
        let mut span = tracer.operation(span_name, &attributes);
        let environment = HandlerEnvironment::new(&workspace.root, computed, span.as_ref());
        let env = environment.overlay();
        let remove = environment.removed();

        sink(
            &ProvisionEvent::ExecutionStarted {
                label: label.clone(),
                action,
                cwd: directory.path.clone(),
            },
            diagnostics,
        )?;
        let mut exit = None;
        for command in commands {
            let args = [OsStr::new(command)];
            let call = Call {
                program: Program::Shell,
                args: &args,
                cwd: &directory.path,
                timeout: None,
                env: &env,
                remove: &remove,
                stdin: Stdin::Inherit,
                group: Group::Inherit,
                interrupts: None,
            };
            match stream_command(programs, &call, &label, diagnostics, sink)? {
                Ok(ended) => exit = Some(ended.number()),
                Err(cause) => {
                    let error = format!("provision command — {cause}");
                    span.failed(REPO_ERROR_TYPE);
                    sink(
                        &ProvisionEvent::ExecutionError {
                            label: label.clone(),
                            error: error.clone(),
                        },
                        diagnostics,
                    )?;
                    outcome.error = Some(error);
                    return Ok(outcome);
                }
            }
            if exit != Some(0) {
                break;
            }
        }
        // No command list of a parsed handler is empty.
        let Some(exit) = exit else {
            continue;
        };
        span.set_attribute("winter.exit_code", &exit.to_string());
        if exit != 0 {
            span.failed(REPO_ERROR_TYPE);
        }
        outcome.runs.push(CwdRun {
            cwd: directory.path,
            exit,
        });
        sink(
            &ProvisionEvent::ExecutionCompleted {
                label: label.clone(),
                action,
                exit,
            },
            diagnostics,
        )?;
    }
    Ok(outcome)
}

/// Runs `call` and sends each line it writes to `sink`. The outer error is that of a `sink` that refused a
/// line, after which no line is sent; the program port cannot end a stream early, so the rest is read and
/// dropped. The inner error is that of a program that cannot be started or waited for.
fn stream_command(
    programs: &dyn RunPrograms,
    call: &Call<'_>,
    label: &str,
    diagnostics: &mut Diagnostics<'_>,
    sink: &mut ProvisionSink<'_>,
) -> Result<io::Result<Exit>, Termination> {
    let mut refused = None;
    let ended = programs.stream(call, &mut |line| {
        if refused.is_none() {
            let event = ProvisionEvent::ExecutionOutputLine {
                label: label.to_owned(),
                line: String::from_utf8_lossy(line).into_owned(),
            };
            refused = sink(&event, diagnostics).err();
        }
    });
    match refused {
        Some(termination) => Err(termination),
        None => Ok(ended),
    }
}

/// How the environment of the handler commands of one working directory differs from that of the invocation:
/// the names taken out first, then the variables laid over.
struct HandlerEnvironment {
    remove: Vec<&'static str>,
    /// Laid in order, so a later name wins over an earlier one.
    env: Vec<(String, OsString)>,
}

impl HandlerEnvironment {
    /// The launch environment of `computed`, then the extension names of the workspace at `root`, then the
    /// trace context of `span`. Without a context, `TRACEPARENT` and `TRACESTATE` are left as they stand.
    fn new(root: &Path, computed: &Computed, span: &dyn OperationSpan) -> Self {
        let launch = launch_environment(computed);
        let mut remove = launch.remove;
        let mut env: Vec<(String, OsString)> = launch
            .env
            .into_iter()
            .map(|(name, value)| (name, value.into()))
            .collect();
        env.extend([
            ("WINTER_WORKSPACE_DIR".to_owned(), root.into()),
            ("WINTER_EXT_DIR".to_owned(), root.into()),
            ("WINTER_EXT_PREFIX".to_owned(), "project".into()),
            (
                "WINTER_EXT_CONFIG_DIR".to_owned(),
                root.join(".winter/config").into(),
            ),
        ]);
        if let Some((traceparent, tracestate)) = span.child_context() {
            env.push((TRACEPARENT.to_owned(), traceparent.into()));
            match tracestate {
                Some(tracestate) => env.push((TRACESTATE.to_owned(), tracestate.into())),
                // A state from the snapshot or from a band belongs to another parent.
                None => {
                    env.retain(|(name, _)| name != TRACESTATE);
                    remove.push(TRACESTATE);
                }
            }
        }
        Self { remove, env }
    }

    fn overlay(&self) -> Vec<(&OsStr, &OsStr)> {
        self.env
            .iter()
            .map(|(name, value)| (OsStr::new(name), value.as_os_str()))
            .collect()
    }

    fn removed(&self) -> Vec<&OsStr> {
        self.remove.iter().map(OsStr::new).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::config_load;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::ProcessEnv;
    use crate::programs::{Finished, OsPrograms};
    use crate::provision::parse_handlers;
    use crate::scope_env::resolve::ScopeEnv;
    use crate::trace::{NoTrace, TraceLog};

    /// Two projects, declared out of the order of their names.
    const CONFIG: &str = "[[project_repository]]\nname = \"web\"\n\
        url = \"https://fixture.invalid/web.git\"\n\
        [[project_repository]]\nname = \"api\"\nurl = \"https://fixture.invalid/api.git\"\n";

    fn workspace() -> Workspace {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", CONFIG.as_bytes());
        config_load::load(&files, Path::new("/ws")).expect("a workspace")
    }

    /// The handler that the lines `lines` of a `[[provision.dependency]]` entry declare.
    fn handler(lines: &str) -> Handler {
        let text = format!("{CONFIG}[[provision.dependency]]\n{lines}");
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", text.as_bytes());
        let config = config_load::load(&files, Path::new("/ws"))
            .expect("a workspace")
            .config;
        parse_handlers(&config.provision, &config.project_repositories)
            .expect("handlers")
            .remove(0)
    }

    fn two_commands(scope: &str) -> Handler {
        handler(&format!(
            "scope = \"{scope}\"\napply = [\"first\", \"second\"]\n"
        ))
    }

    fn env() -> PhaseScope {
        PhaseScope::Env("alpha".to_owned())
    }

    fn computed(vars: &[(&str, &str)]) -> Computed {
        Computed::Complete(ScopeEnv {
            vars: vars
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        })
    }

    /// One call of [`Recording::stream`], held by value.
    #[derive(Debug, Clone)]
    struct Started {
        program: Program,
        args: Vec<OsString>,
        cwd: PathBuf,
        env: Vec<(OsString, OsString)>,
        remove: Vec<OsString>,
        stdin: Stdin,
        group: Group,
        unbounded: bool,
    }

    impl Started {
        /// The environment a child of the call receives in an invocation with the environment `snapshot`.
        fn composed(&self, snapshot: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
            let snapshot = ProcessEnv::from_vars(
                snapshot
                    .iter()
                    .map(|&(name, value)| (name.into(), value.into())),
            );
            let args: Vec<&OsStr> = self.args.iter().map(OsString::as_os_str).collect();
            let env: Vec<(&OsStr, &OsStr)> = self
                .env
                .iter()
                .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
                .collect();
            let remove: Vec<&OsStr> = self.remove.iter().map(OsString::as_os_str).collect();
            OsPrograms::new(&snapshot, false).composed(&Call {
                program: self.program,
                args: &args,
                cwd: &self.cwd,
                timeout: None,
                env: &env,
                remove: &remove,
                stdin: self.stdin,
                group: self.group,
                interrupts: None,
            })
        }
    }

    /// A program port that records each streamed call and starts nothing. Each call writes one line, its
    /// command.
    #[derive(Default)]
    struct Recording {
        calls: Mutex<Vec<Started>>,
        /// The exit of a command in a directory, 0 when not listed.
        exits: Vec<(&'static str, &'static str, i32)>,
        /// The directory in which nothing can start.
        cannot_start_in: Option<&'static str>,
    }

    impl Recording {
        fn calls(&self) -> Vec<Started> {
            self.calls.lock().expect("the calls").clone()
        }

        /// The directory and the command of each call.
        fn starts(&self) -> Vec<(String, String)> {
            self.calls()
                .iter()
                .map(|call| {
                    (
                        call.cwd.display().to_string(),
                        call.args[0].to_string_lossy().into_owned(),
                    )
                })
                .collect()
        }
    }

    impl RunPrograms for Recording {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            panic!("a handler command is streamed");
        }

        fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> io::Result<Exit> {
            self.calls.lock().expect("the calls").push(Started {
                program: call.program,
                args: call.args.iter().map(|&arg| arg.to_owned()).collect(),
                cwd: call.cwd.to_owned(),
                env: call
                    .env
                    .iter()
                    .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                    .collect(),
                remove: call.remove.iter().map(|&name| name.to_owned()).collect(),
                stdin: call.stdin,
                group: call.group,
                unbounded: call.timeout.is_none() && call.interrupts.is_none(),
            });
            if self
                .cannot_start_in
                .is_some_and(|cwd| call.cwd == Path::new(cwd))
            {
                return Err(io::Error::other("no such directory"));
            }
            line(call.args[0].as_encoded_bytes());
            let exit = self
                .exits
                .iter()
                .find(|(cwd, command, _)| call.cwd == Path::new(cwd) && call.args[0] == *command)
                .map_or(0, |&(_, _, exit)| exit);
            Ok(Exit::Code(exit))
        }
    }

    /// A tracer whose operation spans answer one context.
    struct Context(Option<&'static str>);

    struct ContextSpan(Option<&'static str>);

    impl OperationSpan for ContextSpan {
        fn failed(&mut self, _: &'static str) {}

        fn child_context(&self) -> Option<(String, Option<String>)> {
            Some(("span-parent".to_owned(), self.0.map(str::to_owned)))
        }
    }

    impl CommandTracer for Context {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn operation(
            &self,
            _: &'static str,
            _: &[(&'static str, &str)],
        ) -> Box<dyn OperationSpan + '_> {
            Box::new(ContextSpan(self.0))
        }
    }

    /// The leg of `handler` under `scope`, and the events it sent as their NDJSON lines. The sink refuses the
    /// first event of the type `refuse`.
    fn leg(
        programs: &Recording,
        tracer: &dyn CommandTracer,
        scope: &PhaseScope,
        handler: &Handler,
        action: Action,
        computed: &Computed,
        refuse: Option<&str>,
    ) -> (Result<HandlerOutcome, Termination>, Vec<String>) {
        let mut events = Vec::new();
        let mut err = Vec::new();
        let outcome = run_leg(
            programs,
            tracer,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &workspace(),
            scope,
            handler,
            action,
            computed,
            &mut |event, _| {
                let line = crate::provision::events::json(event);
                let refused = refuse.is_some_and(|kind| line["type"] == kind);
                events.push(line.to_string());
                if refused {
                    Err(Termination::BrokenPipe)
                } else {
                    Ok(())
                }
            },
        );
        (outcome, events)
    }

    fn applied(
        programs: &Recording,
        scope: &PhaseScope,
        handler: &Handler,
    ) -> (HandlerOutcome, Vec<String>) {
        let (outcome, events) = leg(
            programs,
            &NoTrace,
            scope,
            handler,
            Action::Apply,
            &computed(&[]),
            None,
        );
        (outcome.expect("an outcome"), events)
    }

    fn types(events: &[String]) -> Vec<String> {
        events
            .iter()
            .map(|line| {
                let event: serde_json::Value = serde_json::from_str(line).expect("JSON");
                event["type"].as_str().expect("a type").to_owned()
            })
            .collect()
    }

    fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|&(a, b)| (a.to_owned(), b.to_owned()))
            .collect()
    }

    fn run_of(cwd: &str, exit: i32) -> CwdRun {
        CwdRun {
            cwd: PathBuf::from(cwd),
            exit,
        }
    }

    #[test]
    fn each_command_is_one_shell_started_in_order_in_each_working_directory() {
        let programs = Recording::default();
        let handler = two_commands("feature-worktree");

        let (outcome, events) = applied(&programs, &env(), &handler);

        assert_eq!(
            programs.starts(),
            owned(&[
                ("/ws/alpha/web", "first"),
                ("/ws/alpha/web", "second"),
                ("/ws/alpha/api", "first"),
                ("/ws/alpha/api", "second"),
            ])
        );
        for call in programs.calls() {
            assert_eq!(call.program, Program::Shell);
            assert_eq!(call.args.len(), 1);
            assert_eq!(call.stdin, Stdin::Inherit);
            assert_eq!(call.group, Group::Inherit);
            assert!(call.unbounded);
        }
        assert_eq!(
            outcome,
            HandlerOutcome {
                stage: Stage::Dependency,
                scope: HandlerScope::Worktree,
                label: "project/dependency[feature-worktree]".to_owned(),
                name: None,
                action: Action::Apply,
                service_check: None,
                runs: vec![run_of("/ws/alpha/web", 0), run_of("/ws/alpha/api", 0)],
                error: None,
            }
        );
        let directory = [
            "execution_started",
            "execution_output_line",
            "execution_output_line",
            "execution_completed",
        ];
        assert_eq!(types(&events), [directory, directory].concat());
    }

    #[test]
    fn a_non_zero_exit_ends_its_directory_and_the_next_directory_still_runs() {
        let programs = Recording {
            exits: vec![("/ws/alpha/web", "first", 2)],
            ..Recording::default()
        };

        let (outcome, events) = applied(&programs, &env(), &two_commands("feature-worktree"));

        assert_eq!(
            programs.starts(),
            owned(&[
                ("/ws/alpha/web", "first"),
                ("/ws/alpha/api", "first"),
                ("/ws/alpha/api", "second"),
            ])
        );
        assert_eq!(
            outcome.runs,
            [run_of("/ws/alpha/web", 2), run_of("/ws/alpha/api", 0)]
        );
        assert!(!outcome.ok());
        assert_eq!(outcome.error, None);
        assert!(events[2].contains("\"exit_status\":2"), "{}", events[2]);
    }

    #[test]
    fn an_action_runs_its_own_commands_and_an_undeclared_one_runs_nothing() {
        let handler = handler("scope = \"workspace\"\napply = \"up\"\ndestroy = \"down\"\n");
        for (action, started) in [(Action::Destroy, Some("down")), (Action::Reset, None)] {
            let programs = Recording::default();

            let (outcome, events) = leg(
                &programs,
                &NoTrace,
                &PhaseScope::Workspace,
                &handler,
                action,
                &computed(&[]),
                None,
            );

            let outcome = outcome.expect("an outcome");
            assert_eq!(outcome.action, action);
            assert_eq!(
                programs.starts(),
                started.map_or(Vec::new(), |command| owned(&[("/ws", command)]))
            );
            assert_eq!(events.is_empty(), started.is_none(), "{events:?}");
        }
    }

    #[test]
    fn the_working_directories_follow_the_scope_of_the_handler() {
        let directories = |scope: &PhaseScope, lines: &str| {
            working_directories(&workspace(), scope, &handler(lines))
                .into_iter()
                .map(|directory| (directory.path, directory.repo))
                .collect::<Vec<_>>()
        };
        let at = |path: &str, repo: Option<&str>| (PathBuf::from(path), repo.map(str::to_owned));

        assert_eq!(
            directories(
                &PhaseScope::Workspace,
                "scope = \"workspace\"\napply = \"a\"\n"
            ),
            [at("/ws", None)]
        );
        assert_eq!(
            directories(&env(), "scope = \"feature-environment\"\napply = \"a\"\n"),
            [at("/ws/alpha", None)]
        );
        assert_eq!(
            directories(
                &env(),
                "scope = \"feature-environment\"\nproject = \"api\"\napply = \"a\"\n"
            ),
            [at("/ws/alpha/api", Some("api"))]
        );
        assert_eq!(
            directories(&env(), "scope = \"feature-worktree\"\napply = \"a\"\n"),
            [
                at("/ws/alpha/web", Some("web")),
                at("/ws/alpha/api", Some("api"))
            ]
        );
    }

    /// The environment of the one command of a leg of a handler of `scope`, with the variables `vars`, in an
    /// invocation with the environment `snapshot`.
    fn environment(
        tracer: &dyn CommandTracer,
        scope: &str,
        vars: &[(&str, &str)],
        snapshot: &[(&str, &str)],
    ) -> BTreeMap<OsString, OsString> {
        let programs = Recording::default();
        let phase = if scope == "workspace" {
            PhaseScope::Workspace
        } else {
            env()
        };
        let handler = handler(&format!("scope = \"{scope}\"\napply = \"a\"\n"));
        let (outcome, _) = leg(
            &programs,
            tracer,
            &phase,
            &handler,
            Action::Apply,
            &computed(vars),
            None,
        );
        outcome.expect("an outcome");
        programs.calls()[0].composed(snapshot)
    }

    fn value<'a>(environment: &'a BTreeMap<OsString, OsString>, name: &str) -> Option<&'a str> {
        environment
            .get(OsStr::new(name))
            .map(|value| value.to_str().expect("UTF-8"))
    }

    const STALE: [(&str, &str); 5] = [
        ("WINTER_PORT_BASE", "1"),
        ("WINTER_ENV", "stale"),
        ("WINTER_LAUNCH_TIME", "1699999999"),
        ("TRACEPARENT", "caller-parent"),
        ("TRACESTATE", "caller-state"),
    ];

    #[test]
    fn a_workspace_command_gets_no_stale_managed_variable() {
        let environment = environment(
            &NoTrace,
            "workspace",
            &[("WINTER_ENV", "workspace"), ("WINTER_ENV_INDEX", "0")],
            &STALE,
        );

        assert_eq!(value(&environment, "WINTER_PORT_BASE"), None);
        assert_eq!(value(&environment, "WINTER_ENV"), Some("workspace"));
        assert_eq!(value(&environment, "WINTER_LAUNCH_TIME"), None);
    }

    #[test]
    fn a_feature_command_gets_the_variables_of_its_scope_and_the_extension_names_last() {
        let environment = environment(
            &NoTrace,
            "feature-environment",
            &[
                ("WINTER_ENV", "alpha"),
                ("WINTER_ENV_INDEX", "1"),
                ("WINTER_PORT_BASE", "4020"),
                ("DATABASE", "alpha-db"),
                ("WINTER_EXT_PREFIX", "from-a-band"),
            ],
            &STALE,
        );

        for (name, expected) in [
            ("WINTER_ENV", "alpha"),
            ("WINTER_ENV_INDEX", "1"),
            ("WINTER_PORT_BASE", "4020"),
            ("DATABASE", "alpha-db"),
            ("WINTER_WORKSPACE_DIR", "/ws"),
            ("WINTER_EXT_DIR", "/ws"),
            ("WINTER_EXT_PREFIX", "project"),
            ("WINTER_EXT_CONFIG_DIR", "/ws/.winter/config"),
        ] {
            assert_eq!(value(&environment, name), Some(expected), "{name}");
        }
        assert_eq!(value(&environment, "WINTER_LAUNCH_TIME"), None);
    }

    #[test]
    fn the_trace_context_of_the_span_wins_over_the_caller_and_over_a_band() {
        let band = [("TRACESTATE", "band-state")];
        let state = |tracer: &dyn CommandTracer| {
            let environment = environment(tracer, "workspace", &band, &STALE);
            (
                value(&environment, "TRACEPARENT").map(str::to_owned),
                value(&environment, "TRACESTATE").map(str::to_owned),
            )
        };
        let pair =
            |parent: &str, state: Option<&str>| (Some(parent.to_owned()), state.map(str::to_owned));

        assert_eq!(
            state(&Context(Some("span-state"))),
            pair("span-parent", Some("span-state"))
        );
        assert_eq!(state(&Context(None)), pair("span-parent", None));
        // With no context, both stand as the snapshot and the band give them.
        assert_eq!(state(&NoTrace), pair("caller-parent", Some("band-state")));
    }

    #[test]
    fn a_command_that_cannot_start_is_one_error_and_ends_the_leg() {
        let programs = Recording {
            cannot_start_in: Some("/ws/alpha/web"),
            ..Recording::default()
        };

        let (outcome, events) = applied(&programs, &env(), &two_commands("feature-worktree"));

        assert_eq!(programs.starts(), owned(&[("/ws/alpha/web", "first")]));
        assert_eq!(types(&events), ["execution_started", "execution_error"]);
        assert!(
            events[1].contains("project/dependency[feature-worktree]"),
            "{}",
            events[1]
        );
        assert_eq!(
            outcome.error.as_deref(),
            Some("provision command — no such directory")
        );
        assert_eq!(outcome.runs, []);
        assert!(!outcome.ok());
    }

    #[test]
    fn a_refused_event_ends_the_leg_with_nothing_sent_or_started_after_it() {
        for (refused, starts, sent) in [
            ("execution_started", 0, 1),
            ("execution_output_line", 1, 2),
            // Both commands of the first directory ran before its completion.
            ("execution_completed", 2, 4),
        ] {
            let programs = Recording::default();

            let (outcome, events) = leg(
                &programs,
                &NoTrace,
                &env(),
                &two_commands("feature-worktree"),
                Action::Apply,
                &computed(&[]),
                Some(refused),
            );

            assert!(matches!(outcome, Err(Termination::BrokenPipe)), "{refused}");
            assert_eq!(programs.calls().len(), starts, "{refused}");
            assert_eq!(events.len(), sent, "{refused}: {events:?}");
        }
    }

    fn outcome(exits: &[i32], error: Option<&str>) -> HandlerOutcome {
        HandlerOutcome {
            stage: Stage::Dependency,
            scope: HandlerScope::Environment,
            label: "project/dependency[feature-environment]".to_owned(),
            name: None,
            action: Action::Apply,
            service_check: None,
            runs: exits
                .iter()
                .map(|&exit| CwdRun {
                    cwd: PathBuf::from("/ws/alpha"),
                    exit,
                })
                .collect(),
            error: error.map(str::to_owned),
        }
    }

    #[test]
    fn a_handler_is_ok_when_every_run_exits_zero() {
        assert!(outcome(&[0, 0], None).ok());
    }

    #[test]
    fn a_handler_with_an_error_is_not_ok() {
        assert!(!outcome(&[0], Some("cannot start")).ok());
    }

    #[test]
    fn a_handler_with_a_run_that_does_not_exit_zero_is_not_ok() {
        assert!(!outcome(&[0, 1], None).ok());
        assert!(!outcome(&[-2], None).ok());
    }
}
