//! The events a provision run reports, and their rendering as NDJSON lines and as text.
//!
//! Progress, results, and outcomes are events of their own. A handler's output is only ever an
//! [`ProvisionEvent::ExecutionOutputLine`], and a diagnostic is no event, so neither is read as a result.

use std::path::{Path, PathBuf};

use serde_json::{Value, json as object};

use crate::diagnostics::Diagnostics;
use crate::provision::execute::{
    HandlerOutcome, NotAttempted, PhaseOutcome, Precondition, Status, StepRef, Stop,
};
use crate::provision::plan::{Notice, ServiceToken};
use crate::provision::preview::Unverified;
use crate::provision::services::{CheckFailure, CheckOutcome};
use crate::provision::{Action, HandlerScope, Stage};
use crate::scope_env::WORKSPACE_SCOPE;
use crate::termination::{ProvisionCommandError, Termination};

/// The `source` of every handler: the workspace configuration declares them all.
pub(crate) const SOURCE: &str = "project";

/// One thing a provision run reports.
#[derive(Debug)]
pub enum ProvisionEvent {
    /// A phase begins. `scope` is its environment, or `workspace`; `envs` are the environments it serves.
    Started {
        scope: String,
        stages: Vec<Stage>,
        action: Action,
        envs: Vec<String>,
    },
    SubtargetStarted {
        stage: Stage,
    },
    NoHandlers {
        stage: Stage,
    },
    /// The check of the services `stage` requires; `outcome` is `None` when the check was bypassed.
    ServiceCheck {
        stage: Stage,
        required: Vec<ServiceToken>,
        outcome: Option<CheckOutcome>,
    },
    ExecutionStarted {
        label: String,
        action: Action,
        cwd: PathBuf,
    },
    ExecutionOutputLine {
        label: String,
        line: String,
    },
    /// `exit` is negative when a signal ended the command.
    ExecutionCompleted {
        label: String,
        action: Action,
        exit: i32,
    },
    ExecutionError {
        label: String,
        error: String,
    },
    HandlerResult(HandlerOutcome),
    HandlerWarn {
        stage: Stage,
        scope: HandlerScope,
        label: String,
        name: Option<String>,
        notice: WarnKind,
    },
    PlanHandler(PlannedLeg),
    /// A phase ends.
    Finished(PhaseOutcome),
}

/// What a handler is warned about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarnKind {
    Notice(Notice),
    /// Reported by a preview alone.
    ProjectMissing {
        project: String,
        path: PathBuf,
    },
}

/// One leg a preview says a run would make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedLeg {
    pub stage: Stage,
    pub scope: HandlerScope,
    pub label: String,
    pub name: Option<String>,
    pub action: Action,
    pub commands: Vec<String>,
    pub required_services: Vec<String>,
    /// What the service check would do.
    pub service_check_preview: Option<String>,
    /// The working directory, described for a reader.
    pub cwd: String,
    /// Every directory the leg would run in.
    pub cwds: Vec<PathBuf>,
    /// Whether every environment shares what the handler changes.
    pub shared: bool,
    pub project: Option<String>,
    pub unverified: Vec<Unverified>,
}

/// Receives each event in order, with the invocation's stderr. An error means nothing more can be written.
pub type ProvisionSink<'s> =
    dyn FnMut(&ProvisionEvent, &mut Diagnostics<'_>) -> Result<(), Termination> + 's;

/// The stream for a human-readable event row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextStream {
    Stdout,
    Stderr,
}

/// The NDJSON line of `event`, without its newline.
pub fn json(event: &ProvisionEvent) -> Value {
    match event {
        ProvisionEvent::Started {
            scope,
            stages,
            action,
            envs,
        } => {
            let subtargets: Vec<String> = stages.iter().map(Stage::to_string).collect();
            object!({
                "type": "started", "env": scope, "subtargets": subtargets,
                "action": action.to_string(), "envs": envs,
            })
        }
        ProvisionEvent::SubtargetStarted { stage } => {
            object!({"type": "subtarget_started", "subtarget": stage.to_string()})
        }
        ProvisionEvent::NoHandlers { stage } => {
            object!({"type": "no_handlers", "subtarget": stage.to_string()})
        }
        ProvisionEvent::ServiceCheck {
            stage,
            required,
            outcome,
        } => service_check(*stage, required, outcome.as_ref()),
        ProvisionEvent::ExecutionStarted { label, action, cwd } => object!({
            "type": "execution_started", "label": label, "action": action.to_string(),
            "cwd": path(cwd),
        }),
        ProvisionEvent::ExecutionOutputLine { label, line } => {
            object!({"type": "execution_output_line", "label": label, "line": line})
        }
        ProvisionEvent::ExecutionCompleted {
            label,
            action,
            exit,
        } => object!({
            "type": "execution_completed", "label": label, "action": action.to_string(),
            "exit_status": exit,
        }),
        ProvisionEvent::ExecutionError { label, error } => {
            object!({"type": "execution_error", "label": label, "error": error})
        }
        ProvisionEvent::HandlerResult(outcome) => {
            let runs: Vec<Value> = outcome
                .runs
                .iter()
                .map(|run| object!({"cwd": path(&run.cwd), "exit_status": run.exit}))
                .collect();
            object!({
                "type": "handler_result", "subtarget": outcome.stage.to_string(),
                "scope": outcome.scope.to_string(), "source": SOURCE, "name": outcome.name,
                "action": outcome.action.to_string(), "service_check": outcome.service_check,
                "runs": runs, "exit_status": i32::from(!outcome.ok()),
            })
        }
        ProvisionEvent::HandlerWarn {
            stage,
            scope,
            label: _,
            name,
            notice,
        } => object!({
            "type": "handler_warn", "subtarget": stage.to_string(), "scope": scope.to_string(),
            "source": SOURCE, "name": name, "notice": notice_name(notice),
            "message": warning(notice, name.as_deref()),
        }),
        ProvisionEvent::PlanHandler(leg) => {
            let cwds: Vec<String> = leg.cwds.iter().map(|cwd| path(cwd)).collect();
            let unverified: Vec<&str> = leg.unverified.iter().map(unverified_name).collect();
            object!({
                "type": "plan_handler", "would_run": true, "subtarget": leg.stage.to_string(),
                "scope": leg.scope.to_string(), "source": SOURCE, "name": leg.name,
                "commands": leg.commands, "action": leg.action.to_string(),
                "required_services": leg.required_services,
                "service_check_preview": leg.service_check_preview, "cwd": leg.cwd, "cwds": cwds,
                "shared": leg.shared, "project": leg.project, "unverified": unverified,
            })
        }
        ProvisionEvent::Finished(outcome) => {
            let stop = outcome
                .stop
                .as_ref()
                .map(|stop| object!({"kind": stop_kind(stop), "message": stop_message(stop)}));
            let not_attempted: Vec<Value> = outcome
                .not_attempted
                .iter()
                .map(|step| {
                    object!({
                        "subtarget": step.stage.to_string(), "label": step.label,
                        "name": step.name,
                    })
                })
                .collect();
            object!({
                "type": "finished", "status": status_name(outcome.status),
                "aborted_at": outcome.aborted_at.map(|stage| stage.to_string()),
                "stop": stop, "not_attempted": not_attempted,
            })
        }
    }
}

/// The text of `event` in a run of `action`, with the stream it belongs on; `None` when nothing is written.
/// The text may hold several lines, and ends without a newline.
pub fn text(event: &ProvisionEvent, action: Action) -> Option<(TextStream, String)> {
    use TextStream::{Stderr, Stdout};
    Some(match event {
        ProvisionEvent::Started {
            scope,
            stages,
            action: _,
            envs,
        } => {
            let chain: Vec<String> = stages.iter().map(Stage::to_string).collect();
            let mut row = format!("{} '{scope}': {}", verb(action), chain.join(" → "));
            if scope == WORKSPACE_SCOPE {
                row.push_str(&format!(" (shared by {}; runs once)", envs.join(", ")));
            }
            (Stdout, row)
        }
        ProvisionEvent::SubtargetStarted { stage } => (Stdout, format!("\n[{stage}]")),
        ProvisionEvent::NoHandlers { stage } => {
            (Stdout, format!("(no handlers declared for '{stage}')"))
        }
        ProvisionEvent::ServiceCheck {
            stage: _,
            required,
            outcome,
        } => service_row(required, outcome.as_ref()),
        ProvisionEvent::ExecutionStarted { label, action, cwd } => (
            Stdout,
            format!("[{action}] {label} (cwd={})", cwd.display()),
        ),
        ProvisionEvent::ExecutionOutputLine { label: _, line } => (Stdout, line.clone()),
        ProvisionEvent::ExecutionCompleted {
            label,
            action: _,
            exit,
        } => {
            let mark = if *exit == 0 { '✓' } else { '✗' };
            (Stdout, format!("{mark} {label} → exit {exit}"))
        }
        ProvisionEvent::ExecutionError { label, error } => {
            (Stderr, format!("✗ {label} — error: {error}"))
        }
        ProvisionEvent::HandlerResult(_) => return None,
        ProvisionEvent::HandlerWarn {
            stage: _,
            scope: _,
            label,
            name,
            notice,
        } => {
            let name = name.as_deref();
            (
                Stdout,
                format!("! {} — {}", titled(label, name), warning(notice, name)),
            )
        }
        ProvisionEvent::PlanHandler(leg) => (Stdout, planned(leg)),
        ProvisionEvent::Finished(outcome) => finished(outcome),
    })
}

/// The `service_check` line.
fn service_check(stage: Stage, required: &[ServiceToken], outcome: Option<&CheckOutcome>) -> Value {
    let status = match outcome {
        None => "skipped",
        Some(CheckOutcome { failure: None, .. }) => "passed",
        Some(_) => "failed",
    };
    let satisfied = outcome.map_or_else(Vec::new, |outcome| shown(&outcome.satisfied));
    let started: Vec<Value> = outcome
        .map_or(&[][..], |outcome| &outcome.started)
        .iter()
        .map(|started| {
            // A start is one call for one service, so its target is its token.
            let token = started.token.to_string();
            object!({"service": token, "provider": started.provider.name(), "target": token})
        })
        .collect();
    let failure = outcome
        .and_then(|outcome| outcome.failure.as_ref())
        .map(|failure| {
            object!({
                "kind": failure_kind(failure), "message": failure_message(failure),
                "services": failed_services(failure, required),
            })
        });
    object!({
        "type": "service_check", "subtarget": stage.to_string(), "status": status,
        "required": shown(required), "satisfied": satisfied, "started": started,
        "failure": failure,
    })
}

/// The row of a service check.
fn service_row(required: &[ServiceToken], outcome: Option<&CheckOutcome>) -> (TextStream, String) {
    let required = shown(required).join(", ");
    let Some(outcome) = outcome else {
        let row = format!("  services not checked (--no-service-check): {required}");
        return (TextStream::Stdout, row);
    };
    let (stream, mut row) = match &outcome.failure {
        None => (TextStream::Stdout, format!("  services ready: {required}")),
        Some(failure) => (
            TextStream::Stderr,
            format!("  ✗ services: {}", failure_message(failure)),
        ),
    };
    if !outcome.started.is_empty() {
        let started: Vec<String> = outcome
            .started
            .iter()
            .map(|started| started.token.to_string())
            .collect();
        row.push_str(&format!("; started {}, left running", started.join(", ")));
    }
    (stream, row)
}

fn shown(tokens: &[ServiceToken]) -> Vec<String> {
    tokens.iter().map(ServiceToken::to_string).collect()
}

fn failure_kind(failure: &CheckFailure) -> &'static str {
    match failure {
        CheckFailure::NoProvider => "no_provider",
        CheckFailure::Dispatch(_) => "dispatch",
        CheckFailure::Unknown { .. } => "unknown",
        CheckFailure::Scope { .. } => "scope",
        CheckFailure::Start { .. } => "start",
        CheckFailure::NotReady { .. } => "not_ready",
        CheckFailure::Interrupted => "interrupted",
    }
}

fn failure_message(failure: &CheckFailure) -> String {
    match failure {
        CheckFailure::NoProvider => "no service provider is active".to_owned(),
        CheckFailure::Dispatch(error) => error.to_string(),
        CheckFailure::Unknown { tokens } => format!(
            "no active service provider declares {}",
            shown(tokens).join(", ")
        ),
        CheckFailure::Scope { scope, error } => format!("scope {scope}: {}", error.detailed()),
        CheckFailure::Start {
            provider,
            target,
            exit,
            message,
            not_made,
        } => {
            let mut row = format!(
                "{} service provider could not start {target} (exit {exit}): {message}",
                provider.name()
            );
            if !not_made.is_empty() {
                let unmade: Vec<String> = not_made
                    .iter()
                    .map(|(provider, target)| format!("{target} ({})", provider.name()))
                    .collect();
                row.push_str(&format!("; not started: {}", unmade.join(", ")));
            }
            row
        }
        CheckFailure::NotReady {
            timeout,
            unhealthy,
            not_running,
            absent,
            failed_status,
        } => {
            let providers: Vec<String> = failed_status
                .iter()
                .map(|provider| provider.name().to_owned())
                .collect();
            let shortfalls: Vec<String> = [
                ("unhealthy", shown(unhealthy)),
                ("not running", shown(not_running)),
                ("absent", shown(absent)),
                ("status failed for", providers),
            ]
            .into_iter()
            .filter(|(_, names)| !names.is_empty())
            .map(|(what, names)| format!("{what} {}", names.join(", ")))
            .collect();
            format!(
                "services not ready after {} s: {}",
                timeout.as_secs(),
                shortfalls.join("; ")
            )
        }
        CheckFailure::Interrupted => "the service check was interrupted".to_owned(),
    }
}

/// The services `failure` names, each once, of a check of `required`.
fn failed_services(failure: &CheckFailure, required: &[ServiceToken]) -> Vec<String> {
    let named = match failure {
        CheckFailure::NoProvider => shown(required),
        CheckFailure::Unknown { tokens } => shown(tokens),
        CheckFailure::Scope { scope, .. } => required
            .iter()
            .filter(|token| token.scope == *scope)
            .map(ServiceToken::to_string)
            .collect(),
        CheckFailure::Start {
            target, not_made, ..
        } => std::iter::once(target)
            .chain(not_made.iter().map(|(_, target)| target))
            .cloned()
            .collect(),
        CheckFailure::NotReady {
            unhealthy,
            not_running,
            absent,
            ..
        } => [unhealthy, not_running, absent]
            .into_iter()
            .flat_map(|tokens| shown(tokens))
            .collect(),
        CheckFailure::Dispatch(_) | CheckFailure::Interrupted => Vec::new(),
    };
    let mut once = Vec::new();
    for name in named {
        if !once.contains(&name) {
            once.push(name);
        }
    }
    once
}

/// The `would …` row of a planned leg.
fn planned(leg: &PlannedLeg) -> String {
    let mut row = format!(
        "would {}: {}",
        leg.action,
        titled(&leg.label, leg.name.as_deref())
    );
    if let Some(project) = &leg.project {
        row.push_str(&format!(" (project={project})"));
    }
    row.push_str(&format!(" → {}", leg.commands.join(" && ")));
    if !leg.required_services.is_empty() {
        row.push_str(&format!(
            " [requires: {}]",
            leg.required_services.join(", ")
        ));
    }
    row.push_str(&format!(" (cwd={})", leg.cwd));
    row
}

/// The closing rows of a phase: the status, then why it stopped and what never started.
fn finished(outcome: &PhaseOutcome) -> (TextStream, String) {
    let (stream, mut rows) = match (outcome.status, outcome.aborted_at) {
        (Status::Ok, _) => return (TextStream::Stdout, "\nDone.".to_owned()),
        (Status::Aborted, Some(stage)) => (
            TextStream::Stderr,
            format!("\nAborted at sub-target '{stage}'."),
        ),
        // An aborted phase always names its stage.
        (Status::Aborted, None) | (Status::Error, _) => (TextStream::Stderr, "\nError.".to_owned()),
    };
    if let Some(stop) = &outcome.stop {
        rows.push_str(&format!("\n  {}", stop_row(stop)));
    }
    if !outcome.not_attempted.is_empty() {
        let steps: Vec<String> = outcome.not_attempted.iter().map(unstarted).collect();
        rows.push_str(&format!("\n  not attempted: {}", steps.join(", ")));
    }
    (stream, rows)
}

fn unstarted(step: &StepRef) -> String {
    format!(
        "{} ({})",
        titled(&step.label, step.name.as_deref()),
        step.stage
    )
}

/// `<label>[ <name>]`: the label alone can name two handlers.
fn titled(label: &str, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("{label} {name}"),
        None => label.to_owned(),
    }
}

fn path(path: &Path) -> String {
    path.display().to_string()
}

fn verb(action: Action) -> &'static str {
    match action {
        Action::Apply => "Provisioning",
        Action::Destroy => "Destroying",
        Action::Reset => "Resetting",
        Action::Clean => "Cleaning",
    }
}

fn notice_name(notice: &WarnKind) -> &'static str {
    match notice {
        WarnKind::Notice(Notice::NoDestroy) => "no_destroy",
        WarnKind::Notice(Notice::NoClean) => "no_clean",
        WarnKind::Notice(Notice::ResetDegraded) => "reset_degraded",
        WarnKind::Notice(Notice::SharedSkipped) => "shared_skipped",
        WarnKind::ProjectMissing { .. } => "project_missing",
    }
}

/// The wording of a warning to the handler named `name`.
pub(crate) fn warning(notice: &WarnKind, name: Option<&str>) -> String {
    match notice {
        WarnKind::Notice(notice) => notice.message(name),
        WarnKind::ProjectMissing { project, path } => missing_worktree(project, path),
    }
}

pub(crate) fn missing_worktree(project: &str, path: &Path) -> String {
    format!(
        "project worktree {project} does not exist (expected {})",
        path.display()
    )
}

fn unverified_name(unverified: &Unverified) -> &'static str {
    match unverified {
        Unverified::ScopeEnvironment => "scope_environment",
        Unverified::ServiceState => "service_state",
    }
}

pub(crate) fn status_name(status: Status) -> &'static str {
    match status {
        Status::Ok => "ok",
        Status::Aborted => "aborted",
        Status::Error => "error",
    }
}

/// `stop` as `<kind>: <message>`.
pub(crate) fn stop_row(stop: &Stop) -> String {
    format!("{}: {}", stop_kind(stop), stop_message(stop))
}

fn stop_kind(stop: &Stop) -> &'static str {
    match stop {
        Stop::Precondition(_) => "precondition",
        Stop::Interrupted => "interrupted",
        Stop::NotAttempted(_) => "not_attempted",
    }
}

fn stop_message(stop: &Stop) -> String {
    match stop {
        // The wording of the refusal for the same condition.
        Stop::Precondition(Precondition::EnvMissing { env, path }) => {
            ProvisionCommandError::EnvMissing {
                env: env.clone(),
                path: path.clone(),
            }
            .to_string()
        }
        Stop::Precondition(Precondition::ProjectWorktreeMissing {
            label,
            name,
            project,
            path,
        }) => format!(
            "{}: {}",
            titled(label, name.as_deref()),
            missing_worktree(project, path)
        ),
        // The error does not always name its scope.
        Stop::Precondition(Precondition::Scope { scope, error }) => {
            format!("scope {scope}: {}", error.detailed())
        }
        Stop::Interrupted => "the run was interrupted".to_owned(),
        Stop::NotAttempted(NotAttempted::WorkspacePhase) => {
            "the workspace phase did not succeed".to_owned()
        }
        Stop::NotAttempted(NotAttempted::EarlierPrecondition { scope }) => {
            format!("the phase of {scope} stopped on a precondition")
        }
        Stop::NotAttempted(NotAttempted::Interrupted) => {
            "the run was interrupted before this phase".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json as expected;

    use super::*;
    use crate::programs::Exit;
    use crate::provision::execute::CwdRun;
    use crate::provision::plan::{PhaseScope, token};
    use crate::provision::services::Started;
    use crate::scope_env::lookup::{LookupError, LookupFailure};
    use crate::scope_env::resolve::ResolutionError;
    use crate::services::dispatch::DispatchError;
    use crate::services::provider::Backend;
    use crate::termination::EnvError;

    const LABEL: &str = "project/resource[feature-environment]";

    fn started(scope: &str, action: Action, envs: &[&str]) -> ProvisionEvent {
        ProvisionEvent::Started {
            scope: scope.to_owned(),
            stages: vec![Stage::Dependency, Stage::Resource],
            action,
            envs: envs.iter().map(|&env| env.to_owned()).collect(),
        }
    }

    fn result(name: Option<&str>, exits: &[i32]) -> ProvisionEvent {
        ProvisionEvent::HandlerResult(HandlerOutcome {
            stage: Stage::Resource,
            scope: HandlerScope::Environment,
            label: LABEL.to_owned(),
            name: name.map(str::to_owned),
            action: Action::Destroy,
            service_check: None,
            runs: exits
                .iter()
                .map(|&exit| CwdRun {
                    cwd: PathBuf::from("/ws/alpha"),
                    exit,
                })
                .collect(),
            error: None,
        })
    }

    fn warn(name: Option<&str>, notice: WarnKind) -> ProvisionEvent {
        ProvisionEvent::HandlerWarn {
            stage: Stage::Resource,
            scope: HandlerScope::Environment,
            label: LABEL.to_owned(),
            name: name.map(str::to_owned),
            notice,
        }
    }

    fn leg() -> PlannedLeg {
        PlannedLeg {
            stage: Stage::Data,
            scope: HandlerScope::Worktree,
            label: "project/data[feature-worktree]".to_owned(),
            name: Some("seed".to_owned()),
            action: Action::Reset,
            commands: vec!["drop".to_owned(), "load".to_owned()],
            required_services: vec!["alpha/db".to_owned(), "workspace/cache".to_owned()],
            service_check_preview: Some("alpha/db,workspace/cache".to_owned()),
            cwd: "/ws/alpha/<project-repo> (once per project repo)".to_owned(),
            cwds: vec![
                PathBuf::from("/ws/alpha/api"),
                PathBuf::from("/ws/alpha/web"),
            ],
            shared: false,
            project: Some("api".to_owned()),
            unverified: vec![Unverified::ScopeEnvironment, Unverified::ServiceState],
        }
    }

    fn outcome(
        status: Status,
        aborted_at: Option<Stage>,
        stop: Option<Stop>,
        not_attempted: Vec<StepRef>,
    ) -> ProvisionEvent {
        ProvisionEvent::Finished(PhaseOutcome {
            scope: PhaseScope::Env("alpha".to_owned()),
            status,
            aborted_at,
            stop,
            not_attempted,
        })
    }

    fn unstarted_steps() -> Vec<StepRef> {
        vec![
            StepRef {
                stage: Stage::Resource,
                label: LABEL.to_owned(),
                name: Some("db".to_owned()),
            },
            StepRef {
                stage: Stage::Data,
                label: "project/data[feature-environment]".to_owned(),
                name: None,
            },
        ]
    }

    fn env_missing() -> Stop {
        Stop::Precondition(Precondition::EnvMissing {
            env: "alpha".to_owned(),
            path: PathBuf::from("/ws/alpha"),
        })
    }

    fn stdout(row: &str) -> Option<(TextStream, String)> {
        Some((TextStream::Stdout, row.to_owned()))
    }

    fn stderr(row: &str) -> Option<(TextStream, String)> {
        Some((TextStream::Stderr, row.to_owned()))
    }

    fn tokens(shown: &[&str]) -> Vec<ServiceToken> {
        shown.iter().map(|shown| token(shown)).collect()
    }

    /// The check of `workspace/cache`, `alpha/db`, and `alpha/web` at the resource stage.
    fn checked(outcome: Option<CheckOutcome>) -> ProvisionEvent {
        ProvisionEvent::ServiceCheck {
            stage: Stage::Resource,
            required: tokens(&["workspace/cache", "alpha/db", "alpha/web"]),
            outcome,
        }
    }

    fn came_to(
        satisfied: &[&str],
        started: &[&str],
        failure: Option<CheckFailure>,
    ) -> Option<CheckOutcome> {
        Some(CheckOutcome {
            satisfied: tokens(satisfied),
            started: started
                .iter()
                .map(|shown| Started {
                    token: token(shown),
                    provider: Backend::Docker,
                })
                .collect(),
            failure,
        })
    }

    #[test]
    fn a_service_check_line_holds_what_was_satisfied_and_started() {
        let required = ["workspace/cache", "alpha/db", "alpha/web"];

        assert_eq!(
            json(&checked(came_to(
                &["workspace/cache", "alpha/web"],
                &["alpha/db"],
                None
            ))),
            expected!({
                "type": "service_check", "subtarget": "resource", "status": "passed",
                "required": required, "satisfied": ["workspace/cache", "alpha/web"],
                "started": [{"service": "alpha/db", "provider": "docker", "target": "alpha/db"}],
                "failure": null,
            })
        );
        assert_eq!(
            json(&checked(None)),
            expected!({
                "type": "service_check", "subtarget": "resource", "status": "skipped",
                "required": required, "satisfied": [], "started": [], "failure": null,
            })
        );
    }

    #[test]
    fn each_check_failure_has_its_kind_message_and_services() {
        let all = ["workspace/cache", "alpha/db", "alpha/web"];
        let collision = || DispatchError::Collision {
            service: "db".to_owned(),
            first: Backend::Docker,
            second: Backend::Tmux,
        };
        let cases: [(CheckFailure, &str, String, &[&str]); 7] = [
            (
                CheckFailure::NoProvider,
                "no_provider",
                "no service provider is active".to_owned(),
                &all,
            ),
            (
                CheckFailure::Dispatch(collision()),
                "dispatch",
                collision().to_string(),
                &[],
            ),
            (
                CheckFailure::Unknown {
                    tokens: tokens(&["alpha/db"]),
                },
                "unknown",
                "no active service provider declares alpha/db".to_owned(),
                &["alpha/db"],
            ),
            (
                CheckFailure::Scope {
                    scope: "alpha".to_owned(),
                    error: Box::new(EnvError::UnknownScope {
                        scope: "alpha".to_owned(),
                    }),
                },
                "scope",
                format!(
                    "scope alpha: {}",
                    EnvError::UnknownScope {
                        scope: "alpha".to_owned()
                    }
                ),
                &["alpha/db", "alpha/web"],
            ),
            (
                CheckFailure::Start {
                    provider: Backend::Tmux,
                    target: "alpha/db".to_owned(),
                    exit: 3,
                    message: "no pane".to_owned(),
                    not_made: vec![(Backend::Tmux, "alpha/web".to_owned())],
                },
                "start",
                "tmux service provider could not start alpha/db (exit 3): no pane; \
                 not started: alpha/web (tmux)"
                    .to_owned(),
                &["alpha/db", "alpha/web"],
            ),
            (
                CheckFailure::NotReady {
                    timeout: Duration::from_secs(120),
                    unhealthy: tokens(&["alpha/db"]),
                    not_running: tokens(&["alpha/db", "alpha/web"]),
                    absent: tokens(&["workspace/cache"]),
                    failed_status: vec![Backend::Docker],
                },
                "not_ready",
                "services not ready after 120 s: unhealthy alpha/db; \
                 not running alpha/db, alpha/web; absent workspace/cache; status failed for docker"
                    .to_owned(),
                &["alpha/db", "alpha/web", "workspace/cache"],
            ),
            (
                CheckFailure::Interrupted,
                "interrupted",
                "the service check was interrupted".to_owned(),
                &[],
            ),
        ];

        for (failure, kind, message, services) in cases {
            let line = json(&checked(came_to(&[], &[], Some(failure))));

            assert_eq!(line["status"], "failed", "{kind}");
            assert_eq!(
                line["failure"],
                expected!({"kind": kind, "message": message, "services": services}),
                "{kind}"
            );
        }
    }

    #[test]
    fn a_service_check_row_says_how_the_check_came_out() {
        let row = |outcome| text(&checked(outcome), Action::Apply);
        let required = "workspace/cache, alpha/db, alpha/web";

        assert_eq!(
            row(came_to(&[], &[], None)),
            stdout(&format!("  services ready: {required}"))
        );
        assert_eq!(
            row(came_to(&[], &["alpha/db", "alpha/web"], None)),
            stdout(&format!(
                "  services ready: {required}; started alpha/db, alpha/web, left running"
            ))
        );
        assert_eq!(
            row(None),
            stdout(&format!(
                "  services not checked (--no-service-check): {required}"
            ))
        );
        assert_eq!(
            row(came_to(&[], &[], Some(CheckFailure::NoProvider))),
            stderr("  ✗ services: no service provider is active")
        );
        assert_eq!(
            row(came_to(&[], &["alpha/db"], Some(CheckFailure::Interrupted))),
            stderr(
                "  ✗ services: the service check was interrupted; started alpha/db, left running"
            )
        );
    }

    #[test]
    fn a_workspace_started_line_lists_every_env_it_serves() {
        assert_eq!(
            json(&started("workspace", Action::Apply, &["alpha", "beta"])),
            expected!({
                "type": "started", "env": "workspace", "subtargets": ["dependency", "resource"],
                "action": "apply", "envs": ["alpha", "beta"],
            })
        );
    }

    #[test]
    fn the_stage_lines_name_their_subtarget() {
        let stage = Stage::Data;
        assert_eq!(
            json(&ProvisionEvent::SubtargetStarted { stage }),
            expected!({"type": "subtarget_started", "subtarget": "data"})
        );
        assert_eq!(
            json(&ProvisionEvent::NoHandlers { stage }),
            expected!({"type": "no_handlers", "subtarget": "data"})
        );
    }

    #[test]
    fn an_execution_started_line_holds_its_working_directory() {
        let event = ProvisionEvent::ExecutionStarted {
            label: LABEL.to_owned(),
            action: Action::Clean,
            cwd: PathBuf::from("/ws/alpha"),
        };
        assert_eq!(
            json(&event),
            expected!({
                "type": "execution_started", "label": LABEL, "action": "clean", "cwd": "/ws/alpha",
            })
        );
    }

    #[test]
    fn an_output_line_and_an_execution_error_hold_their_text() {
        let line = ProvisionEvent::ExecutionOutputLine {
            label: LABEL.to_owned(),
            line: "{\"type\":\"finished\"}".to_owned(),
        };
        assert_eq!(
            json(&line),
            expected!({
                "type": "execution_output_line", "label": LABEL, "line": "{\"type\":\"finished\"}",
            })
        );
        let error = ProvisionEvent::ExecutionError {
            label: LABEL.to_owned(),
            error: "no shell".to_owned(),
        };
        assert_eq!(
            json(&error),
            expected!({"type": "execution_error", "label": LABEL, "error": "no shell"})
        );
    }

    #[test]
    fn an_execution_completed_status_is_the_exit() {
        for exit in [0, 3, -15] {
            let event = ProvisionEvent::ExecutionCompleted {
                label: LABEL.to_owned(),
                action: Action::Apply,
                exit,
            };
            assert_eq!(
                json(&event),
                expected!({
                    "type": "execution_completed", "label": LABEL, "action": "apply",
                    "exit_status": exit,
                })
            );
        }
    }

    #[test]
    fn a_handler_result_line_holds_the_runs_and_whether_the_handler_is_ok() {
        assert_eq!(
            json(&result(None, &[0, 7])),
            expected!({
                "type": "handler_result", "subtarget": "resource", "scope": "feature-environment",
                "source": "project", "name": null, "action": "destroy", "service_check": null,
                "runs": [
                    {"cwd": "/ws/alpha", "exit_status": 0},
                    {"cwd": "/ws/alpha", "exit_status": 7},
                ],
                "exit_status": 1,
            })
        );
        let ok = json(&result(Some("db"), &[0]));
        assert_eq!(ok["name"], "db");
        assert_eq!(ok["exit_status"], 0);
    }

    #[test]
    fn a_handler_warn_line_names_each_notice() {
        let missing = WarnKind::ProjectMissing {
            project: "api".to_owned(),
            path: PathBuf::from("/ws/alpha/api"),
        };
        for (notice, wire, message) in [
            (
                WarnKind::Notice(Notice::NoDestroy),
                "no_destroy",
                "no destroy command declared — skipping",
            ),
            (
                WarnKind::Notice(Notice::NoClean),
                "no_clean",
                "no clean command declared — skipping",
            ),
            (
                WarnKind::Notice(Notice::ResetDegraded),
                "reset_degraded",
                "no reset or destroy command declared — degrading to apply",
            ),
            (
                WarnKind::Notice(Notice::SharedSkipped),
                "shared_skipped",
                "workspace-scope handler shared by every environment — skipped; select it with --name workspace.db",
            ),
            (
                missing,
                "project_missing",
                "project worktree api does not exist (expected /ws/alpha/api)",
            ),
        ] {
            assert_eq!(
                json(&warn(Some("db"), notice)),
                expected!({
                    "type": "handler_warn", "subtarget": "resource",
                    "scope": "feature-environment", "source": "project", "name": "db",
                    "notice": wire, "message": message,
                })
            );
        }
        let unnamed = json(&warn(None, WarnKind::Notice(Notice::NoDestroy)));
        assert_eq!(unnamed["name"], Value::Null);
    }

    #[test]
    fn a_plan_handler_line_holds_every_key() {
        assert_eq!(
            json(&ProvisionEvent::PlanHandler(leg())),
            expected!({
                "type": "plan_handler", "would_run": true, "subtarget": "data",
                "scope": "feature-worktree", "source": "project", "name": "seed",
                "commands": ["drop", "load"], "action": "reset",
                "required_services": ["alpha/db", "workspace/cache"],
                "service_check_preview": "alpha/db,workspace/cache",
                "cwd": "/ws/alpha/<project-repo> (once per project repo)",
                "cwds": ["/ws/alpha/api", "/ws/alpha/web"], "shared": false, "project": "api",
                "unverified": ["scope_environment", "service_state"],
            })
        );
    }

    #[test]
    fn a_finished_line_without_a_stop_holds_null() {
        assert_eq!(
            json(&outcome(Status::Ok, None, None, Vec::new())),
            expected!({
                "type": "finished", "status": "ok", "aborted_at": null, "stop": null,
                "not_attempted": [],
            })
        );
    }

    #[test]
    fn a_finished_line_lists_the_unstarted_steps_in_plan_order() {
        let event = outcome(
            Status::Aborted,
            Some(Stage::Resource),
            Some(Stop::Interrupted),
            unstarted_steps(),
        );
        assert_eq!(
            json(&event),
            expected!({
                "type": "finished", "status": "aborted", "aborted_at": "resource",
                "stop": {"kind": "interrupted", "message": "the run was interrupted"},
                "not_attempted": [
                    {"subtarget": "resource", "label": LABEL, "name": "db"},
                    {
                        "subtarget": "data", "label": "project/data[feature-environment]",
                        "name": null,
                    },
                ],
            })
        );
    }

    #[test]
    fn a_finished_line_gives_each_stop_its_kind_and_message() {
        let worktree = Precondition::ProjectWorktreeMissing {
            label: LABEL.to_owned(),
            name: Some("db".to_owned()),
            project: "api".to_owned(),
            path: PathBuf::from("/ws/alpha/api"),
        };
        let scope = Precondition::Scope {
            scope: "alpha".to_owned(),
            error: Box::new(EnvError::UnknownScope {
                scope: "alpha".to_owned(),
            }),
        };
        let earlier = NotAttempted::EarlierPrecondition {
            scope: "alpha".to_owned(),
        };
        for (stop, kind, message) in [
            (
                env_missing(),
                "precondition",
                "environment alpha does not exist (expected /ws/alpha); run `winter-workspace env create alpha`",
            ),
            (
                Stop::Precondition(worktree),
                "precondition",
                "project/resource[feature-environment] db: project worktree api does not exist (expected /ws/alpha/api)",
            ),
            (
                Stop::Precondition(scope),
                "precondition",
                "scope alpha: unknown scope 'alpha': no env by that name is registered",
            ),
            (
                Stop::NotAttempted(NotAttempted::WorkspacePhase),
                "not_attempted",
                "the workspace phase did not succeed",
            ),
            (
                Stop::NotAttempted(earlier),
                "not_attempted",
                "the phase of alpha stopped on a precondition",
            ),
            (
                Stop::NotAttempted(NotAttempted::Interrupted),
                "not_attempted",
                "the run was interrupted before this phase",
            ),
        ] {
            let line = json(&outcome(Status::Error, None, Some(stop), Vec::new()));
            assert_eq!(line["status"], "error");
            assert_eq!(line["aborted_at"], Value::Null);
            assert_eq!(line["stop"], expected!({"kind": kind, "message": message}));
        }
    }

    #[test]
    fn a_failed_lookup_precondition_gives_the_details_of_the_call() {
        let lookup = LookupError {
            band: "[env.feature]".to_owned(),
            key: "TOKEN".to_owned(),
            command: "fetch token".into(),
            cwd: Path::new("/ws").into(),
            failure: LookupFailure::Exit {
                exit: Exit::Code(2),
                stderr: "denied".to_owned(),
            },
        };
        let stop = Stop::Precondition(Precondition::Scope {
            scope: "alpha".to_owned(),
            error: Box::new(EnvError::Resolution(ResolutionError::Lookup(lookup))),
        });
        let line = json(&outcome(Status::Error, None, Some(stop), Vec::new()));
        assert_eq!(
            line["stop"]["message"],
            "scope alpha: [env.feature] key 'TOKEN': command `fetch token` failed\n  cwd: /ws\n  exit 2\n  stderr: denied"
        );
    }

    #[test]
    fn a_started_row_follows_the_runs_action() {
        for (action, verb) in [
            (Action::Apply, "Provisioning"),
            (Action::Destroy, "Destroying"),
            (Action::Reset, "Resetting"),
            (Action::Clean, "Cleaning"),
        ] {
            assert_eq!(
                text(&started("alpha", action, &["alpha"]), action),
                stdout(&format!("{verb} 'alpha': dependency → resource"))
            );
        }
    }

    #[test]
    fn a_workspace_started_row_says_who_shares_it() {
        let event = started("workspace", Action::Apply, &["alpha", "beta"]);
        assert_eq!(
            text(&event, Action::Apply),
            stdout(
                "Provisioning 'workspace': dependency → resource (shared by alpha, beta; runs once)"
            )
        );
    }

    #[test]
    fn the_progress_rows_go_to_stdout() {
        let label = LABEL.to_owned();
        for (event, row) in [
            (
                ProvisionEvent::SubtargetStarted { stage: Stage::Data },
                "\n[data]".to_owned(),
            ),
            (
                ProvisionEvent::NoHandlers { stage: Stage::Data },
                "(no handlers declared for 'data')".to_owned(),
            ),
            (
                ProvisionEvent::ExecutionStarted {
                    label: label.clone(),
                    action: Action::Apply,
                    cwd: PathBuf::from("/ws/alpha"),
                },
                format!("[apply] {LABEL} (cwd=/ws/alpha)"),
            ),
            (
                ProvisionEvent::ExecutionOutputLine {
                    label: label.clone(),
                    line: "  built".to_owned(),
                },
                "  built".to_owned(),
            ),
            (
                ProvisionEvent::ExecutionCompleted {
                    label: label.clone(),
                    action: Action::Apply,
                    exit: 0,
                },
                format!("✓ {LABEL} → exit 0"),
            ),
            (
                ProvisionEvent::ExecutionCompleted {
                    label,
                    action: Action::Apply,
                    exit: -9,
                },
                format!("✗ {LABEL} → exit -9"),
            ),
        ] {
            assert_eq!(text(&event, Action::Apply), stdout(&row));
        }
    }

    #[test]
    fn an_execution_error_row_goes_to_stderr() {
        let event = ProvisionEvent::ExecutionError {
            label: LABEL.to_owned(),
            error: "no shell".to_owned(),
        };
        assert_eq!(
            text(&event, Action::Apply),
            stderr(&format!("✗ {LABEL} — error: no shell"))
        );
    }

    #[test]
    fn a_handler_result_writes_nothing() {
        assert_eq!(text(&result(None, &[1]), Action::Apply), None);
    }

    #[test]
    fn a_handler_warn_row_names_the_handler() {
        let notice = WarnKind::Notice(Notice::NoDestroy);
        assert_eq!(
            text(&warn(Some("db"), notice.clone()), Action::Destroy),
            stdout(&format!(
                "! {LABEL} db — no destroy command declared — skipping"
            ))
        );
        assert_eq!(
            text(&warn(None, notice), Action::Destroy),
            stdout(&format!(
                "! {LABEL} — no destroy command declared — skipping"
            ))
        );
    }

    #[test]
    fn a_plan_row_shows_what_would_run() {
        assert_eq!(
            text(&ProvisionEvent::PlanHandler(leg()), Action::Reset),
            stdout(
                "would reset: project/data[feature-worktree] seed (project=api) → drop && load [requires: alpha/db, workspace/cache] (cwd=/ws/alpha/<project-repo> (once per project repo))"
            )
        );
        let bare = PlannedLeg {
            name: None,
            project: None,
            commands: vec!["load".to_owned()],
            required_services: Vec::new(),
            cwd: "/ws/alpha".to_owned(),
            ..leg()
        };
        assert_eq!(
            text(&ProvisionEvent::PlanHandler(bare), Action::Reset),
            stdout("would reset: project/data[feature-worktree] → load (cwd=/ws/alpha)")
        );
    }

    #[test]
    fn only_an_ok_finished_row_goes_to_stdout() {
        let row = |event| text(&event, Action::Apply);
        assert_eq!(
            row(outcome(Status::Ok, None, None, Vec::new())),
            stdout("\nDone.")
        );
        assert_eq!(
            row(outcome(
                Status::Aborted,
                Some(Stage::Data),
                None,
                Vec::new()
            )),
            stderr("\nAborted at sub-target 'data'.")
        );
        assert_eq!(
            row(outcome(Status::Error, None, None, Vec::new())),
            stderr("\nError.")
        );
    }

    #[test]
    fn a_finished_row_gives_the_stop_and_the_unstarted_steps() {
        let event = outcome(Status::Error, None, Some(env_missing()), unstarted_steps());
        assert_eq!(
            text(&event, Action::Apply),
            stderr(&format!(
                "\nError.\n  precondition: environment alpha does not exist (expected /ws/alpha); run `winter-workspace env create alpha`\n  not attempted: {LABEL} db (resource), project/data[feature-environment] (data)"
            ))
        );
    }
}
