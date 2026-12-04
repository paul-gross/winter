//! The steps of `ws init` that project the adopted extensions onto the harnesses and retract the opted-out ones.
//!
//! Beyond the boundary of `harness`, it may call `bootstrap` for `InitSink`, `diagnostics`, and `logging` for
//! `Level`; no other module of `harness` does.

use crate::bootstrap::InitSink;
use crate::config_model::Workspace;
use crate::diagnostics::{self, Diagnostics, Record};
use crate::extensions::{
    Contribution, Extension, ExtensionSet, ManifestError, adopts, load_manifest, overlap,
};
use crate::harness::agents::retract_agents;
use crate::harness::skills::{project_skills, retract_skills};
use crate::harness::{PassOutcome, RetractOutcome};
use crate::init_events::{Emit, InitEvent};
use crate::logging::Level;
use crate::ports::Ports;
use crate::termination::{RepoMessage, Termination};

const ORIGIN: &str = "harness";

/// Projects the skills of the member `extension`, with `extension` as the repo of each event.
///
/// Nothing is read when the workspace's mode does not adopt it for skills. A manifest that fails to load is one
/// `RepoError` of `extension`. False when the step failed; only a refusal of `emit` ends it.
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
    let manifest = match load_manifest(ports.files, extension, extension.manifest) {
        Ok(manifest) => manifest,
        Err(error) => {
            emit(InitEvent::RepoError {
                repo: extension.name.clone(),
                error: RepoMessage::Manifest(error).to_string(),
            })?;
            return Ok(false);
        }
    };
    let outcome = project_skills(
        ports.files,
        ports.writer,
        &workspace.root,
        mode,
        extension,
        &manifest,
        emit,
    )?;
    Ok(outcome == PassOutcome::Done)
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
