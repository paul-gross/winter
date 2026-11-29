//! The start a coordinated git command shares: the workspace loaded and its worktrees selected.

use std::path::Path;

use crate::config_load;
use crate::diagnostics::{self, Diagnostics};
use crate::drift;
use crate::env_selection::EnvRule;
use crate::files::ReadFiles;
use crate::state_registry;
use crate::targets::{self, Pattern, SelectError, Selection};
use crate::termination::{ConfigError, InternalError};

/// Loads the workspace of `start`, writes the drift notice, and selects the worktrees of `patterns` among the
/// environments they reach under `rule`. The failure is that of the caller's entry.
pub(crate) fn load_and_select<E>(
    files: &dyn ReadFiles,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    rule: EnvRule,
) -> Result<Selection, E>
where
    E: From<ConfigError> + From<InternalError> + From<SelectError>,
{
    let workspace = config_load::load(files, start)?;
    let root = &workspace.root;
    let config = &workspace.config;
    let drift = drift::detect(files, root, &config.project_repositories)?;
    if let Some(line) = drift::notice_line(&drift) {
        diagnostics::notice(diagnostics.err, &line);
    }
    let registry = state_registry::read_in_order(files, root)?;
    let selection = targets::select(files, diagnostics, root, config, &registry, patterns, rule)?;
    Ok(selection)
}
