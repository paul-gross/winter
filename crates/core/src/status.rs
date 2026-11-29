//! The state of a workspace's checkouts: the probe of one worktree, the snapshot of every environment, source
//! checkout, and standalone with the drift of the workspace, and the exit code of that snapshot.
//!
//! Nothing is fetched, and nothing is written to a repository or a file.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::{Path, PathBuf};

use crate::config_load;
use crate::config_model::{DashboardLayout, ProjectRepository, Workspace};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::drift::{self, Drift};
use crate::env_index;
use crate::env_selection::EnvRule;
use crate::environments;
use crate::fan_out::{Group, Message, STATUS_PROBES, fan_out};
use crate::git::{self, GitFailure, REPO_ATTRIBUTE, REPO_ERROR_TYPE, STATUS_SPAN};
use crate::locations;
use crate::logging::Level;
use crate::pins::outcome::rendered;
use crate::pins::snapshot::{PinSnapshot, snapshot};
use crate::ports::Ports;
use crate::programs::RunPrograms;
use crate::prune::{self, Orphan};
use crate::refresh;
use crate::state_registry;
use crate::targets::{self, Pattern, Selection};
use crate::termination::{
    ConfigError, GitOperation, InternalError, RepoError, StatusCollectionError, Termination,
};
use crate::workspace_files::{PROJECTS_DIR, location};

/// The module a record of the snapshot names as its origin.
const ORIGIN: &str = "status";

/// What the drift of a declared project that has no directory reads.
const MISSING_DRIFT: &str = "missing from projects/";

/// What the drift of a directory no project declares reads.
const UNDECLARED_DRIFT: &str = "undeclared in config";

/// The state of one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRow {
    /// The name of the repository the worktree is of.
    pub repo: String,
    /// The branch `HEAD` is on; `None` when it is detached.
    pub branch: Option<String>,
    /// The upstream the branch is configured to track, whether or not it was fetched.
    pub upstream: Option<String>,
    /// The commits of `HEAD` that `origin/<main_branch>` lacks.
    pub ahead: u64,
    /// The commits of `origin/<main_branch>` that `HEAD` lacks.
    pub behind: u64,
    /// The commits of `HEAD` that the upstream lacks.
    pub tracking_ahead: u64,
    /// The commits of the upstream that `HEAD` lacks.
    pub tracking_behind: u64,
    /// Whether git counted against the upstream. Without it both tracking counts are 0.
    pub tracking_ref_present: bool,
    /// The paths that differ in the index, the unmerged ones among them.
    pub staged: u64,
    /// The paths that differ in the working tree, the unmerged ones among them.
    pub unstaged: u64,
    /// The untracked files.
    pub untracked: u64,
    /// The distinct staged and unstaged paths, plus the untracked files.
    pub dirty: u64,
    /// The subject of the commit `HEAD` names, read only when `ahead` is not 0.
    pub last_commit_subject: Option<String>,
    /// Whether the repository is pinned.
    pub pinned: bool,
    /// The main branch `ahead` and `behind` are counted against.
    pub main_branch: String,
}

/// What one probe of a worktree read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    pub row: WorktreeRow,
    /// Whether the branch has no commit yet, which no field of the row tells.
    pub unborn: bool,
}

/// The state of the worktree at `path`, of the repository `repo`, against the branch `main_branch` of its remote
/// `origin`. `pinned` and `main_branch` are carried into the row as given.
///
/// One `git status` reads the branch, its tracking, and the changes. The commits ahead and behind are 0 and 0
/// when `main_branch` is empty or `origin/<main_branch>` does not resolve. A branch with no commit yet is
/// neither ahead nor behind and has no last commit subject, and nothing further is asked of git for it.
///
/// One `git status` operation span covers every call. The caller probes only a location that is a repository.
pub fn probe(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    main_branch: &str,
    pinned: bool,
) -> Result<Probed, GitFailure> {
    in_status_span(ports, repo, || {
        read(ports.programs, repo, path, main_branch, pinned)
    })
}

/// Runs `calls` under one `git status` operation span of the repository `repo`, marked failed on a repo error.
fn in_status_span<T>(
    ports: &Ports<'_>,
    repo: &str,
    calls: impl FnOnce() -> Result<T, GitFailure>,
) -> Result<T, GitFailure> {
    let mut span = ports
        .tracer
        .operation(STATUS_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let answer = calls();
    if matches!(answer, Err(GitFailure::Repo(_))) {
        span.failed(REPO_ERROR_TYPE);
    }
    answer
}

fn read(
    programs: &dyn RunPrograms,
    repo: &str,
    path: &Path,
    main_branch: &str,
    pinned: bool,
) -> Result<Probed, GitFailure> {
    let status = locations::status(programs, path, repo)?;
    let (behind, ahead) = against_main(programs, repo, path, main_branch, status.unborn)?;
    let last_commit_subject = if ahead == 0 {
        None
    } else {
        git::head_subject(programs, path)?
    };
    let (tracking_ahead, tracking_behind) = status.tracking.unwrap_or_default();
    Ok(Probed {
        unborn: status.unborn,
        row: WorktreeRow {
            repo: repo.to_owned(),
            branch: status.branch,
            upstream: status.upstream,
            ahead,
            behind,
            tracking_ahead,
            tracking_behind,
            tracking_ref_present: status.tracking.is_some(),
            staged: status.staged,
            unstaged: status.unstaged,
            untracked: status.untracked,
            dirty: status.dirty,
            last_commit_subject,
            pinned,
            main_branch: main_branch.to_owned(),
        },
    })
}

/// The commits behind and ahead of `origin/<main_branch>`, in that order: 0 and 0 for a branch with no commit
/// and for an empty `main_branch`.
fn against_main(
    programs: &dyn RunPrograms,
    repo: &str,
    path: &Path,
    main_branch: &str,
    unborn: bool,
) -> Result<(u64, u64), GitFailure> {
    if unborn || main_branch.is_empty() {
        return Ok((0, 0));
    }
    Ok(locations::main_behind_and_ahead(
        programs,
        path,
        repo,
        main_branch,
    )?)
}

/// One environment of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvRow {
    pub name: String,
    /// The index the registry records for the name, else the one the name is suggested.
    pub index: i64,
    /// The first port of the environment's index.
    pub port_base: i64,
    /// The branch of `origin` that the first worktree to follow one follows, of the projects not pinned.
    pub feature_branch: Option<String>,
    /// The worktrees the patterns match, in project order.
    pub worktrees: Vec<Probed>,
}

/// The state of a source checkout or a standalone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutRow {
    pub repo: String,
    /// The branch `HEAD` is on; `None` when it is detached, or there is no checkout.
    pub branch: Option<String>,
    pub behind_origin: u64,
    pub ahead_origin: u64,
    pub dirty: u64,
    /// The commits of the local branches that no remote-tracking branch holds.
    pub local_only_commits: u64,
    pub stashes: u64,
}

impl CheckoutRow {
    /// The row of a checkout that is not there.
    fn zeros(repo: &str) -> Self {
        Self {
            repo: repo.to_owned(),
            branch: None,
            behind_origin: 0,
            ahead_origin: 0,
            dirty: 0,
            local_only_commits: 0,
            stashes: 0,
        }
    }

    fn holds_work(&self) -> bool {
        self.behind_origin > 0
            || self.ahead_origin > 0
            || self.dirty > 0
            || self.local_only_commits > 0
            || self.stashes > 0
    }
}

/// A project source checkout that has work or drift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRow {
    pub checkout: CheckoutRow,
    /// How the configuration and `projects/` disagree on the name; empty when they do not.
    pub drift: Vec<String>,
}

/// What a snapshot reads of the workspace as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLevel {
    pub root_path: PathBuf,
    /// The names of the standalones that are extensions, in merged order.
    pub extensions: Vec<String>,
    /// The candidates for removal, in scan order.
    pub orphans: Vec<Orphan>,
    /// The declared projects that have no directory.
    pub drift_missing: Vec<String>,
    /// The directories under `projects/` that no project declares.
    pub drift_undeclared: Vec<String>,
    pub standalone_pins: Vec<PinSnapshot>,
}

/// One read-only view of a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub environments: Vec<EnvRow>,
    /// The source checkouts that have work or drift, then the directories no project declares.
    pub projects: Vec<ProjectRow>,
    pub standalones: Vec<CheckoutRow>,
    pub workspace: WorkspaceLevel,
    /// The configured dashboard layout, and the one it resolves to.
    pub dashboard: (DashboardLayout, DashboardLayout),
    /// What the rows cannot show, for the exit code.
    pub unseen: Unseen,
}

/// What a snapshot holds no row for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unseen {
    /// The matched worktrees that are not there.
    pub missing_worktrees: usize,
    pub missing_standalones: usize,
    /// The standalones whose state could not be read.
    pub failed_standalones: usize,
    pub failed_refreshes: usize,
}

/// Why there is no snapshot.
#[derive(Debug, thiserror::Error)]
pub enum StatusError {
    /// The workspace was not found, or its configuration did not load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// Anything that failed once the configuration had loaded.
    #[error(transparent)]
    Collection(Box<StatusCollectionError>),
}

/// Why the snapshot could not be gathered.
type Cause = Box<dyn Error + Send + Sync>;

/// The failure of a git operation, as the source of a collection error.
fn cause(failure: GitFailure) -> Cause {
    match failure {
        GitFailure::Repo(error) => error,
        GitFailure::Internal(error) => error,
    }
}

/// The patterns given match no worktree.
#[derive(Debug, thiserror::Error)]
#[error("no worktrees match: {patterns}")]
struct NoMatch {
    patterns: String,
}

/// The snapshot of the workspace of `start`.
///
/// Every worktree of every environment present is probed, at most [`STATUS_PROBES`] of one environment at once,
/// and `patterns` filter the rows; with none, every worktree is matched. A worktree or standalone that is not
/// there is warned through `diagnostics` and counted in [`Snapshot::unseen`], as is a standalone whose state
/// cannot be read. `failed_refreshes` is carried into [`Unseen`] as given.
///
/// A workspace that is not found or does not load is [`StatusError::Config`]. Every later failure, `patterns`
/// that match no worktree among them, is [`StatusError::Collection`]; the first probe of a worktree to fail, by
/// environment and then project, ends the collection once the other probes of its environment have run.
pub fn collect(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    failed_refreshes: usize,
) -> Result<Snapshot, StatusError> {
    let workspace = config_load::load(ports.files, start)
        .map_err(|error| StatusError::Config(Box::new(error)))?;
    gather(ports, diagnostics, &workspace, patterns, failed_refreshes)
        .map_err(|source| StatusError::Collection(Box::new(StatusCollectionError { source })))
}

/// The exit code of `snapshot`, where `scoped` tells whether patterns were given.
///
/// 1 when a matched worktree is dirty or missing, or a refresh failed. Without patterns it is also 1 when a
/// source checkout is behind, ahead, dirty, or drifted; a standalone is behind, ahead, dirty, missing, or
/// unread; or the workspace has an orphan or drift. Otherwise 0.
pub fn exit_code(snapshot: &Snapshot, scoped: bool) -> u8 {
    let diverged = |checkout: &CheckoutRow| {
        checkout.behind_origin > 0 || checkout.ahead_origin > 0 || checkout.dirty > 0
    };
    let unseen = &snapshot.unseen;
    let workspace = &snapshot.workspace;
    let matched = unseen.missing_worktrees > 0
        || unseen.failed_refreshes > 0
        || snapshot
            .environments
            .iter()
            .flat_map(|env| &env.worktrees)
            .any(|worktree| worktree.row.dirty > 0);
    let rest = || {
        unseen.missing_standalones > 0
            || unseen.failed_standalones > 0
            || snapshot
                .projects
                .iter()
                .any(|project| diverged(&project.checkout) || !project.drift.is_empty())
            || snapshot.standalones.iter().any(diverged)
            || !workspace.orphans.is_empty()
            || !workspace.drift_missing.is_empty()
            || !workspace.drift_undeclared.is_empty()
    };
    u8::from(matched || (!scoped && rest()))
}

/// Everything of the snapshot of `workspace`, once it has loaded.
fn gather(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    patterns: &[Pattern],
    failed_refreshes: usize,
) -> Result<Snapshot, Cause> {
    let root = &workspace.root;
    let config = &workspace.config;
    let registry = state_registry::read_in_order(ports.files, root)?;
    let drift = drift::detect(ports.files, root, &config.project_repositories)?;
    let present = environments::present(ports.files, root, config, &registry)?;

    let every = [Pattern {
        env: "*".to_owned(),
        repo: "*".to_owned(),
    }];
    let selection = targets::select(
        ports.files,
        diagnostics,
        root,
        config,
        &registry,
        if patterns.is_empty() {
            &every
        } else {
            patterns
        },
        EnvRule::Present,
    )?;
    if !patterns.is_empty() && selection.worktrees.is_empty() && selection.missing.is_empty() {
        let patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| format!("{}/{}", pattern.env, pattern.repo))
            .collect();
        return Err(Box::new(NoMatch {
            patterns: patterns.join(", "),
        }));
    }

    let recorded: BTreeMap<String, i64> = registry.into_iter().collect();
    let slots = env_index::saturating_u32(config.ports.envs_per_workspace);
    let mut environments = Vec::with_capacity(present.len());
    for name in &present {
        let (feature_branch, worktrees) =
            environment(ports, diagnostics, workspace, name, &selection)?;
        if !patterns.is_empty() && worktrees.is_empty() {
            continue;
        }
        let index = env_index::lookup(name, &config.ports.env_aliases, slots, &recorded).index;
        let offset = index.saturating_mul(config.ports.ports_per_env);
        environments.push(EnvRow {
            name: name.clone(),
            index,
            port_base: config.ports.base_port.saturating_add(offset),
            feature_branch,
            worktrees,
        });
    }

    let projects = projects(ports, root, &config.project_repositories, &drift)?;

    let found = targets::standalones(ports.files, diagnostics, root, config);
    let mut standalones = Vec::with_capacity(found.present.len());
    let mut failed_standalones = 0;
    for (name, path) in &found.present {
        match standalone(ports, name, path) {
            Ok(row) => standalones.push(row),
            Err(GitFailure::Repo(error)) => {
                warn_unread(diagnostics, name, &error);
                failed_standalones += 1;
            }
            Err(failure) => return Err(cause(failure)),
        }
    }

    let extensions = config
        .standalone_repositories
        .iter()
        .filter(|standalone| standalone.common.extension)
        .map(|standalone| standalone.common.name.clone())
        .collect();
    let orphans = prune::scan(ports, diagnostics, workspace).orphans;
    let standalone_pins = snapshot(ports, diagnostics, root, &config.standalone_repositories);

    let configured = config.dashboard_layout;
    let resolved = resolved_layout(configured, present.len(), config.project_repositories.len());
    Ok(Snapshot {
        environments,
        projects,
        standalones,
        workspace: WorkspaceLevel {
            root_path: root.clone(),
            extensions,
            orphans,
            drift_missing: drift.missing,
            drift_undeclared: drift.undeclared,
            standalone_pins,
        },
        dashboard: (configured, resolved),
        unseen: Unseen {
            missing_worktrees: selection.missing.len(),
            missing_standalones: found.missing.len(),
            failed_standalones,
            failed_refreshes,
        },
    })
}

/// One worktree to probe.
struct WorktreeTask<'w> {
    project: &'w ProjectRepository,
    path: PathBuf,
    /// Whether the patterns match it, and so whether it has a row.
    matched: bool,
}

/// The feature branch of the environment `name` and the rows of its matched worktrees. Every worktree of the
/// environment is probed; one that is not there is warned, here when `selection` has not already done so.
fn environment(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    name: &str,
    selection: &Selection,
) -> Result<(Option<String>, Vec<Probed>), Cause> {
    let mut tasks = Vec::new();
    for project in &workspace.config.project_repositories {
        let repo = &project.common.name;
        let path = location(&workspace.root, &Path::new(name).join(repo));
        let is_this = |env: &str, other: &str| env == name && other == repo;
        let matched = selection
            .worktrees
            .iter()
            .any(|worktree| is_this(&worktree.env, &worktree.repo));
        let missing = !matched
            && (selection
                .missing
                .iter()
                .any(|(worktree, _)| is_this(&worktree.env, &worktree.repo))
                || targets::warn_if_missing(ports.files, diagnostics, name, repo, &path).is_some());
        if !missing {
            tasks.push(WorktreeTask {
                project,
                path,
                matched,
            });
        }
    }

    let matched: Vec<bool> = tasks.iter().map(|task| task.matched).collect();
    let groups = tasks
        .into_iter()
        .map(|task| Group {
            key: task.path.display().to_string(),
            tasks: vec![task],
        })
        .collect();
    let work = |task: &WorktreeTask<'_>, _: &mut Diagnostics<'_>| {
        let common = &task.project.common;
        probe(
            ports,
            &common.name,
            &task.path,
            &common.main_branch,
            task.project.pinned,
        )
    };
    let results = fan_out(STATUS_PROBES, groups, &work, &mut |message| {
        if let Message::Line(_, line) = message {
            diagnostics::notice(diagnostics.err, line);
        }
        Ok(())
    })
    .map_err(|ending| -> Cause {
        match ending {
            Termination::Internal(error) => error,
            // Nothing here refuses a message, so a panic is the one ending there is.
            other => Box::new(InternalError::unexpected(format!("{other:?}"))),
        }
    })?;

    // The results are in project order, so the first failure is the first of that order.
    let probed: Vec<Probed> = results
        .into_iter()
        .collect::<Result<_, _>>()
        .map_err(cause)?;
    let branch = feature_branch(&probed);
    let rows = probed
        .into_iter()
        .zip(matched)
        .filter_map(|(worktree, matched)| matched.then_some(worktree))
        .collect();
    Ok((branch, rows))
}

/// The branch of `origin` that the first of `worktrees` to follow one follows, the pinned ones aside.
fn feature_branch(worktrees: &[Probed]) -> Option<String> {
    worktrees
        .iter()
        .filter(|worktree| !worktree.row.pinned)
        .find_map(|worktree| worktree.row.upstream.as_deref()?.strip_prefix("origin/"))
        .map(str::to_owned)
}

/// The rows of the source checkouts of `declared` that have work or drift, in order, then one for each
/// directory `drift` finds undeclared.
fn projects(
    ports: &Ports<'_>,
    root: &Path,
    declared: &[ProjectRepository],
    drift: &Drift,
) -> Result<Vec<ProjectRow>, Cause> {
    let mut rows = Vec::new();
    for project in declared {
        let repo = &project.common.name;
        let path = location(root, &Path::new(PROJECTS_DIR).join(repo));
        let checkout =
            source_checkout(ports, repo, &path, &project.common.main_branch).map_err(cause)?;
        let drifted: Vec<String> = drift
            .missing
            .contains(repo)
            .then(|| MISSING_DRIFT.to_owned())
            .into_iter()
            .collect();
        if checkout.holds_work() || !drifted.is_empty() {
            rows.push(ProjectRow {
                checkout,
                drift: drifted,
            });
        }
    }
    let undeclared: BTreeSet<&String> = drift.undeclared.iter().collect();
    rows.extend(undeclared.into_iter().map(|name| ProjectRow {
        checkout: CheckoutRow::zeros(name),
        drift: vec![UNDECLARED_DRIFT.to_owned()],
    }));
    Ok(rows)
}

/// The state of the source checkout at `path` of the project `repo`; all zeros when it is not there.
fn source_checkout(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    main_branch: &str,
) -> Result<CheckoutRow, GitFailure> {
    if !locations::is_repository(ports.files, path) {
        return Ok(CheckoutRow::zeros(repo));
    }
    let (status, (behind, ahead)) = in_status_span(ports, repo, || {
        let status = locations::status(ports.programs, path, repo)?;
        let counts = against_main(ports.programs, repo, path, main_branch, status.unborn)?;
        Ok((status, counts))
    })?;
    let work = git::local_work(ports.programs, ports.tracer, repo, path)?;
    Ok(CheckoutRow {
        repo: repo.to_owned(),
        branch: status.branch,
        behind_origin: behind,
        ahead_origin: ahead,
        dirty: status.dirty,
        local_only_commits: work.commits,
        stashes: work.stashes,
    })
}

/// The state of the standalone `name` at `path`, ahead of and behind what its branch tracks.
fn standalone(ports: &Ports<'_>, name: &str, path: &Path) -> Result<CheckoutRow, GitFailure> {
    let (programs, tracer) = (ports.programs, ports.tracer);
    let branch = git::symbolic_head(programs, tracer, name, path, GitOperation::Tracking)?
        .map(|branch| branch.to_string_lossy().into_owned());
    let dirty = in_status_span(ports, name, || Ok(locations::dirty(programs, path, name)?))?;
    let (ahead, behind) = match refresh::tracking_operand(ports, name, path)? {
        Some(operand) => git::ahead_and_behind(programs, tracer, name, path, &operand)?,
        None => (0, 0),
    };
    let work = git::local_work(programs, tracer, name, path)?;
    Ok(CheckoutRow {
        repo: name.to_owned(),
        branch,
        behind_origin: behind,
        ahead_origin: ahead,
        dirty,
        local_only_commits: work.commits,
        stashes: work.stashes,
    })
}

/// Warns that the standalone `name` has no row, and why.
fn warn_unread(diagnostics: &mut Diagnostics<'_>, name: &str, error: &RepoError) {
    diagnostics::record(
        diagnostics.err,
        diagnostics.log,
        &Record {
            level: Level::Warning,
            origin: ORIGIN,
            message: &format!("could not read the standalone {name}: {}", rendered(error)),
            only_when_switched: false,
        },
    );
}

/// The layout `configured` comes to in a workspace of `envs` environments present and `projects` project
/// entries.
fn resolved_layout(configured: DashboardLayout, envs: usize, projects: usize) -> DashboardLayout {
    match configured {
        DashboardLayout::Auto if envs == 0 => DashboardLayout::ReposAsRows,
        DashboardLayout::Auto if projects == 1 => DashboardLayout::List,
        DashboardLayout::Auto if projects > envs => DashboardLayout::ReposAsRows,
        DashboardLayout::Auto => DashboardLayout::ReposAsColumns,
        chosen => chosen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prune::{Entry, OrphanKind, Scanned};

    fn checkout() -> CheckoutRow {
        CheckoutRow::zeros("api")
    }

    fn worktree(repo: &str, upstream: Option<&str>, pinned: bool) -> Probed {
        Probed {
            unborn: false,
            row: WorktreeRow {
                repo: repo.to_owned(),
                branch: Some("alpha".to_owned()),
                upstream: upstream.map(str::to_owned),
                ahead: 0,
                behind: 0,
                tracking_ahead: 0,
                tracking_behind: 0,
                tracking_ref_present: false,
                staged: 0,
                unstaged: 0,
                untracked: 0,
                dirty: 0,
                last_commit_subject: None,
                pinned,
                main_branch: "main".to_owned(),
            },
        }
    }

    /// A snapshot with a row of each kind and nothing to report.
    fn clean() -> Snapshot {
        Snapshot {
            environments: vec![EnvRow {
                name: "alpha".to_owned(),
                index: 1,
                port_base: 4020,
                feature_branch: None,
                worktrees: vec![worktree("api", None, false)],
            }],
            projects: vec![ProjectRow {
                checkout: CheckoutRow {
                    local_only_commits: 1,
                    stashes: 1,
                    ..checkout()
                },
                drift: Vec::new(),
            }],
            standalones: vec![CheckoutRow {
                local_only_commits: 1,
                stashes: 1,
                ..checkout()
            }],
            workspace: WorkspaceLevel {
                root_path: PathBuf::from("/ws"),
                extensions: Vec::new(),
                orphans: Vec::new(),
                drift_missing: Vec::new(),
                drift_undeclared: Vec::new(),
                standalone_pins: Vec::new(),
            },
            dashboard: (DashboardLayout::Auto, DashboardLayout::List),
            unseen: Unseen {
                missing_worktrees: 0,
                missing_standalones: 0,
                failed_standalones: 0,
                failed_refreshes: 0,
            },
        }
    }

    /// The codes of a clean snapshot changed by `change`, unscoped and then scoped.
    fn codes(change: impl FnOnce(&mut Snapshot)) -> (u8, u8) {
        let mut snapshot = clean();
        change(&mut snapshot);
        (exit_code(&snapshot, false), exit_code(&snapshot, true))
    }

    #[test]
    fn local_only_commits_and_stashes_alone_exit_zero() {
        assert_eq!(codes(|_| {}), (0, 0));
    }

    #[test]
    fn a_dirty_or_missing_worktree_and_a_failed_refresh_exit_one_with_or_without_patterns() {
        assert_eq!(
            codes(|s| s.environments[0].worktrees[0].row.dirty = 1),
            (1, 1)
        );
        assert_eq!(codes(|s| s.unseen.missing_worktrees = 1), (1, 1));
        assert_eq!(codes(|s| s.unseen.failed_refreshes = 1), (1, 1));
    }

    #[test]
    fn a_worktree_that_is_only_ahead_or_behind_exits_zero() {
        let diverged = codes(|s| {
            let row = &mut s.environments[0].worktrees[0].row;
            (
                row.ahead,
                row.behind,
                row.tracking_ahead,
                row.tracking_behind,
            ) = (1, 1, 1, 1);
        });

        assert_eq!(diverged, (0, 0));
    }

    #[test]
    fn what_patterns_do_not_scope_exits_one_only_without_them() {
        let changes: [fn(&mut Snapshot); 12] = [
            |s| s.projects[0].checkout.behind_origin = 1,
            |s| s.projects[0].checkout.ahead_origin = 1,
            |s| s.projects[0].checkout.dirty = 1,
            |s| s.projects[0].drift = vec![UNDECLARED_DRIFT.to_owned()],
            |s| s.standalones[0].behind_origin = 1,
            |s| s.standalones[0].ahead_origin = 1,
            |s| s.standalones[0].dirty = 1,
            |s| s.unseen.missing_standalones = 1,
            |s| s.unseen.failed_standalones = 1,
            |s| {
                s.workspace.orphans.push(Orphan {
                    kind: OrphanKind::BrokenSymlink,
                    path: PathBuf::from("/ws/link"),
                    block: None,
                    retained: None,
                    scanned: Scanned {
                        parent: PathBuf::from("/ws"),
                        entry: Entry::Link,
                    },
                });
            },
            |s| s.workspace.drift_missing = vec!["api".to_owned()],
            |s| s.workspace.drift_undeclared = vec!["old".to_owned()],
        ];

        for (position, change) in changes.into_iter().enumerate() {
            assert_eq!(codes(change), (1, 0), "change {position}");
        }
    }

    #[test]
    fn auto_resolves_by_the_environments_and_the_projects() {
        use DashboardLayout::{Auto, List, ReposAsColumns, ReposAsRows};

        assert_eq!(resolved_layout(Auto, 0, 1), ReposAsRows);
        assert_eq!(resolved_layout(Auto, 2, 1), List);
        assert_eq!(resolved_layout(Auto, 2, 3), ReposAsRows);
        assert_eq!(resolved_layout(Auto, 2, 2), ReposAsColumns);
        for chosen in [List, ReposAsColumns, ReposAsRows] {
            assert_eq!(resolved_layout(chosen, 0, 1), chosen);
        }
    }

    #[test]
    fn the_feature_branch_is_that_of_the_first_unpinned_worktree_that_follows_origin() {
        let worktrees = [
            worktree("pinned", Some("origin/held"), true),
            worktree("local", Some("main"), false),
            worktree("fork", Some("fork/theirs"), false),
            worktree("bare", None, false),
            worktree("api", Some("origin/feature/one"), false),
            worktree("web", Some("origin/two"), false),
        ];

        assert_eq!(feature_branch(&worktrees).as_deref(), Some("feature/one"));
        assert_eq!(feature_branch(&worktrees[..4]), None);
    }
}
