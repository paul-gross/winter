//! The steps of `ws init` that project the adopted extensions onto the harnesses, by the skill pass and then the
//! agent pass, and retract the opted-out ones, and the delivery of a projection warning's log record.
//!
//! Beyond the boundary of `harness`, it may call `bootstrap` for `InitSink`, `diagnostics`, and `logging` for
//! `Level`; no other module of `harness` does.

use crate::bootstrap::InitSink;
use crate::config_model::Workspace;
use crate::diagnostics::{self, Diagnostics, Record};
use crate::extensions::{
    Contribution, Extension, ExtensionManifest, ExtensionSet, ManifestError, adopts, load_manifest,
    overlap,
};
use crate::harness::agents::{project_agents, retract_agents};
use crate::harness::skills::{project_skills, retract_skills};
use crate::harness::{PassOutcome, RetractOutcome};
use crate::init_events::{Action, Emit, InitEvent};
use crate::logging::Level;
use crate::ports::Ports;
use crate::termination::{RepoMessage, Termination};

const ORIGIN: &str = "harness";

/// Projects the skills and then the agents of the member `extension`, with `extension` as the repo of each
/// event.
///
/// Nothing is read when the workspace's mode does not adopt it for skills. Each pass loads the manifest, and a
/// manifest that fails to load is one `RepoError` of `extension` for each. The agent pass does not run when the
/// skill pass is abandoned. False unless both passes are done; only a refusal of `emit` ends it.
pub(crate) fn project(
    ports: &Ports<'_>,
    workspace: &Workspace,
    extension: &Extension,
    emit: &mut Emit<'_>,
) -> Result<bool, Termination> {
    let mode = workspace.config.adopt_extensions;
    if !adopts(mode, extension, Contribution::Skills) {
        return Ok(true);
    }
    let skills = match loaded(ports, extension, emit)? {
        Some(manifest) => project_skills(
            ports.files,
            ports.writer,
            &workspace.root,
            mode,
            extension,
            &manifest,
            emit,
        )?,
        None => PassOutcome::Failed,
    };
    if skills == PassOutcome::Abandoned {
        return Ok(false);
    }
    let Some(manifest) = loaded(ports, extension, emit)? else {
        return Ok(false);
    };
    let agents = project_agents(
        ports.files,
        ports.writer,
        workspace,
        extension,
        &manifest,
        emit,
    )?;
    Ok(skills == PassOutcome::Done && agents == PassOutcome::Done)
}

/// The manifest of `extension`, or none when it fails to load, which is one `RepoError` of `extension`.
fn loaded(
    ports: &Ports<'_>,
    extension: &Extension,
    emit: &mut Emit<'_>,
) -> Result<Option<ExtensionManifest>, Termination> {
    match load_manifest(ports.files, extension, extension.manifest) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(error) => {
            emit(InitEvent::RepoError {
                repo: extension.name.clone(),
                error: RepoMessage::Manifest(error).to_string(),
            })?;
            Ok(None)
        }
    }
}

/// Hands `event` to `sink`; an agent parse or render warning first writes its warning record, naming the
/// event's repo, its location when it has one, and its detail.
pub(crate) fn deliver(
    event: &InitEvent,
    diagnostics: &mut Diagnostics<'_>,
    sink: &mut InitSink<'_>,
) -> Result<(), Termination> {
    if let InitEvent::RepoAction {
        repo,
        location,
        action: Action::AgentParseWarning | Action::AgentRenderWarning,
        detail,
    } = event
    {
        let message = if location.is_empty() {
            format!("{repo}: {detail}")
        } else {
            format!("{repo}: {location}: {detail}")
        };
        diagnostics::record(
            diagnostics.err,
            diagnostics.log,
            &Record {
                level: Level::Warning,
                origin: ORIGIN,
                message: &message,
                only_when_switched: false,
            },
        );
    }
    sink(event, diagnostics)
}

/// The prefixes the skill pass projects under: one per member of `set.extensions` adopted for skills whose
/// manifest loads, in order. A manifest whose `hooks` is not a table is one warning record naming the member.
pub(crate) fn live_prefixes(
    ports: &Ports<'_>,
    workspace: &Workspace,
    set: &ExtensionSet,
    diagnostics: &mut Diagnostics<'_>,
) -> Vec<String> {
    let mode = workspace.config.adopt_extensions;
    set.extensions
        .iter()
        .filter(|extension| adopts(mode, extension, Contribution::Skills))
        .filter_map(|extension| prefix(ports, extension, diagnostics))
        .collect()
}

/// Removes the skills and agent copies the prefix of the opted-out member `opted_out` owns, unless it overlaps a
/// prefix of `live`; each removal is an event of `opted_out` handed to `sink`.
///
/// Nothing is read when the mode does not adopt it for retraction. A manifest that fails to load retracts
/// nothing and reports nothing, but a `hooks` that is not a table is one warning record naming the member. A
/// failure emits no `RepoError`: false when a skill removal or a directory read failed. An agent copy that
/// cannot be removed stops the agent retraction and leaves the result as it was. Only a refusal of `sink`
/// ends the step.
pub(crate) fn retract(
    ports: &Ports<'_>,
    workspace: &Workspace,
    opted_out: &Extension,
    live: &[String],
    diagnostics: &mut Diagnostics<'_>,
    sink: &mut InitSink<'_>,
) -> Result<bool, Termination> {
    if !adopts(
        workspace.config.adopt_extensions,
        opted_out,
        Contribution::Retraction,
    ) {
        return Ok(true);
    }
    let Some(prefix) = prefix(ports, opted_out, diagnostics) else {
        return Ok(true);
    };
    if live.iter().any(|other| overlap(&prefix, other)) {
        return Ok(true);
    }
    let mut emit = |event: InitEvent| sink(&event, diagnostics);
    let root = &workspace.root;
    let skills = retract_skills(
        ports.files,
        ports.writer,
        root,
        &opted_out.name,
        &prefix,
        &mut emit,
    )?;
    let agents = retract_agents(
        ports.files,
        ports.writer,
        root,
        &opted_out.name,
        &prefix,
        &mut emit,
    )?;
    Ok(!matches!(skills, RetractOutcome::Failed) && !matches!(agents, RetractOutcome::Failed))
}

/// The resolved prefix of `extension`, or none when its manifest fails to load; a `hooks` that is not a table is
/// one warning record naming it.
fn prefix(
    ports: &Ports<'_>,
    extension: &Extension,
    diagnostics: &mut Diagnostics<'_>,
) -> Option<String> {
    match load_manifest(ports.files, extension, extension.manifest) {
        Ok(manifest) => Some(manifest.prefix),
        Err(error @ ManifestError::HooksNotTable { .. }) => {
            let message = format!("{}: {error}", extension.name);
            diagnostics::record(
                diagnostics.err,
                diagnostics.log,
                &Record {
                    level: Level::Warning,
                    origin: ORIGIN,
                    message: &message,
                    only_when_switched: false,
                },
            );
            None
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{self, Write};
    use std::rc::Rc;

    use super::*;
    use crate::logging::Log;

    /// One ordered log of what reached stderr and the sink.
    type Seen = Rc<RefCell<Vec<String>>>;

    /// A stderr that adds each write to the log.
    struct Stderr(Seen);

    impl Write for Stderr {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .borrow_mut()
                .push(format!("stderr {}", String::from_utf8_lossy(bytes)));
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn action(action: Action, location: &str, detail: &str) -> InitEvent {
        InitEvent::RepoAction {
            repo: "kit".into(),
            location: location.into(),
            action,
            detail: detail.into(),
        }
    }

    #[test]
    fn a_warning_s_record_comes_between_the_event_before_it_and_the_warning() {
        let seen = Seen::default();
        let mut err = Stderr(seen.clone());
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let sunk = seen.clone();
        let mut sink = |event: &InitEvent, _: &mut Diagnostics<'_>| {
            if let InitEvent::RepoAction { action, .. } = event {
                sunk.borrow_mut()
                    .push(format!("sink {}", action.wire_name()));
            }
            Ok(())
        };

        for event in [
            action(Action::AgentCreated, "/ws/.claude/agents/kit-a.md", ""),
            action(Action::AgentParseWarning, "/ws/kit/agents/b.md", "bad"),
            action(Action::AgentCreated, "/ws/.codex/agents/kit-a.toml", ""),
            action(Action::AgentRenderWarning, "", "agent c: dropped"),
        ] {
            deliver(&event, &mut diagnostics, &mut sink).unwrap_or_else(|_| panic!("refused"));
        }

        assert_eq!(
            *seen.borrow(),
            [
                "sink agent_created",
                "stderr kit: /ws/kit/agents/b.md: bad\n",
                "sink agent_parse_warning",
                "sink agent_created",
                "stderr kit: agent c: dropped\n",
                "sink agent_render_warning",
            ]
        );
    }
}
