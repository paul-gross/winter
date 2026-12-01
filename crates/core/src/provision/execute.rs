//! The run of a provision plan: its phases with their failure boundaries, the scope environments they run
//! under, the launch of one handler's commands, and how each handler and each phase ended, with why a phase
//! ended before its plan did.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use crate::config_model::Workspace;
use crate::diagnostics::Diagnostics;
use crate::git::{REPO_ATTRIBUTE, REPO_ERROR_TYPE};
use crate::ports::Ports;
use crate::process::Interrupts;
use crate::programs::{Call, Exit, Group, Program, RunPrograms, Stdin};
use crate::provision::events::{ProvisionEvent, ProvisionSink, WarnKind, missing_worktree};
use crate::provision::plan::{Phase, PhaseScope, Plan, Step};
use crate::provision::{Action, Handler, HandlerScope, Stage};
use crate::scope_env::{Computed, Consumer, WORKSPACE_SCOPE, compute, launch_environment};
use crate::services::dispatch::{DispatchPorts, PerDispatch, ScopeEnvs, computed_for};
use crate::termination::{EnvError, Termination};
use crate::trace::{CommandTracer, ENV_ATTRIBUTE, OperationSpan, lay_context};

/// How a phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Aborted,
    Error,
}

/// How one phase of a run ended.
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
pub enum Stop {
    Precondition(Precondition),
    Interrupted,
    NotAttempted(NotAttempted),
}

/// Something a phase needs that is not there.
#[derive(Debug, Clone)]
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
    /// The variables of the scope could not be computed.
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
    /// Why the leg failed short of an exit: a command that could not start, or, under clean, a project
    /// worktree that is not there, for which no command is tried.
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
    /// The outcome of the leg `action` of `handler` before anything of it has run.
    fn unrun(handler: &Handler, action: Action) -> Self {
        Self {
            stage: handler.stage,
            scope: handler.scope,
            label: handler.label(),
            name: handler.name.clone(),
            action,
            service_check: None,
            runs: Vec::new(),
            error: None,
        }
    }

    /// The leg holds no [`error`](Self::error), and every working directory that ran exited 0.
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.runs.iter().all(|run| run.exit == 0)
    }
}

/// How a run of a plan ended.
#[derive(Debug)]
pub enum Executed {
    /// Every phase of the plan, in order, each with its closing event written. The missing environments have no
    /// outcome here.
    Completed(Vec<PhaseOutcome>),
    /// The same, after an interrupt.
    Interrupted(Vec<PhaseOutcome>),
    /// The sink could not write; no further event was sent.
    Stopped(Termination),
}

/// The scope environments of one invocation: each scope is computed for [`Consumer::Launch`] at most once, and
/// the answer, a failure included, is kept for every later handler of the scope and every service started for
/// it. What [`ScopeEnvs`] is asked for another consumer is kept apart.
#[derive(Debug)]
pub struct Scopes {
    registry: BTreeMap<String, i64>,
    launched: BTreeMap<String, Result<Computed, EnvError>>,
    /// The answers for every consumer but [`Consumer::Launch`].
    others: PerDispatch,
}

impl Scopes {
    /// Nothing computed yet, over the recorded indexes of `registry`.
    pub fn new(registry: BTreeMap<String, i64>) -> Self {
        Self {
            others: PerDispatch::new(registry.clone()),
            registry,
            launched: BTreeMap::new(),
        }
    }

    /// The variables of the scope named `scope` for a launch, computed on the first call for it.
    ///
    /// Precondition: as [`compute`].
    pub fn launch(
        &mut self,
        ports: &Ports<'_>,
        interrupts: &Interrupts,
        workspace: &Workspace,
        diagnostics: &mut Diagnostics<'_>,
        scope: &str,
    ) -> &Result<Computed, EnvError> {
        self.launched.entry(scope.to_owned()).or_insert_with(|| {
            compute(
                ports,
                interrupts,
                workspace,
                &self.registry,
                scope,
                Consumer::Launch,
                diagnostics,
            )
        })
    }
}

impl ScopeEnvs for Scopes {
    fn get(
        &mut self,
        ports: &DispatchPorts<'_>,
        diagnostics: &mut Diagnostics<'_>,
        scope: &str,
        consumer: Consumer,
    ) -> &Result<Computed, EnvError> {
        if consumer != Consumer::Launch {
            return self.others.get(ports, diagnostics, scope, consumer);
        }
        self.launched
            .entry(scope.to_owned())
            .or_insert_with(|| computed_for(ports, &self.registry, scope, consumer, diagnostics))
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
/// `interrupts` is read after each command, and at no point before the first: once a read finds one pending, no
/// later command or directory starts, and the directory that was running completes with the exit of its last
/// command. A running command is sent nothing.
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
    reason = "the leg's ports, its inputs, and the sink, each owned by its caller"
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
    interrupts: &Interrupts,
    sink: &mut ProvisionSink<'_>,
) -> Result<HandlerOutcome, Termination> {
    let label = handler.label();
    let mut outcome = HandlerOutcome::unrun(handler, action);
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
            attributes.push((ENV_ATTRIBUTE, env));
        }
        if let Some(repo) = &directory.repo {
            attributes.push((REPO_ATTRIBUTE, repo));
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
            if exit != Some(0) || interrupts.pending() {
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
        if interrupts.pending() {
            break;
        }
    }
    Ok(outcome)
}

/// Runs `plan`: its phases in order, then the report of each missing environment.
///
/// A phase runs its stages, and a stage its steps and their legs, each leg as [`run_leg`] under the variables
/// `scopes` answers for the scope of the phase. A failed apply, destroy, or reset leg ends its phase; under clean
/// the later handlers and stages still run. A phase ends before its plan on a [`Precondition`]. A Workspace phase
/// that is not [`Status::Ok`] leaves every Env phase unattempted, and a precondition other than a missing
/// environment leaves every later phase unattempted. Nothing a handler did is undone.
///
/// No required service is checked.
///
/// The interrupt of the invocation is that of `dispatch`. It is read after each command, after each [`Scopes::launch`], and after each handler's result is
/// sent, and at no other point: an interrupt noted between two reads does not hold back a lookup or command that
/// starts before the next one. From the read that finds one pending, nothing later starts: the running handler's
/// result, when a leg of it ran, is sent with the runs it made, its phase ends with [`Stop::Interrupted`],
/// [`Status::Aborted`] at its stage when the leg is an apply and [`Status::Error`] otherwise, every later phase is
/// [`NotAttempted::Interrupted`], the missing environments are reported, and the answer is
/// [`Executed::Interrupted`]. The caller defers the interrupt around the call; without that, an interrupt ends
/// the process before any of this.
///
/// The first event the sink refuses ends the run as [`Executed::Stopped`]: a command already running is read to
/// its end, nothing later starts, and nothing more is sent.
///
/// Precondition: `plan` was built over the handlers and the environments of `workspace`.
pub fn run(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    plan: &Plan,
    dispatch: &DispatchPorts<'_>,
    scopes: &mut Scopes,
    sink: &mut ProvisionSink<'_>,
) -> Executed {
    let mut run = Run {
        ports,
        diagnostics,
        workspace,
        plan,
        dispatch,
        scopes,
        sink,
    };
    match run.phases() {
        Ok(outcomes) if outcomes.iter().any(interrupted) => Executed::Interrupted(outcomes),
        Ok(outcomes) => Executed::Completed(outcomes),
        Err(termination) => Executed::Stopped(termination),
    }
}

/// The inputs of one [`run`]. A method that can fail fails only on an event the sink refused.
struct Run<'r, 'p, 'd, 's> {
    ports: &'r Ports<'p>,
    diagnostics: &'r mut Diagnostics<'d>,
    workspace: &'r Workspace,
    plan: &'r Plan,
    dispatch: &'r DispatchPorts<'p>,
    scopes: &'r mut Scopes,
    sink: &'r mut ProvisionSink<'s>,
}

/// What has happened in the phase that is running.
#[derive(Default)]
struct Progress {
    /// The stage and step positions of the steps that [`run_leg`] was called for.
    started: BTreeSet<(usize, usize)>,
    /// A handler of the phase failed.
    failed: bool,
    aborted_at: Option<Stage>,
    stop: Option<Stop>,
}

impl Progress {
    /// Ends the phase on an interrupt that arrived during the leg `leg` of a handler of `stage`.
    fn interrupt(&mut self, leg: Action, stage: Stage) {
        self.stop = Some(Stop::Interrupted);
        self.aborted_at = (leg == Action::Apply).then_some(stage);
    }
}

impl Run<'_, '_, '_, '_> {
    fn send(&mut self, event: &ProvisionEvent) -> Result<(), Termination> {
        (self.sink)(event, self.diagnostics)
    }

    fn phases(&mut self) -> Result<Vec<PhaseOutcome>, Termination> {
        let plan = self.plan;
        let mut outcomes = Vec::new();
        // Why every phase still to come is not attempted.
        let mut held: Option<NotAttempted> = None;
        for phase in &plan.phases {
            let envs = match &phase.scope {
                PhaseScope::Workspace => plan.envs.clone(),
                PhaseScope::Env(env) => vec![env.clone()],
            };
            self.started(phase, envs)?;
            let outcome = match &held {
                Some(cause) => self.unstarted(phase, Stop::NotAttempted(cause.clone())),
                None => {
                    let outcome = self.phase(phase)?;
                    held = holds_back(&outcome);
                    outcome
                }
            };
            self.send(&ProvisionEvent::Finished(outcome.clone()))?;
            outcomes.push(outcome);
        }
        for phase in &plan.missing {
            // A missing environment is never the workspace.
            let PhaseScope::Env(env) = &phase.scope else {
                continue;
            };
            self.started(phase, vec![env.clone()])?;
            let stop = Stop::Precondition(Precondition::EnvMissing {
                env: env.clone(),
                path: self.workspace.root.join(env),
            });
            let outcome = self.unstarted(phase, stop);
            self.send(&ProvisionEvent::Finished(outcome))?;
        }
        Ok(outcomes)
    }

    fn started(&mut self, phase: &Phase, envs: Vec<String>) -> Result<(), Termination> {
        let event = ProvisionEvent::Started {
            scope: scope_name(&phase.scope).to_owned(),
            stages: self.plan.stages.clone(),
            action: self.plan.action,
            envs,
        };
        self.send(&event)
    }

    /// The outcome of `phase` stopped by `stop` before any step of it started.
    fn unstarted(&self, phase: &Phase, stop: Stop) -> PhaseOutcome {
        PhaseOutcome {
            scope: phase.scope.clone(),
            status: Status::Error,
            aborted_at: None,
            stop: Some(stop),
            not_attempted: not_attempted(self.plan, phase, &BTreeSet::new()),
        }
    }

    /// Runs `phase`, between its opening and closing events.
    fn phase(&mut self, phase: &Phase) -> Result<PhaseOutcome, Termination> {
        let mut progress = Progress::default();
        if let PhaseScope::Env(env) = &phase.scope {
            let path = self.workspace.root.join(env);
            if !self.ports.files.is_dir(&path) {
                let env = env.clone();
                let stop = Stop::Precondition(Precondition::EnvMissing { env, path });
                return Ok(self.unstarted(phase, stop));
            }
        }
        self.stages(phase, &mut progress)?;
        let status = match (&progress.stop, progress.aborted_at) {
            (Some(Stop::Interrupted), Some(_)) => Status::Aborted,
            (Some(_), _) => Status::Error,
            (None, Some(_)) => Status::Aborted,
            (None, None) if progress.failed => Status::Error,
            (None, None) => Status::Ok,
        };
        Ok(PhaseOutcome {
            scope: phase.scope.clone(),
            status,
            aborted_at: progress.aborted_at,
            stop: progress.stop,
            not_attempted: not_attempted(self.plan, phase, &progress.started),
        })
    }

    /// Runs the stages of `phase`, returning at the first failure or precondition that ends the phase.
    fn stages(&mut self, phase: &Phase, progress: &mut Progress) -> Result<(), Termination> {
        for (stage_at, stage) in phase.stages.iter().enumerate() {
            self.send(&ProvisionEvent::SubtargetStarted { stage: stage.stage })?;
            if stage.steps.is_empty() {
                self.send(&ProvisionEvent::NoHandlers { stage: stage.stage })?;
                continue;
            }
            for (step_at, step) in stage.steps.iter().enumerate() {
                self.step(phase, (stage_at, step_at), step, progress)?;
                if progress.stop.is_some() || progress.aborted_at.is_some() {
                    return Ok(());
                }
                // A failed destroy or reset leg ends the phase too, with no stage to name.
                if progress.failed && self.plan.action != Action::Clean {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Warns of the notice of `step`, then runs its legs until one fails, a precondition is not met, or an
    /// interrupt is pending.
    fn step(
        &mut self,
        phase: &Phase,
        at: (usize, usize),
        step: &Step,
        progress: &mut Progress,
    ) -> Result<(), Termination> {
        let plan = self.plan;
        let handler = &plan.handlers[step.handler];
        if let Some(notice) = &step.notice {
            self.send(&ProvisionEvent::HandlerWarn {
                stage: handler.stage,
                scope: handler.scope,
                label: handler.label(),
                name: handler.name.clone(),
                notice: WarnKind::Notice(notice.clone()),
            })?;
        }
        for &leg in &step.legs {
            let scope = scope_name(&phase.scope);
            let launched = self.scopes.launch(
                self.ports,
                self.dispatch.interrupts,
                self.workspace,
                self.diagnostics,
                scope,
            );
            if self.dispatch.interrupts.pending() || matches!(launched, Err(EnvError::Interrupted))
            {
                progress.interrupt(leg, handler.stage);
                return Ok(());
            }
            let computed = match launched {
                Ok(computed) => computed,
                Err(error) => {
                    progress.stop = Some(Stop::Precondition(Precondition::Scope {
                        scope: scope.to_owned(),
                        error: Box::new(error.clone()),
                    }));
                    return Ok(());
                }
            };
            let outcome = match absent_project(self.ports, self.workspace, &phase.scope, handler) {
                None => {
                    progress.started.insert(at);
                    run_leg(
                        self.ports.programs,
                        self.ports.tracer,
                        self.diagnostics,
                        self.workspace,
                        &phase.scope,
                        handler,
                        leg,
                        computed,
                        self.dispatch.interrupts,
                        self.sink,
                    )?
                }
                Some((project, path)) if leg == Action::Clean => {
                    let error = missing_worktree(&project, &path);
                    self.send(&ProvisionEvent::ExecutionError {
                        label: handler.label(),
                        error: error.clone(),
                    })?;
                    HandlerOutcome {
                        error: Some(error),
                        ..HandlerOutcome::unrun(handler, leg)
                    }
                }
                Some((project, path)) => {
                    progress.stop =
                        Some(Stop::Precondition(Precondition::ProjectWorktreeMissing {
                            label: handler.label(),
                            name: handler.name.clone(),
                            project,
                            path,
                        }));
                    return Ok(());
                }
            };
            let ok = outcome.ok();
            self.send(&ProvisionEvent::HandlerResult(outcome))?;
            if self.dispatch.interrupts.pending() {
                progress.interrupt(leg, handler.stage);
                return Ok(());
            }
            if !ok {
                progress.failed = true;
                // The status follows the action of the leg, not that of the run.
                if leg == Action::Apply {
                    progress.aborted_at = Some(handler.stage);
                }
                return Ok(());
            }
        }
        Ok(())
    }
}

/// The name of the scope the handlers of a phase of `scope` run under.
fn scope_name(scope: &PhaseScope) -> &str {
    match scope {
        PhaseScope::Workspace => WORKSPACE_SCOPE,
        PhaseScope::Env(env) => env,
    }
}

/// The `project` of `handler` and the worktree it names under `scope`, when that is no directory.
fn absent_project(
    ports: &Ports<'_>,
    workspace: &Workspace,
    scope: &PhaseScope,
    handler: &Handler,
) -> Option<(String, PathBuf)> {
    let (Some(project), PhaseScope::Env(env)) = (&handler.project, scope) else {
        return None;
    };
    let path = workspace.root.join(env).join(project);
    (!ports.files.is_dir(&path)).then(|| (project.clone(), path))
}

/// The acting steps of `phase` whose stage and step positions are not in `started`, in plan order.
fn not_attempted(plan: &Plan, phase: &Phase, started: &BTreeSet<(usize, usize)>) -> Vec<StepRef> {
    let mut left = Vec::new();
    for (stage_at, stage) in phase.stages.iter().enumerate() {
        for (step_at, step) in stage.steps.iter().enumerate() {
            if step.acting() && !started.contains(&(stage_at, step_at)) {
                let handler = &plan.handlers[step.handler];
                left.push(StepRef {
                    stage: stage.stage,
                    label: handler.label(),
                    name: handler.name.clone(),
                });
            }
        }
    }
    left
}

/// The phase of `outcome` ended on an interrupt.
fn interrupted(outcome: &PhaseOutcome) -> bool {
    matches!(outcome.stop, Some(Stop::Interrupted))
}

/// Why `outcome` leaves every later phase unattempted, when it does.
fn holds_back(outcome: &PhaseOutcome) -> Option<NotAttempted> {
    match (&outcome.scope, &outcome.stop) {
        (_, Some(Stop::Interrupted)) => Some(NotAttempted::Interrupted),
        (PhaseScope::Workspace, _) => {
            (outcome.status != Status::Ok).then_some(NotAttempted::WorkspacePhase)
        }
        (_, Some(Stop::Precondition(Precondition::EnvMissing { .. }))) => None,
        (PhaseScope::Env(env), Some(Stop::Precondition(_))) => {
            Some(NotAttempted::EarlierPrecondition { scope: env.clone() })
        }
        (PhaseScope::Env(_), _) => None,
    }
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
    remove: Vec<OsString>,
    /// Laid in order, so a later name wins over an earlier one.
    env: Vec<(OsString, OsString)>,
}

impl HandlerEnvironment {
    /// The launch environment of `computed`, then the extension names of the workspace at `root`, then the
    /// trace context of `span`, as [`lay_context`] lays it.
    fn new(root: &Path, computed: &Computed, span: &dyn OperationSpan) -> Self {
        let launch = launch_environment(computed);
        let mut remove: Vec<OsString> = launch.remove.into_iter().map(OsString::from).collect();
        let mut env: Vec<(OsString, OsString)> = launch
            .env
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
        env.extend([
            ("WINTER_WORKSPACE_DIR".into(), root.into()),
            ("WINTER_EXT_DIR".into(), root.into()),
            ("WINTER_EXT_PREFIX".into(), "project".into()),
            (
                "WINTER_EXT_CONFIG_DIR".into(),
                root.join(".winter/config").into(),
            ),
        ]);
        lay_context(span.child_context(), &mut env, &mut remove);
        Self { remove, env }
    }

    fn overlay(&self) -> Vec<(&OsStr, &OsStr)> {
        self.env
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .collect()
    }

    fn removed(&self) -> Vec<&OsStr> {
        self.remove.iter().map(OsString::as_os_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::config_load;
    use crate::files::{MemoryFiles, OsFiles};
    use crate::logging::Log;
    use crate::process::ProcessEnv;
    use crate::programs::{Finished, OsPrograms};
    use crate::provision::plan::{self, Shared};
    use crate::provision::{CheckMode, Request, parse_handlers};
    use crate::scope_env::resolve::ScopeEnv;
    use crate::services::host::MemoryHost;
    use crate::services::testing::{Fixture, LOOKUP, Lookup, STATE, Script};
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

    /// A program port that records each streamed call and each captured one, and starts nothing. A streamed
    /// call writes two lines: its command, then `end`. A captured call is the lookup of a scope, and answers.
    #[derive(Default)]
    struct Recording {
        calls: Mutex<Vec<Started>>,
        /// The exit of a command in a directory, 0 when not listed.
        exits: Vec<(&'static str, &'static str, i32)>,
        /// The directory in which nothing can start.
        cannot_start_in: Option<&'static str>,
        /// The program of each captured call.
        lookups: Mutex<Vec<String>>,
        /// The interrupt of the invocation.
        interrupts: Interrupts,
        /// The command or lookup during which an interrupt arrives.
        interrupt_during: Option<&'static str>,
    }

    impl Recording {
        /// A port during whose call of `program` an interrupt arrives, over a deferred interrupt.
        fn interrupting(program: &'static str) -> Self {
            let programs = Self {
                interrupt_during: Some(program),
                ..Self::default()
            };
            programs.interrupts.defer();
            programs
        }

        fn interrupt_at(&self, program: &OsStr) {
            if self
                .interrupt_during
                .is_some_and(|during| program == during)
            {
                self.interrupts.note();
            }
        }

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
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.lookups
                .lock()
                .expect("the lookups")
                .push(call.args[0].to_string_lossy().into_owned());
            self.interrupt_at(call.args[0]);
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: b"found".to_vec(),
                stderr: Vec::new(),
            })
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
            line(b"end");
            self.interrupt_at(call.args[0]);
            let exit = self
                .exits
                .iter()
                .find(|(cwd, command, _)| call.cwd == Path::new(cwd) && call.args[0] == *command)
                .map_or(0, |&(_, _, exit)| exit);
            Ok(Exit::Code(exit))
        }
    }

    /// A tracer that records the name of each operation span, whose spans answer one context with the state it
    /// holds.
    #[derive(Default)]
    struct Context(Option<&'static str>, Mutex<Vec<&'static str>>);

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
            name: &'static str,
            _: &[(&'static str, &str)],
        ) -> Box<dyn OperationSpan + '_> {
            self.1.lock().expect("the names").push(name);
            Box::new(ContextSpan(self.0))
        }
    }

    /// The leg of `handler` under `scope`, and the events it sent as their NDJSON lines. The sink refuses the
    /// first event of the type `refuse`, and that one alone.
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
        let mut refuse = refuse;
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
            &programs.interrupts,
            &mut |event, _| {
                let line = crate::provision::events::json(event);
                let refused = refuse.take_if(|kind| line["type"] == *kind).is_some();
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
        let events: Vec<serde_json::Value> = events
            .iter()
            .map(|line| serde_json::from_str(line).expect("JSON"))
            .collect();
        let label = "project/dependency[feature-worktree]";
        let output = |line: &str| serde_json::json!({"type": "execution_output_line", "label": label, "line": line});
        let directory = |cwd: &str| {
            [
                serde_json::json!({
                    "type": "execution_started", "label": label, "action": "apply", "cwd": cwd,
                }),
                output("first"),
                output("end"),
                output("second"),
                output("end"),
                serde_json::json!({
                    "type": "execution_completed", "label": label, "action": "apply",
                    "exit_status": 0,
                }),
            ]
        };
        assert_eq!(
            events,
            [directory("/ws/alpha/web"), directory("/ws/alpha/api")].concat()
        );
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
        assert_eq!(types(&events)[3], "execution_completed");
        assert!(events[3].contains("\"exit_status\":2"), "{}", events[3]);
    }

    #[test]
    fn each_action_runs_its_own_commands_under_its_own_span_name() {
        let handler = handler(
            "scope = \"workspace\"\napply = \"up\"\ndestroy = \"down\"\nreset = \"again\"\n\
             clean = \"sweep\"\n",
        );
        for (action, command, span) in [
            (Action::Apply, "up", "provision handler apply"),
            (Action::Destroy, "down", "provision handler destroy"),
            (Action::Reset, "again", "provision handler reset"),
            (Action::Clean, "sweep", "provision handler clean"),
        ] {
            let programs = Recording::default();
            let tracer = Context::default();

            let (outcome, _) = leg(
                &programs,
                &tracer,
                &PhaseScope::Workspace,
                &handler,
                action,
                &computed(&[]),
                None,
            );

            assert_eq!(outcome.expect("an outcome").action, action);
            assert_eq!(programs.starts(), owned(&[("/ws", command)]), "{action}");
            assert_eq!(*tracer.1.lock().expect("the names"), [span], "{action}");
        }
    }

    #[test]
    fn an_action_the_handler_does_not_declare_runs_and_sends_nothing() {
        let programs = Recording::default();

        let (outcome, events) = leg(
            &programs,
            &NoTrace,
            &PhaseScope::Workspace,
            &handler("scope = \"workspace\"\napply = \"up\"\n"),
            Action::Reset,
            &computed(&[]),
            None,
        );

        assert_eq!(outcome.expect("an outcome").runs, []);
        assert_eq!(programs.starts(), []);
        assert_eq!(events, Vec::<String>::new());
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
            state(&Context(Some("span-state"), Mutex::default())),
            pair("span-parent", Some("span-state"))
        );
        assert_eq!(state(&Context::default()), pair("span-parent", None));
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
            ("execution_completed", 2, 6),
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

    /// A workspace with the projects of [`CONFIG`], one command entry in the feature band, and one in the
    /// workspace band.
    const LOOKUPS: &str = "[env.workspace.vars]\nSHARED = { command = \"read-shared\" }\n\
        [env.feature.vars]\nTOKEN = { command = \"read-token\" }\n";

    /// The `[[provision.<stage>]]` entry named `name` of `scope`, holding `lines`.
    fn entry(stage: &str, scope: &str, name: &str, lines: &str) -> String {
        format!("[[provision.{stage}]]\nname = \"{name}\"\nscope = \"{scope}\"\n{lines}\n")
    }

    /// A feature-environment entry whose `apply` is `<name>`.
    fn applying(stage: &str, name: &str) -> String {
        entry(
            stage,
            "feature-environment",
            name,
            &format!("apply = \"{name}\""),
        )
    }

    /// What to run: the entries, the request, and the environments.
    struct Setup {
        entries: String,
        action: Action,
        envs: &'static [&'static str],
        missing: &'static [&'static str],
        /// The directories of the workspace, below its root.
        dirs: &'static [&'static str],
        /// The type of the first event the sink refuses.
        refuse: Option<&'static str>,
        /// The event, as [`brief`] words it, during whose sending an interrupt arrives.
        interrupt_at_event: Option<&'static str>,
    }

    impl Default for Setup {
        fn default() -> Self {
            Self {
                entries: String::new(),
                action: Action::Apply,
                envs: &["alpha"],
                missing: &[],
                dirs: &["alpha", "beta"],
                refuse: None,
                interrupt_at_event: None,
            }
        }
    }

    /// The run of `setup`, and each event it sent, with `alpha` and `beta` recorded.
    fn ran(programs: &Recording, setup: Setup) -> (Executed, Vec<serde_json::Value>) {
        let text = format!("{CONFIG}{LOOKUPS}{}", setup.entries);
        let mut files = MemoryFiles::default().with("/ws/.winter/config.toml", text.as_bytes());
        for dir in setup.dirs {
            files = files.dir(&format!("/ws/{dir}"));
        }
        let workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
        let handlers = parse_handlers(
            &workspace.config.provision,
            &workspace.config.project_repositories,
        )
        .expect("handlers");
        let owned = |names: &[&str]| {
            names
                .iter()
                .map(|&name| name.to_owned())
                .collect::<Vec<_>>()
        };
        let request = Request {
            patterns: Vec::new(),
            stage: None,
            action: setup.action,
            seed: false,
            name: None,
            service_check: CheckMode::Off,
            dry_run: false,
        };
        let plan = plan::build(
            &handlers,
            &request,
            Shared::Run,
            None,
            &owned(setup.envs),
            &owned(setup.missing),
        )
        .expect("a plan");
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs,
            tracer: &NoTrace,
        };
        let mut scopes = Scopes::new(BTreeMap::from([
            ("alpha".to_owned(), 1),
            ("beta".to_owned(), 2),
        ]));
        let snapshot = ProcessEnv::from_vars([]);
        let host = MemoryHost::default();
        let dispatch = DispatchPorts {
            providers: &[],
            workspace: &workspace,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs,
            interrupts: &programs.interrupts,
        };
        let mut events = Vec::new();
        let mut refuse = setup.refuse;
        let mut err = Vec::new();
        let executed = run(
            &ports,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &workspace,
            &plan,
            &dispatch,
            &mut scopes,
            &mut |event, _| {
                let line = crate::provision::events::json(event);
                let refused = refuse.take_if(|kind| line["type"] == *kind).is_some();
                if let Some(during) = setup.interrupt_at_event
                    && brief(std::slice::from_ref(&line)) == [during]
                {
                    programs.interrupts.note();
                }
                events.push(line);
                if refused {
                    Err(Termination::BrokenPipe)
                } else {
                    Ok(())
                }
            },
        );
        (executed, events)
    }

    fn completed(
        programs: &Recording,
        setup: Setup,
    ) -> (Vec<PhaseOutcome>, Vec<serde_json::Value>) {
        match ran(programs, setup) {
            (Executed::Completed(outcomes), events) => (outcomes, events),
            (executed, _) => panic!("not completed: {executed:?}"),
        }
    }

    /// Each event as its type and what tells it from others of that type.
    fn brief(events: &[serde_json::Value]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
                let kind = text("type");
                let detail = match kind.as_str() {
                    "started" => text("env"),
                    "subtarget_started" | "no_handlers" => text("subtarget"),
                    "handler_warn" => text("notice"),
                    "execution_started" => text("cwd"),
                    "execution_output_line" => text("line"),
                    "execution_completed" => event["exit_status"].to_string(),
                    "execution_error" => text("error"),
                    "handler_result" => {
                        format!(
                            "{} {} {}",
                            text("name"),
                            text("action"),
                            event["exit_status"]
                        )
                    }
                    "finished" => text("status"),
                    _ => String::new(),
                };
                format!("{kind} {detail}")
            })
            .collect()
    }

    /// The commands run, with the directory of each below the root.
    fn commands(programs: &Recording) -> Vec<String> {
        programs
            .starts()
            .iter()
            .map(|(cwd, command)| format!("{} {command}", cwd.trim_start_matches("/ws/")))
            .collect()
    }

    fn names(steps: &[StepRef]) -> Vec<&str> {
        steps
            .iter()
            .map(|step| step.name.as_deref().expect("a name"))
            .collect()
    }

    fn failing(command: &'static str) -> Recording {
        Recording {
            exits: vec![("/ws/alpha", command, 1)],
            ..Recording::default()
        }
    }

    /// The events of a handler whose one command, `command`, runs in `alpha`.
    fn handled(command: &str, action: &str, exit: i32) -> Vec<String> {
        vec![
            "execution_started /ws/alpha".to_owned(),
            format!("execution_output_line {command}"),
            "execution_output_line end".to_owned(),
            format!("execution_completed {exit}"),
            format!("handler_result {command} {action} {}", i32::from(exit != 0)),
        ]
    }

    #[test]
    fn a_full_chain_sends_its_events_in_the_order_of_the_phase() {
        let programs = Recording::default();
        let entries = [
            applying("data", "load"),
            applying("dependency", "fetch"),
            applying("resource", "create"),
        ]
        .concat();

        let (outcomes, events) = completed(
            &programs,
            Setup {
                entries,
                ..Setup::default()
            },
        );

        let mut expected = vec!["started alpha".to_owned()];
        for (stage, command) in [
            ("dependency", "fetch"),
            ("resource", "create"),
            ("data", "load"),
        ] {
            expected.push(format!("subtarget_started {stage}"));
            expected.extend(handled(command, "apply", 0));
        }
        expected.push("finished ok".to_owned());
        assert_eq!(brief(&events), expected);
        assert_eq!(events[0]["envs"], serde_json::json!(["alpha"]));
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].status, Status::Ok);
        assert!(outcomes[0].stop.is_none() && outcomes[0].not_attempted.is_empty());
    }

    #[test]
    fn a_stage_with_no_handler_and_a_step_with_a_notice_are_said() {
        let programs = Recording::default();

        let (outcomes, events) = completed(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                action: Action::Destroy,
                ..Setup::default()
            },
        );

        assert_eq!(
            brief(&events),
            [
                "started alpha",
                "subtarget_started dependency",
                "no_handlers dependency",
                "subtarget_started resource",
                "handler_warn no_destroy",
                "subtarget_started data",
                "no_handlers data",
                "finished ok",
            ]
        );
        assert_eq!(outcomes[0].status, Status::Ok);
        assert!(outcomes[0].not_attempted.is_empty());
    }

    #[test]
    fn a_failed_apply_aborts_the_phase_at_its_stage() {
        let programs = failing("create");
        let entries = [
            applying("resource", "create"),
            applying("resource", "more"),
            applying("data", "load"),
            applying("data", "index"),
        ]
        .concat();

        let (outcomes, events) = completed(
            &programs,
            Setup {
                entries,
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha create"]);
        assert_eq!(outcomes[0].status, Status::Aborted);
        assert_eq!(outcomes[0].aborted_at, Some(Stage::Resource));
        assert!(outcomes[0].stop.is_none());
        assert_eq!(names(&outcomes[0].not_attempted), ["more", "load", "index"]);
        assert_eq!(brief(&events).last().expect("an event"), "finished aborted");
    }

    /// Two resource handlers and a data handler, each declaring `destroy` and `clean`.
    fn removable() -> String {
        [
            ("resource", "first"),
            ("resource", "second"),
            ("data", "third"),
        ]
        .map(|(stage, name)| {
            entry(
                stage,
                "feature-environment",
                name,
                &format!(
                    "apply = \"up-{name}\"\ndestroy = \"down-{name}\"\nclean = \"sweep-{name}\""
                ),
            )
        })
        .concat()
    }

    #[test]
    fn a_failed_destroy_ends_the_phase_in_error() {
        // A destroy takes the stages in the order of the chain.
        let programs = failing("down-first");

        let (outcomes, _) = completed(
            &programs,
            Setup {
                entries: removable(),
                action: Action::Destroy,
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha down-first"]);
        assert_eq!(outcomes[0].status, Status::Error);
        assert_eq!(outcomes[0].aborted_at, None);
        assert!(outcomes[0].stop.is_none());
        assert_eq!(names(&outcomes[0].not_attempted), ["second", "third"]);
    }

    #[test]
    fn a_failed_clean_leaves_the_later_handlers_and_stages_running() {
        let programs = failing("sweep-first");

        let (outcomes, _) = completed(
            &programs,
            Setup {
                entries: removable(),
                action: Action::Clean,
                ..Setup::default()
            },
        );

        assert_eq!(
            commands(&programs),
            [
                "alpha sweep-first",
                "alpha sweep-second",
                "alpha sweep-third"
            ]
        );
        assert_eq!(outcomes[0].status, Status::Error);
        assert_eq!(outcomes[0].aborted_at, None);
        assert!(outcomes[0].stop.is_none() && outcomes[0].not_attempted.is_empty());
    }

    #[test]
    fn a_failed_leg_of_a_reset_sets_the_status_by_its_own_action() {
        let pair = entry(
            "resource",
            "feature-environment",
            "pair",
            "apply = \"up\"\ndestroy = \"down\"",
        );
        let degraded = entry("resource", "feature-environment", "only", "apply = \"up\"");
        for (entries, command, ran, status, aborted_at) in [
            (&pair, "down", vec!["alpha down"], Status::Error, None),
            (
                &pair,
                "up",
                vec!["alpha down", "alpha up"],
                Status::Aborted,
                Some(Stage::Resource),
            ),
            (
                &degraded,
                "up",
                vec!["alpha up"],
                Status::Aborted,
                Some(Stage::Resource),
            ),
        ] {
            let programs = failing(command);

            let (outcomes, _) = completed(
                &programs,
                Setup {
                    entries: entries.clone(),
                    action: Action::Reset,
                    ..Setup::default()
                },
            );

            assert_eq!(commands(&programs), ran);
            assert_eq!(outcomes[0].status, status, "{ran:?}");
            assert_eq!(outcomes[0].aborted_at, aborted_at, "{ran:?}");
            assert!(outcomes[0].not_attempted.is_empty(), "{ran:?}");
        }
    }

    #[test]
    fn a_failed_handler_in_one_environment_leaves_the_next_running() {
        let programs = failing("create");

        let (outcomes, _) = completed(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                envs: &["alpha", "beta"],
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha create", "beta create"]);
        assert_eq!(outcomes[0].status, Status::Aborted);
        assert_eq!(outcomes[1].status, Status::Ok);
    }

    #[test]
    fn a_failed_workspace_phase_leaves_every_environment_unattempted() {
        let programs = Recording {
            exits: vec![("/ws", "shared", 1)],
            ..Recording::default()
        };
        let entries = [
            entry("resource", "workspace", "shared", "apply = \"shared\""),
            applying("data", "load"),
        ]
        .concat();

        let (outcomes, events) = completed(
            &programs,
            Setup {
                entries,
                envs: &["alpha", "beta"],
                ..Setup::default()
            },
        );

        assert_eq!(programs.starts(), owned(&[("/ws", "shared")]));
        assert_eq!(events[0]["env"], "workspace");
        assert_eq!(events[0]["envs"], serde_json::json!(["alpha", "beta"]));
        let events = brief(&events);
        assert_eq!(
            events[events.len() - 4..],
            [
                "started alpha",
                "finished error",
                "started beta",
                "finished error"
            ]
        );
        for outcome in &outcomes[1..] {
            assert!(
                matches!(
                    outcome.stop,
                    Some(Stop::NotAttempted(NotAttempted::WorkspacePhase))
                ),
                "{outcome:?}"
            );
            assert_eq!(names(&outcome.not_attempted), ["load"]);
        }
    }

    #[test]
    fn a_scope_that_cannot_be_computed_holds_back_every_later_phase() {
        let programs = Recording::default();

        let (outcomes, _) = completed(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                envs: &["gamma", "alpha"],
                dirs: &["gamma", "alpha"],
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), Vec::<String>::new());
        assert!(
            matches!(
                &outcomes[0].stop,
                Some(Stop::Precondition(Precondition::Scope { scope, error }))
                    if scope == "gamma" && matches!(**error, EnvError::UnknownScope { .. })
            ),
            "{outcomes:?}"
        );
        assert_eq!(outcomes[0].status, Status::Error);
        assert_eq!(names(&outcomes[0].not_attempted), ["create"]);
        assert!(
            matches!(
                &outcomes[1].stop,
                Some(Stop::NotAttempted(NotAttempted::EarlierPrecondition { scope }))
                    if scope == "gamma"
            ),
            "{outcomes:?}"
        );
        assert_eq!(names(&outcomes[1].not_attempted), ["create"]);
    }

    #[test]
    fn an_environment_that_has_gone_holds_back_no_later_phase() {
        let programs = Recording::default();

        let (outcomes, events) = completed(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                envs: &["alpha", "beta"],
                dirs: &["beta"],
                ..Setup::default()
            },
        );

        assert_eq!(
            brief(&events)[..3],
            ["started alpha", "finished error", "started beta"]
        );
        assert!(
            matches!(
                &outcomes[0].stop,
                Some(Stop::Precondition(Precondition::EnvMissing { env, path }))
                    if env == "alpha" && path == Path::new("/ws/alpha")
            ),
            "{outcomes:?}"
        );
        assert_eq!(names(&outcomes[0].not_attempted), ["create"]);
        assert_eq!(outcomes[1].status, Status::Ok);
        assert_eq!(commands(&programs), ["beta create"]);
    }

    /// A resource handler with the project `api`, one with none after it, and a data handler with none.
    fn projected() -> String {
        [
            ("resource", "inside", "project = \"api\"\n"),
            ("resource", "outside", ""),
            ("data", "later", ""),
        ]
        .map(|(stage, name, project)| {
            entry(
                stage,
                "feature-environment",
                name,
                &format!(
                    "{project}apply = \"up-{name}\"\ndestroy = \"down-{name}\"\n\
                     reset = \"again-{name}\"\nclean = \"sweep-{name}\""
                ),
            )
        })
        .concat()
    }

    #[test]
    fn a_missing_project_worktree_stops_the_phase_before_any_command_of_its_handler() {
        for action in [Action::Apply, Action::Destroy, Action::Reset] {
            let programs = Recording::default();

            let (outcomes, events) = completed(
                &programs,
                Setup {
                    entries: projected(),
                    action,
                    envs: &["alpha", "beta"],
                    dirs: &["alpha", "beta/api"],
                    ..Setup::default()
                },
            );

            assert_eq!(commands(&programs), Vec::<String>::new(), "{action}");
            assert_eq!(
                brief(&events)[..5],
                [
                    "started alpha",
                    "subtarget_started dependency",
                    "no_handlers dependency",
                    "subtarget_started resource",
                    "finished error",
                ],
                "{action}"
            );
            assert!(
                matches!(
                    &outcomes[0].stop,
                    Some(Stop::Precondition(Precondition::ProjectWorktreeMissing { project, path, .. }))
                        if project == "api" && path == Path::new("/ws/alpha/api")
                ),
                "{action}: {outcomes:?}"
            );
            assert_eq!(
                names(&outcomes[0].not_attempted),
                ["inside", "outside", "later"],
                "{action}"
            );
            assert!(
                matches!(
                    outcomes[1].stop,
                    Some(Stop::NotAttempted(NotAttempted::EarlierPrecondition { .. }))
                ),
                "{action}: {outcomes:?}"
            );
        }
    }

    #[test]
    fn a_missing_project_worktree_fails_its_handler_alone_under_clean() {
        let programs = Recording::default();

        let (outcomes, events) = completed(
            &programs,
            Setup {
                entries: projected(),
                action: Action::Clean,
                ..Setup::default()
            },
        );

        assert_eq!(
            commands(&programs),
            ["alpha sweep-outside", "alpha sweep-later"]
        );
        assert_eq!(
            brief(&events)[4..6],
            [
                "execution_error project worktree api does not exist (expected /ws/alpha/api)",
                "handler_result inside clean 1",
            ]
        );
        assert_eq!(outcomes[0].status, Status::Error);
        assert!(outcomes[0].stop.is_none());
        assert_eq!(names(&outcomes[0].not_attempted), ["inside"]);
    }

    #[test]
    fn the_scope_is_computed_before_the_project_worktree_is_looked_for() {
        let inside = entry(
            "resource",
            "feature-environment",
            "inside",
            "project = \"api\"\napply = \"up\"\nclean = \"sweep\"",
        );
        for action in [Action::Apply, Action::Clean] {
            // Neither the record of `gamma` nor its `api` is there.
            let (outcomes, _) = completed(
                &Recording::default(),
                Setup {
                    entries: inside.clone(),
                    action,
                    envs: &["gamma"],
                    dirs: &["gamma"],
                    ..Setup::default()
                },
            );

            assert!(
                matches!(
                    outcomes[0].stop,
                    Some(Stop::Precondition(Precondition::Scope { .. }))
                ),
                "{action}: {outcomes:?}"
            );
        }
        let programs = Recording::default();

        completed(
            &programs,
            Setup {
                entries: inside,
                action: Action::Clean,
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), Vec::<String>::new());
        assert_eq!(
            *programs.lookups.lock().expect("the lookups"),
            ["read-shared", "read-token"]
        );
    }

    #[test]
    fn each_missing_environment_is_reported_after_every_phase() {
        let programs = Recording::default();

        let (outcomes, events) = completed(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                missing: &["delta"],
                ..Setup::default()
            },
        );

        assert_eq!(outcomes.len(), 1);
        assert_eq!(commands(&programs), ["alpha create"]);
        let briefs = brief(&events);
        assert_eq!(
            briefs[briefs.len() - 3..],
            ["finished ok", "started delta", "finished error"]
        );
        let last = events.last().expect("an event");
        assert_eq!(last["stop"]["kind"], "precondition");
        assert_eq!(last["not_attempted"][0]["name"], "create");
    }

    #[test]
    fn each_scope_is_computed_once_however_many_handlers_run_under_it() {
        let programs = Recording::default();
        let entries = [applying("resource", "create"), applying("data", "load")].concat();

        completed(
            &programs,
            Setup {
                entries,
                envs: &["alpha", "beta"],
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs).len(), 4);
        assert_eq!(
            *programs.lookups.lock().expect("the lookups"),
            // Each feature scope reads both bands once.
            ["read-shared", "read-token", "read-shared", "read-token"]
        );
    }

    #[test]
    fn a_plan_whose_steps_have_no_leg_runs_no_lookup() {
        let programs = Recording::default();

        completed(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                action: Action::Destroy,
                ..Setup::default()
            },
        );

        assert!(programs.lookups.lock().expect("the lookups").is_empty());
    }

    #[test]
    fn a_refused_event_stops_the_run_with_nothing_sent_or_started_after_it() {
        for (refused, started) in [
            ("started", 0),
            ("subtarget_started", 0),
            ("no_handlers", 0),
            ("execution_output_line", 1),
            ("handler_result", 1),
            ("finished", 1),
        ] {
            let programs = Recording::default();

            let (executed, events) = ran(
                &programs,
                Setup {
                    entries: applying("resource", "create"),
                    envs: &["alpha", "beta"],
                    missing: &["delta"],
                    refuse: Some(refused),
                    ..Setup::default()
                },
            );

            assert!(
                matches!(executed, Executed::Stopped(Termination::BrokenPipe)),
                "{refused}: {executed:?}"
            );
            assert_eq!(programs.calls().len(), started, "{refused}");
            assert_eq!(events.last().expect("an event")["type"], refused);
        }
    }

    fn interrupted_run(
        programs: &Recording,
        setup: Setup,
    ) -> (Vec<PhaseOutcome>, Vec<serde_json::Value>) {
        match ran(programs, setup) {
            (Executed::Interrupted(outcomes), events) => (outcomes, events),
            (executed, _) => panic!("not interrupted: {executed:?}"),
        }
    }

    /// A resource handler of two commands and one after it, then a data handler, each also removable.
    fn interruptible() -> String {
        [
            ("resource", "pair", "[\"first\", \"second\"]"),
            ("resource", "after", "\"after\""),
            ("data", "load", "\"load\""),
        ]
        .map(|(stage, name, commands)| {
            entry(
                stage,
                "feature-environment",
                name,
                &format!("apply = {commands}\ndestroy = {commands}"),
            )
        })
        .concat()
    }

    #[test]
    fn an_interrupt_lets_nothing_later_start_and_closes_every_phase() {
        let programs = Recording::interrupting("first");

        let (outcomes, events) = interrupted_run(
            &programs,
            Setup {
                entries: interruptible(),
                envs: &["alpha", "beta", "gamma"],
                dirs: &["alpha", "beta", "gamma"],
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha first"]);
        assert_eq!(
            brief(&events),
            [
                "started alpha",
                "subtarget_started dependency",
                "no_handlers dependency",
                "subtarget_started resource",
                "execution_started /ws/alpha",
                "execution_output_line first",
                "execution_output_line end",
                "execution_completed 0",
                "handler_result pair apply 0",
                "finished aborted",
                "started beta",
                "finished error",
                "started gamma",
                "finished error",
            ]
        );
        assert_eq!(events[9]["stop"]["kind"], "interrupted");
        assert_eq!(events[11]["stop"]["kind"], "not_attempted");
        assert_eq!(events[13]["stop"]["kind"], "not_attempted");
        assert_eq!(names(&outcomes[0].not_attempted), ["after", "load"]);
        for outcome in &outcomes[1..] {
            assert!(
                matches!(
                    outcome.stop,
                    Some(Stop::NotAttempted(NotAttempted::Interrupted))
                ),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn an_interrupted_phase_is_aborted_at_its_stage_under_apply_and_in_error_under_destroy() {
        // A destroy takes the stages and their handlers in the order of the chain.
        for (action, during, status, aborted_at) in [
            (
                Action::Apply,
                "first",
                Status::Aborted,
                Some(Stage::Resource),
            ),
            (Action::Destroy, "first", Status::Error, None),
        ] {
            let programs = Recording::interrupting(during);

            let (outcomes, _) = interrupted_run(
                &programs,
                Setup {
                    entries: interruptible(),
                    action,
                    ..Setup::default()
                },
            );

            assert_eq!(outcomes[0].status, status, "{action}");
            assert_eq!(outcomes[0].aborted_at, aborted_at, "{action}");
            assert!(interrupted(&outcomes[0]), "{action}: {outcomes:?}");
        }
    }

    #[test]
    fn an_interrupted_command_that_exits_non_zero_ends_the_run_as_an_interrupt_and_no_failure() {
        for (action, status, aborted_at) in [
            (Action::Apply, "aborted", Some(Stage::Resource)),
            (Action::Destroy, "error", None),
            (Action::Clean, "error", None),
        ] {
            // The exit of a command that SIGINT ended.
            let programs = Recording {
                exits: vec![("/ws/alpha", "first", -2)],
                ..Recording::interrupting("first")
            };
            let entries = entry(
                "resource",
                "feature-environment",
                "pair",
                "apply = [\"first\", \"second\"]\ndestroy = [\"first\", \"second\"]\n\
                 clean = [\"first\", \"second\"]",
            );

            let (outcomes, events) = interrupted_run(
                &programs,
                Setup {
                    entries,
                    action,
                    envs: &["alpha", "beta"],
                    ..Setup::default()
                },
            );

            assert_eq!(commands(&programs), ["alpha first"], "{action}");
            let result = events
                .iter()
                .find(|event| event["type"] == "handler_result")
                .expect("a result");
            assert_eq!(
                result["runs"],
                serde_json::json!([{"cwd": "/ws/alpha", "exit_status": -2}]),
                "{action}"
            );
            let closing = events
                .iter()
                .find(|event| event["type"] == "finished")
                .expect("a close");
            assert_eq!(closing["status"], status, "{action}");
            assert_eq!(closing["stop"]["kind"], "interrupted", "{action}");
            assert_eq!(outcomes[0].aborted_at, aborted_at, "{action}");
            assert!(
                matches!(
                    outcomes[1].stop,
                    Some(Stop::NotAttempted(NotAttempted::Interrupted))
                ),
                "{action}: {outcomes:?}"
            );
        }
    }

    #[test]
    fn an_interrupt_found_after_the_launch_of_a_cached_scope_starts_no_command() {
        let programs = Recording::default();
        programs.interrupts.defer();

        let (outcomes, events) = interrupted_run(
            &programs,
            Setup {
                entries: [applying("resource", "create"), applying("data", "load")].concat(),
                interrupt_at_event: Some("subtarget_started data"),
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha create"]);
        assert!(interrupted(&outcomes[0]), "{outcomes:?}");
        assert_eq!(outcomes[0].aborted_at, Some(Stage::Data));
        assert_eq!(names(&outcomes[0].not_attempted), ["load"]);
        let results = events
            .iter()
            .filter(|event| event["type"] == "handler_result")
            .count();
        assert_eq!(results, 1, "{events:?}");
    }

    #[test]
    fn an_interrupted_apply_leg_of_a_reset_aborts_the_phase_at_its_stage() {
        let programs = Recording::interrupting("up");

        let (outcomes, _) = interrupted_run(
            &programs,
            Setup {
                entries: entry(
                    "resource",
                    "feature-environment",
                    "pair",
                    "apply = \"up\"\ndestroy = \"down\"",
                ),
                action: Action::Reset,
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha down", "alpha up"]);
        assert_eq!(outcomes[0].status, Status::Aborted);
        assert_eq!(outcomes[0].aborted_at, Some(Stage::Resource));
    }

    #[test]
    fn an_interrupt_during_the_last_command_of_a_run_still_ends_it_as_interrupted() {
        let programs = Recording::interrupting("load");

        let (outcomes, _) = interrupted_run(
            &programs,
            Setup {
                entries: applying("data", "load"),
                ..Setup::default()
            },
        );

        assert!(interrupted(&outcomes[0]), "{outcomes:?}");
        assert!(outcomes[0].not_attempted.is_empty());
    }

    #[test]
    fn an_interrupt_starts_no_later_working_directory() {
        let programs = Recording::interrupting("sweep");
        let entries = entry(
            "resource",
            "feature-worktree",
            "trees",
            "apply = \"up\"\nclean = \"sweep\"",
        );

        let (outcomes, events) = interrupted_run(
            &programs,
            Setup {
                entries,
                action: Action::Clean,
                dirs: &["alpha"],
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha/web sweep"]);
        assert!(
            brief(&events).contains(&"handler_result trees clean 0".to_owned()),
            "{events:?}"
        );
        assert_eq!(outcomes[0].status, Status::Error);
    }

    #[test]
    fn an_interrupted_destroy_leg_of_a_reset_starts_no_apply_leg() {
        let programs = Recording::interrupting("down");

        let (outcomes, _) = interrupted_run(
            &programs,
            Setup {
                entries: entry(
                    "resource",
                    "feature-environment",
                    "pair",
                    "apply = \"up\"\ndestroy = \"down\"",
                ),
                action: Action::Reset,
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), ["alpha down"]);
        assert_eq!(outcomes[0].status, Status::Error);
        assert_eq!(outcomes[0].aborted_at, None);
    }

    #[test]
    fn an_interrupted_workspace_phase_leaves_every_environment_unattempted_for_the_interrupt() {
        let programs = Recording::interrupting("shared");
        let entries = [
            entry("resource", "workspace", "shared", "apply = \"shared\""),
            applying("data", "load"),
        ]
        .concat();

        let (outcomes, _) = interrupted_run(
            &programs,
            Setup {
                entries,
                ..Setup::default()
            },
        );

        assert_eq!(programs.starts(), owned(&[("/ws", "shared")]));
        assert!(
            matches!(
                outcomes[1].stop,
                Some(Stop::NotAttempted(NotAttempted::Interrupted))
            ),
            "{outcomes:?}"
        );
    }

    #[test]
    fn an_interrupted_lookup_ends_the_run_as_an_interrupt_and_no_precondition() {
        let programs = Recording::interrupting("read-shared");

        let (outcomes, events) = interrupted_run(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                envs: &["alpha", "beta"],
                ..Setup::default()
            },
        );

        assert_eq!(commands(&programs), Vec::<String>::new());
        assert_eq!(
            *programs.lookups.lock().expect("the lookups"),
            ["read-shared"]
        );
        assert!(interrupted(&outcomes[0]), "{outcomes:?}");
        assert_eq!(outcomes[0].status, Status::Aborted);
        assert_eq!(outcomes[0].aborted_at, Some(Stage::Resource));
        assert_eq!(names(&outcomes[0].not_attempted), ["create"]);
        assert!(
            events.iter().all(|event| event["type"] != "handler_result"
                && event["stop"]["kind"] != "precondition"),
            "{events:?}"
        );
    }

    #[test]
    fn a_missing_environment_is_still_reported_after_an_interrupt() {
        let programs = Recording::interrupting("create");

        let (_, events) = interrupted_run(
            &programs,
            Setup {
                entries: applying("resource", "create"),
                missing: &["delta"],
                ..Setup::default()
            },
        );

        let briefs = brief(&events);
        assert_eq!(
            briefs[briefs.len() - 2..],
            ["started delta", "finished error"]
        );
        let last = events.last().expect("an event");
        assert_eq!(last["stop"]["kind"], "precondition");
        assert_eq!(last["not_attempted"][0]["name"], "create");
    }

    /// The consumers of `scopes` asked for `alpha`, and the lookups its program port ran.
    fn lookups_of(asks: &[Option<Consumer>]) -> usize {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());
        let programs = Lookup::default();
        let dispatch = fixture.ports(&programs);
        let ports = Ports {
            files: &fixture.files,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let mut scopes = Scopes::new(BTreeMap::from([("alpha".to_owned(), 1)]));
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        for ask in asks {
            let answered = match *ask {
                Some(consumer) => scopes
                    .get(&dispatch, &mut diagnostics, "alpha", consumer)
                    .is_ok(),
                None => scopes
                    .launch(
                        &ports,
                        &fixture.interrupts,
                        &fixture.workspace,
                        &mut diagnostics,
                        "alpha",
                    )
                    .is_ok(),
            };
            assert!(answered);
        }
        programs.count()
    }

    #[test]
    fn a_launch_asked_through_either_way_is_one_computation() {
        let get = Some(Consumer::Launch);

        assert_eq!(lookups_of(&[get, None]), 1);
        assert_eq!(lookups_of(&[None, get]), 1);
    }

    #[test]
    fn an_observation_runs_no_lookup_and_leaves_the_launch_uncomputed() {
        let observe = Some(Consumer::Observe);

        assert_eq!(lookups_of(&[observe, observe]), 0);
        assert_eq!(lookups_of(&[observe, None]), 1);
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
