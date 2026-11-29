//! The environments present, as `ws list` reports them: each with its index, path, and feature branch.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config_load;
use crate::config_model::{ProjectRepository, Workspace};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::drift;
use crate::env_create::worktree::{head_branch, setting};
use crate::env_index;
use crate::environments;
use crate::git::GitFailure;
use crate::logging::Level;
use crate::ports::Ports;
use crate::state_registry;
use crate::termination::{ConfigError, InternalError, RepoError};
use crate::workspace_files::location;

/// The origin of the records of the registry findings.
const FINDINGS_ORIGIN: &str = "env_index";

/// One environment present.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Listed {
    pub name: String,
    /// The index the registry records for the name, else the one the name is suggested.
    pub index: i64,
    pub path: PathBuf,
    /// The branch of `origin` that the first worktree to follow one follows.
    pub feature_branch: Option<String>,
    /// How many different branches of `origin` the worktrees follow.
    pub distinct_remote_count: u32,
}

/// The environments of a workspace, in listing order, with the workspace as loaded.
#[derive(Debug)]
pub(crate) struct Listing {
    pub workspace: Workspace,
    pub listed: Vec<Listed>,
}

/// Why the environments were not listed.
#[derive(Debug, thiserror::Error)]
pub enum EnvListError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A git call made to read the branch of a worktree failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for EnvListError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for EnvListError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<GitFailure> for EnvListError {
    fn from(failure: GitFailure) -> Self {
        match failure {
            GitFailure::Repo(error) => Self::Repo(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

/// The environments present in the workspace of `start`, by ascending index.
///
/// The drift notice is written after the load, and then one warning for each finding on the env index
/// registry. The branches of an environment are read from the git configuration of its worktrees of the
/// projects that are not pinned, so no network is reached and nothing is written. A worktree that is absent or
/// detached, or whose branch follows no branch of `origin`, has none. A git call that fails ends the listing.
pub(crate) fn list(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
) -> Result<Listing, EnvListError> {
    let workspace = config_load::load(ports.files, start)?;
    let root = &workspace.root;
    let config = &workspace.config;
    let drift = drift::detect(ports.files, root, &config.project_repositories)?;
    if let Some(line) = drift::notice_line(&drift) {
        diagnostics::notice(diagnostics.err, &line);
    }

    let registry = state_registry::read_in_order(ports.files, root)?;
    let aliases = &config.ports.env_aliases;
    let slots = env_index::saturating_u32(config.ports.envs_per_workspace);
    for finding in env_index::findings(aliases, slots, &registry) {
        diagnostics::record(
            diagnostics.err,
            diagnostics.log,
            &Record {
                level: Level::Warning,
                origin: FINDINGS_ORIGIN,
                message: &finding.to_string(),
                only_when_switched: false,
            },
        );
    }

    let present = environments::present(ports.files, root, config, &registry)?;
    let recorded: BTreeMap<String, i64> = registry.into_iter().collect();
    let mut listed = Vec::with_capacity(present.len());
    for name in present {
        let branches = branches(ports, root, &name, &config.project_repositories)?;
        let distinct: BTreeSet<&String> = branches.iter().collect();
        listed.push(Listed {
            index: env_index::lookup(&name, aliases, slots, &recorded).index,
            path: root.join(&name),
            distinct_remote_count: u32::try_from(distinct.len()).unwrap_or(u32::MAX),
            feature_branch: branches.into_iter().next(),
            name,
        });
    }
    Ok(Listing { workspace, listed })
}

/// The branches of `origin` that the worktrees of `env` follow, in the order of `projects`: one for each
/// project that is not pinned and whose worktree follows one.
fn branches(
    ports: &Ports<'_>,
    root: &Path,
    env: &str,
    projects: &[ProjectRepository],
) -> Result<Vec<String>, GitFailure> {
    let mut found = Vec::new();
    for project in projects.iter().filter(|project| !project.pinned) {
        let repo = project.common.name.as_str();
        let path = location(root, &Path::new(env).join(repo));
        if !ports.files.exists(&path.join(".git")) {
            continue;
        }
        let Some(head) = head_branch(ports.programs, ports.tracer, repo, &path)? else {
            continue;
        };
        let read = |name: &str| {
            let key = format!("branch.{head}.{name}");
            setting(ports.programs, ports.tracer, repo, &path, &key)
        };
        let (remote, merge) = (read("remote")?, read("merge")?);
        if remote.as_deref() != Some("origin") {
            continue;
        }
        if let Some(branch) = merge
            .as_deref()
            .and_then(|merge| merge.strip_prefix("refs/heads/"))
        {
            found.push(branch.to_owned());
        }
    }
    Ok(found)
}
