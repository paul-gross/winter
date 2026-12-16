//! Plugin actions: capture at the keypress, admit, validate and launch off the input loop, and report one attributed
//! outcome at session scope. A background action's worker starts the program itself; a terminal action's worker hands
//! it to the input loop, which alone may lend the terminal, and waits for how it ended.
//!
//! The request is the selection of the snapshot the person saw, captured once; navigation afterwards never
//! retargets it. A worker checks the plugin directory and the captured selection against disk, hands the request to
//! the plugin program exactly once under its own trace root, and reports what happened. A plugin's reply, argument
//! vector, request, and output are data: none of them reaches a notice, a history entry, a span, or a diagnostic.

use std::ffi::{OsStr, OsString};
use std::sync::mpsc;

use serde_json::{Value, json};

use super::history::{self, Cause, Failure};
use super::plugin_manifest::{Mode, Scope};
use super::plugins::{PluginRegistry, PluginSource, Recheck, RestartReason};
use super::programs::{self, NonInteractive};
use super::selection::{self, Captured, Refusal, Snapshot};
use super::text::safe;
use super::work::{self, Handoff, Launch, Outcome, SESSION, WorkKind, WorkerPorts};
use super::{Focus, Notice, PluginHandle, Session, Severity, Work};
use crate::programs::{Exit, Outcome as Exchange, Refusal as Declined};
use crate::trace::{
    self, PLUGIN_ACTION_ATTRIBUTE, PLUGIN_ATTRIBUTE, PLUGIN_OUTCOME_ATTRIBUTE,
    PLUGIN_SCOPE_ATTRIBUTE, roots,
};

/// The operation under the action's root that carries its host-assigned identities and the kind of its outcome.
const OPERATION: &str = "plugin action";

const BUSY: &str = "Wait for the current workspace operation to finish";

/// How long a plugin action's notice stays.
const NOTICE: std::time::Duration = std::time::Duration::from_secs(5);

/// How a plugin action ended.
#[derive(Debug)]
pub(crate) enum Ended {
    Succeeded,
    /// The dashboard quit, or the session was interrupted, before the program ended.
    Cancelled,
    /// The plugin directory is no longer where it was registered.
    Restart(RestartReason),
    /// The selection no longer reads as it did when it was captured.
    Refused(Refusal),
    /// The program was not started, or did not exit 0 within its bounds.
    Failed(Exchange),
}

impl Ended {
    /// The kind of ending, as a span records it: a name, never a value.
    fn kind(&self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Cancelled => "cancelled",
            Self::Restart(_) => "restart",
            Self::Refused(_) => "stale",
            Self::Failed(_) => "failed",
        }
    }

    /// Why it did not succeed, without a path, name, argument, or output of anything selected or run.
    fn reason(&self) -> String {
        match self {
            Self::Succeeded => "succeeded".to_owned(),
            Self::Cancelled => "was cancelled before it ended".to_owned(),
            Self::Restart(reason) => format!("{reason}; restart the dashboard"),
            Self::Refused(refusal) => format!("the selection is stale: {}", refused(refusal)),
            Self::Failed(outcome) => exchange_reason(*outcome),
        }
    }
}

fn refused(refusal: &Refusal) -> &'static str {
    match refusal {
        Refusal::Missing { .. } => "its target is missing",
        Refusal::Unreadable { .. } => "its target could not be read",
        Refusal::Changed { .. } => "it changed since it was selected",
        Refusal::IncompleteInventory { .. } => "its worktrees could not all be read",
        Refusal::Unavailable { .. } => "a value of it cannot be given without loss",
    }
}

fn exchange_reason(outcome: Exchange) -> String {
    match outcome {
        Exchange::Success => "succeeded".to_owned(),
        Exchange::Refused(Declined::Command) => "its command is not runnable".to_owned(),
        Exchange::Refused(Declined::Request) => "its request is too large".to_owned(),
        Exchange::Refused(Declined::Unsupported) => {
            "this host cannot run plugin programs".to_owned()
        }
        Exchange::LaunchError(kind) => format!("its program could not be started ({kind})"),
        Exchange::Deadline => "its program did not end in time".to_owned(),
        Exchange::Cancelled => "was cancelled before it ended".to_owned(),
        Exchange::Limit => "its program wrote more output than allowed".to_owned(),
        Exchange::IncompleteInput => "its program ended before it read the request".to_owned(),
        Exchange::Exit(Exit::Code(code)) => format!("its program exited with status {code}"),
        Exchange::Exit(Exit::Signal(signal)) => format!("its program was ended by signal {signal}"),
    }
}

/// What a finished action reports: who ran what, and how it ended.
#[derive(Debug)]
pub(crate) struct Report {
    plugin: String,
    title: String,
    ended: Ended,
}

/// Everything a worker is handed, captured at the keypress.
struct Job {
    plugin: String,
    action: String,
    title: String,
    scope: Scope,
    source: PluginSource,
    registry: PluginRegistry,
    argv: Vec<String>,
    request: Vec<u8>,
    captured: Captured,
}

/// Answers the key of plugin action `handle` pressed in `focus`, over the snapshot the screen showed.
pub(super) fn start(
    session: &mut Session<'_>,
    work: &mut Work<'_, '_>,
    handle: PluginHandle,
    focus: &Focus,
    snapshot: Option<Snapshot<'_>>,
) {
    let Some(entry) = session.plugin_bindings.actions.get(handle).cloned() else {
        return;
    };
    let Some(scope) = selection::resolve_scope(&entry.scopes, &focus.scopes) else {
        return;
    };
    if session.busy(work) {
        notify(session, Severity::Warning, &entry.plugin, BUSY.to_owned());
        return;
    }
    let report = |ended| Report {
        plugin: entry.plugin.clone(),
        title: entry.title.clone(),
        ended,
    };
    let Some(snapshot) = snapshot else {
        finish(
            report(Ended::Refused(Refusal::Unavailable {
                what: "the selection".into(),
            })),
            session,
        );
        return;
    };
    let environment = match &focus.identity {
        selection::FocusIdentity::Environment { environment }
        | selection::FocusIdentity::Worktree { environment, .. } => snapshot
            .environments
            .iter()
            .find(|read| read.name == *environment),
        _ => None,
    };
    let context = match selection::project(snapshot.workspace, environment, &focus.identity, scope)
    {
        Ok(context) => context,
        Err(refusal) => {
            finish(report(Ended::Refused(refusal)), session);
            return;
        }
    };
    let Some(source) = session
        .plugins
        .sources()
        .iter()
        .find(|source| source.is_enabled() && source.id.as_deref() == Some(entry.plugin.as_str()))
        .cloned()
    else {
        return;
    };
    let request = request_json(&context, &entry.action);
    let job = Job {
        plugin: entry.plugin.clone(),
        action: entry.action.clone(),
        title: entry.title.clone(),
        scope,
        source,
        registry: session.plugins.clone(),
        argv: entry.command.argv().to_vec(),
        request: request.to_string().into_bytes(),
        captured: Captured {
            focus: focus.identity.clone(),
            scope,
            context,
        },
    };
    let terminal = (entry.mode == Mode::Terminal).then(|| work.ready());
    let started = work.start_action(roots::PLUGIN_ACTION, move |ports, _| {
        Outcome::PluginAction(Box::new(run(ports, &job, terminal.as_ref())))
    });
    if !started {
        notify(session, Severity::Warning, &entry.plugin, BUSY.to_owned());
    }
}

/// The worker's body: validate against disk, launch once, and say how it ended.
fn run(ports: &WorkerPorts<'_>, job: &Job, terminal: Option<&mpsc::Sender<Handoff>>) -> Report {
    let mut span = ports.tracer.operation(
        OPERATION,
        &[
            (PLUGIN_ATTRIBUTE, &job.plugin),
            (PLUGIN_ACTION_ATTRIBUTE, &job.action),
            (PLUGIN_SCOPE_ATTRIBUTE, job.scope.name()),
        ],
    );
    let ended = dispatch(ports, job, terminal, span.child_context());
    span.set_attribute(PLUGIN_OUTCOME_ATTRIBUTE, ended.kind());
    if !matches!(ended, Ended::Succeeded) {
        span.failed(ended.kind());
    }
    Report {
        plugin: job.plugin.clone(),
        title: job.title.clone(),
        ended,
    }
}

fn dispatch(
    ports: &WorkerPorts<'_>,
    job: &Job,
    terminal: Option<&mpsc::Sender<Handoff>>,
    context: Option<(String, Option<String>)>,
) -> Ended {
    if let Recheck::Restart(reason) = job.registry.recheck(ports.files, &job.source) {
        return Ended::Restart(reason);
    }
    let programs = NonInteractive(ports.programs);
    if let Err(refusal) = selection::confirm(
        ports.files,
        &programs,
        ports.tracer,
        ports.start,
        &job.captured,
    ) {
        return Ended::Refused(refusal);
    }
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    let mut remove: Vec<OsString> = Vec::new();
    trace::lay_context(context, &mut env, &mut remove);
    if let Some(ready) = terminal {
        let launch = Launch {
            args: job.argv.iter().map(OsString::from).collect(),
            cwd: job.source.directory.clone(),
            env,
            remove,
            request: job.request.clone(),
        };
        return match work::hand_over(ready, launch, ports.cancelled) {
            Some(Exchange::Success) => Ended::Succeeded,
            Some(Exchange::Cancelled) | None => Ended::Cancelled,
            Some(other) => Ended::Failed(other),
        };
    }
    let env: Vec<(&OsStr, &OsStr)> = env
        .iter()
        .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
        .collect();
    let remove: Vec<&OsStr> = remove.iter().map(OsString::as_os_str).collect();
    let exchanged = programs::background(
        &programs,
        &job.argv,
        &job.source.directory,
        &job.request,
        &env,
        &remove,
        ports.cancelled,
    );
    match exchanged.outcome {
        Exchange::Success => Ended::Succeeded,
        Exchange::Cancelled => Ended::Cancelled,
        other => Ended::Failed(other),
    }
}

/// The request an action's program reads: the captured context, marked as a call of the action `action`.
fn request_json(context: &selection::Context, action: &str) -> Value {
    let mut request = context.to_json();
    request["kind"] = json!("action");
    request["id"] = json!(action);
    request
}

/// Reports a finished action at session scope: a notice naming the plugin and action, and for a failure a history
/// entry with the typed reason. Focus is never moved.
pub(super) fn finish(report: Report, session: &mut Session<'_>) {
    let Report {
        plugin,
        title,
        ended,
    } = report;
    let (severity, text) = match &ended {
        Ended::Succeeded => (Severity::Information, format!("{} succeeded", safe(&title))),
        Ended::Cancelled => (
            Severity::Warning,
            format!("{} was cancelled before it ended", safe(&title)),
        ),
        failed => {
            let location = format!("Plugin {}: {}", safe(&plugin), safe(&title));
            history::record_notified(
                session,
                Failure {
                    location,
                    repository: None,
                    cause: Cause::Other(failed.reason()),
                    title: "plugin error",
                },
            );
            (
                Severity::Error,
                format!("{} failed: {}", safe(&title), failed.reason()),
            )
        }
    };
    notify(session, severity, &plugin, text);
}

fn notify(session: &mut Session<'_>, severity: Severity, plugin: &str, text: String) {
    let now = session.clock.monotonic();
    session.notices.notify(
        now,
        Notice {
            hidden_on: None,
            batch: None,
            severity,
            title: Some(safe(plugin).into_owned()),
            text,
        },
        NOTICE,
    );
}

/// Whether `ticket` is the session-scoped completion of an action.
pub(super) fn is_action(ticket: &super::work::Ticket) -> bool {
    ticket.screen == SESSION && ticket.kind == WorkKind::PluginAction
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::plugin_manifest;

    /// The first fenced block of `language` under the topic's personal plugin heading.
    fn example(language: &str) -> &'static str {
        let topic = crate::topics::find("dashboard").unwrap().text;
        let (_, section) = topic.split_once("\n### A personal plugin\n").unwrap();
        let (_, block) = section.split_once(&format!("\n```{language}\n")).unwrap();
        block.split_once("\n```\n").unwrap().0
    }

    #[test]
    fn the_dashboard_topic_example_declares_the_actions_it_describes() {
        let decoded = plugin_manifest::decode(example("toml"), Some("nvim")).unwrap();
        assert!(decoded.rejections.is_empty(), "{:?}", decoded.rejections);
        let actions: Vec<_> = decoded
            .manifest
            .actions
            .iter()
            .map(|action| {
                (
                    action.id.as_str(),
                    action.key.as_str(),
                    action.scopes.as_slice(),
                    action.mode,
                )
            })
            .collect();
        let background = Mode::Background;
        let open = [Scope::Worktree, Scope::Standalone];
        let diff = [Scope::Worktree];
        assert_eq!(
            actions,
            [
                ("open", "o", open.as_slice(), background),
                ("diff-env", "D", diff.as_slice(), background),
            ]
        );
    }

    #[test]
    fn the_dashboard_topic_example_request_is_the_one_a_standalone_action_is_sent() {
        let context = selection::Context {
            workspace: selection::WorkspaceInfo {
                root: "/home/me/work/winter".into(),
                main_branch: "main".into(),
            },
            selection: selection::Selection::Standalone(selection::Repository {
                name: "docs".into(),
                path: "/home/me/work/winter/docs".into(),
                main_branch: Some("main".into()),
            }),
        };
        let documented: Value = serde_json::from_str(example("json")).unwrap();
        assert_eq!(documented, request_json(&context, "open"));
    }

    fn endings() -> Vec<Ended> {
        vec![
            Ended::Succeeded,
            Ended::Cancelled,
            Ended::Restart(RestartReason::Moved),
            Ended::Refused(Refusal::Missing {
                target: "/private/target".into(),
            }),
            Ended::Refused(Refusal::Changed {
                what: "/private/path".into(),
            }),
            Ended::Failed(Exchange::Exit(Exit::Code(3))),
            Ended::Failed(Exchange::Exit(Exit::Signal(9))),
            Ended::Failed(Exchange::Deadline),
            Ended::Failed(Exchange::Limit),
            Ended::Failed(Exchange::IncompleteInput),
            Ended::Failed(Exchange::Refused(Declined::Unsupported)),
            Ended::Failed(Exchange::LaunchError(std::io::ErrorKind::NotFound)),
        ]
    }

    #[test]
    fn every_ending_has_its_own_reason_and_none_carries_a_target() {
        let reasons: Vec<String> = endings().iter().map(Ended::reason).collect();
        for (at, reason) in reasons.iter().enumerate() {
            assert!(
                !reasons[at + 1..].contains(reason),
                "{reason} is not distinct"
            );
            assert!(!reason.contains("/private"), "{reason}");
        }
    }
}
