//! The check of `[agent_model_overrides]` against the agents the extensions declare.
//!
//! Beyond the boundary of `agent_models`, it may call `bootstrap` for `InitSink`, `init_events`, `diagnostics`, and
//! `logging` for `Level`.

use std::cell::RefCell;
use std::collections::BTreeSet;

use super::canonical::{SourceError, Uncaught, known_agents};
use crate::bootstrap::InitSink;
use crate::config_model::{AdoptExtensions, Workspace};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::extensions::{Extension, ExtensionSet};
use crate::init_events::{Action, InitEvent};
use crate::logging::Level;
use crate::ports::Ports;
use crate::termination::Termination;

const ORIGIN: &str = "agent_models";
const REPO: &str = "agent_model_overrides";

/// Warns of each override whose agent no extension of `set` declares, in one [`Action::AgentOverrideWarning`].
///
/// With no override configured nothing is read. Otherwise the agents are those of the extensions of `set`
/// whose source exists, under the configured `adopt_extensions`, or `all` when that is `none`. A file that
/// cannot be read or parsed is skipped silently; one that is not UTF-8, and each extension-level failure, is a
/// warning record. The check never fails the invocation; only a refusal of `sink` ends it.
pub(crate) fn check_overrides(
    ports: &Ports<'_>,
    workspace: &Workspace,
    set: &ExtensionSet,
    diagnostics: &mut Diagnostics<'_>,
    sink: &mut InitSink<'_>,
) -> Result<(), Termination> {
    let overrides = &workspace.config.agent_model_overrides;
    if overrides.is_empty() {
        return Ok(());
    }
    let extensions: Vec<&Extension> = set
        .extensions
        .iter()
        .filter(|extension| ports.files.exists(&extension.source))
        .collect();
    let mode = match workspace.config.adopt_extensions {
        AdoptExtensions::None => AdoptExtensions::All,
        mode => mode,
    };
    // Both callbacks report, so the records are gathered in walk order and written once the walk ends.
    let records = RefCell::new(Vec::new());
    let agents = known_agents(
        ports.files,
        &extensions,
        mode,
        &mut |_, path, cause| {
            if let SourceError::NotUtf8 = cause {
                records
                    .borrow_mut()
                    .push(format!("{}: {cause}", path.display()));
            }
        },
        &mut |uncaught| records.borrow_mut().push(uncaught_message(uncaught)),
    );
    for message in records.into_inner() {
        warn(diagnostics, &message);
    }
    let known: BTreeSet<String> = agents.into_iter().map(|known| known.agent.name).collect();
    let unknown: BTreeSet<&str> = overrides
        .iter()
        .map(|declared| declared.agent.as_str())
        .filter(|agent| !known.contains(*agent))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let names = unknown
        .iter()
        .map(|agent| format!("'{agent}'"))
        .collect::<Vec<_>>()
        .join(", ");
    sink(
        &InitEvent::RepoAction {
            repo: REPO.to_owned(),
            location: String::new(),
            action: Action::AgentOverrideWarning,
            detail: format!(
                "unknown agent name(s) in [agent_model_overrides]: {names} (no matching installed agent — check \
                 for a typo or remove the entry)"
            ),
        },
        diagnostics,
    )
}

fn uncaught_message(uncaught: &Uncaught) -> String {
    match uncaught {
        Uncaught::HooksNotTable { extension } => {
            format!("{extension}: the manifest's `hooks` is not a table")
        }
        Uncaught::AgentsDir(cause) => cause.to_string(),
    }
}

fn warn(diagnostics: &mut Diagnostics<'_>, message: &str) {
    diagnostics::record(
        diagnostics.err,
        diagnostics.log,
        &Record {
            level: Level::Warning,
            origin: ORIGIN,
            message,
            only_when_switched: false,
        },
    );
}
