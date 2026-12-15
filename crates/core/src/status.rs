//! The state of a workspace's checkouts: the probe of one worktree, the snapshot of every environment, source
//! checkout, and standalone with the drift of the workspace and what each nested workspace in a worktree holds,
//! the exit code of that snapshot, its `--json` document and its text, and the entry `status` calls.
//!
//! Nothing is written to a repository or a file here, and nothing is fetched unless the entry is asked to, which
//! it does through the refresh of `fetch`.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config_load;
use crate::config_lock::RefKind;
use crate::config_model::{DashboardLayout, ProjectRepository, Workspace};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::drift::{self, Drift};
use crate::env_index;
use crate::env_selection::EnvRule;
use crate::environments;
use crate::extensions::{self, ExtensionKind};
use crate::fan_out::{Group, Message, STATUS_PROBES, fan_out};
use crate::git::{self, GitFailure, REPO_ATTRIBUTE, REPO_ERROR_TYPE, STATUS_SPAN};
use crate::locations;
use crate::logging::Level;
use crate::nested::Nesting;
use crate::nested::state::{NestedMember, NestedState};
use crate::output;
use crate::pins::outcome::rendered;
use crate::pins::repin::RunEnd;
use crate::pins::snapshot::{PinSnapshot, snapshot};
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::programs::RunPrograms;
use crate::prune::{self, Orphan};
use crate::refresh::{self, FetchEvent, FetchSink, RefreshError, Scope};
use crate::state_registry;
use crate::targets::{self, Pattern, Selection};
use crate::termination::{
    ConfigError, GitOperation, InternalError, RepoError, StatusCollectionError, Termination,
};
use crate::trace::CommandTracer;
use crate::workspace_files::{PROJECTS_DIR, location};

/// The module a record of the snapshot names as its origin.
const ORIGIN: &str = "status";

/// What the drift of a declared project that has no directory reads.
const MISSING_DRIFT: &str = "missing from projects/";

/// What the drift of a directory no project declares reads.
const UNDECLARED_DRIFT: &str = "undeclared in config";

/// The version of the document of a snapshot.
const SCHEMA_VERSION: u32 = 1;

/// What the text shows for a worktree that tracks nothing.
const NO_UPSTREAM: &str = "\u{2014}";

/// What the text shows for the branch of a source checkout or standalone that has none.
const NO_BRANCH: &str = "-";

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
    /// What the nested workspace in the worktree holds; `None` for a project that declares none.
    pub nested: Option<NestedMember>,
}

/// What one probe of a worktree read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    pub row: WorktreeRow,
    /// Whether the branch has no commit yet, which no field of the row tells.
    pub unborn: bool,
    /// The branch, upstream, and head as git wrote them, which the lossy strings of the row cannot give back.
    pub identity: HeadIdentity,
}

/// The bytes of the branch, upstream, and head object id a status header wrote; `None` is a valid null: a detached
/// head, no upstream, or a branch with no commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeadIdentity {
    pub branch: Option<Vec<u8>>,
    pub upstream: Option<Vec<u8>>,
    pub head: Option<Vec<u8>>,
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
    probe_with(
        ports.programs,
        ports.tracer,
        repo,
        path,
        main_branch,
        pinned,
    )
}

/// [`probe`] over the programs and the tracer alone, for a caller that holds no [`Ports`].
pub(crate) fn probe_with(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    main_branch: &str,
    pinned: bool,
) -> Result<Probed, GitFailure> {
    in_status_span(tracer, repo, || {
        read(programs, repo, path, main_branch, pinned)
    })
}

/// Runs `calls` under one `git status` operation span of the repository `repo`, marked failed on a repo error.
fn in_status_span<T>(
    tracer: &dyn CommandTracer,
    repo: &str,
    calls: impl FnOnce() -> Result<T, GitFailure>,
) -> Result<T, GitFailure> {
    let mut span = tracer.operation(STATUS_SPAN, &[(REPO_ATTRIBUTE, repo)]);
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
        identity: HeadIdentity {
            branch: status.raw.branch,
            upstream: status.raw.upstream,
            head: status.raw.oid,
        },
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
            nested: None,
        },
    })
}

/// The commits behind and ahead of `origin/<main_branch>`, in that order: 0 and 0 for a branch with no commit
/// and for an empty `main_branch`.
pub(crate) fn against_main(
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
/// and `patterns` filter the rows; with none, every worktree is matched. Once the environments are probed, each
/// row of a project that declares `nested` is given what [`Nesting::state`] reads of its worktree, at most
/// [`STATUS_PROBES`] reads at once across the environments, with `env` as the environment of this invocation. A
/// nested workspace that cannot be read is told in its row and fails nothing else.
///
/// A worktree or standalone that is not there is warned through `diagnostics`, as is a standalone whose state
/// cannot be read. [`Snapshot::unseen`] counts those standalones and the missing worktrees `patterns` match, not a
/// missing worktree they leave out. `failed_refreshes` is carried into [`Unseen`] as given.
///
/// A workspace that is not found or does not load is [`StatusError::Config`]. Every later failure, `patterns`
/// that match no worktree among them, is [`StatusError::Collection`]; the first probe of a worktree to fail, by
/// environment and then project, ends the collection once the other probes of its environment have run.
pub fn collect(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    failed_refreshes: usize,
) -> Result<Snapshot, StatusError> {
    let workspace = config_load::load(ports.files, start)
        .map_err(|error| StatusError::Config(Box::new(error)))?;
    gather(
        ports,
        env,
        diagnostics,
        &workspace,
        patterns,
        failed_refreshes,
    )
    .map_err(|source| StatusError::Collection(Box::new(StatusCollectionError { source })))
}

/// The exit code of `snapshot`, where `scoped` tells whether patterns were given.
///
/// 1 when a matched worktree is dirty or missing, or a refresh failed. A worktree whose nested workspace is dirty
/// or cannot be read counts as dirty. Without patterns it is also 1 when a source checkout is behind, ahead, dirty,
/// or drifted; a standalone is behind, ahead, dirty, missing, or unread; or the workspace has an orphan or drift.
/// Otherwise 0.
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
            .any(|worktree| counts_as_dirty(&worktree.row));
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

/// Whether `row` has changes of its own, or a nested workspace that is dirty or cannot be read.
fn counts_as_dirty(row: &WorktreeRow) -> bool {
    row.dirty > 0
        || row
            .nested
            .as_ref()
            .is_some_and(|nested| nested.dirty || nested.error.is_some())
}

/// What the entry of `status` came to.
#[derive(Debug)]
pub(crate) enum StatusEnd {
    /// The snapshot was taken.
    Collected {
        /// The `--json` document of the snapshot.
        document: Value,
        /// The text of the snapshot, every line ended by its newline.
        text: String,
        /// The exit code of the snapshot.
        code: u8,
    },
    /// The sink ended the fetch, and nothing was collected.
    Stopped(Termination),
}

/// Takes the snapshot of the workspace of `start` that `patterns` filter, as [`collect`] does, and renders it.
///
/// With `fetch`, the refresh of `fetch` for the projects of the same patterns runs first, each of its events
/// handed to `sink`, and the repositories it failed on count against the exit code. Without it `sink` is not
/// called. An `Err` of the sink ends the fetch, and nothing is collected.
///
/// A workspace that is not found or does not load is [`StatusError::Config`], whether the fetch or the collection
/// meets it. Any other failure of the fetch is [`StatusError::Collection`]. A state registry that cannot be read
/// is a configuration error to the fetch and so [`StatusError::Config`] with `fetch`, while without it the
/// collection meets it, as [`StatusError::Collection`].
pub(crate) fn run(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    fetch: bool,
    sink: &mut FetchSink<'_>,
) -> Result<StatusEnd, StatusError> {
    let mut failed_refreshes = 0;
    if fetch {
        let mut counting = |event: &FetchEvent, diagnostics: &mut Diagnostics<'_>| {
            if matches!(event, FetchEvent::Fetched { result: Err(_), .. }) {
                failed_refreshes += 1;
            }
            sink(event, diagnostics)
        };
        let ended = refresh::fetch(
            ports,
            env,
            diagnostics,
            start,
            patterns,
            Scope::Project,
            &mut counting,
        );
        match ended {
            Ok(RunEnd::Completed { .. }) => {}
            Ok(RunEnd::Stopped(termination)) => return Ok(StatusEnd::Stopped(termination)),
            Err(RefreshError::Config(error)) => return Err(StatusError::Config(error)),
            Err(error) => {
                return Err(StatusError::Collection(Box::new(StatusCollectionError {
                    source: Box::new(error),
                })));
            }
        }
    }
    let snapshot = collect(ports, env, diagnostics, start, patterns, failed_refreshes)?;
    Ok(StatusEnd::Collected {
        document: document(&snapshot),
        text: text(&snapshot),
        code: exit_code(&snapshot, !patterns.is_empty()),
    })
}

/// The version 1 `--json` document of `snapshot`. [`Snapshot::unseen`] is no part of it.
pub(crate) fn document(snapshot: &Snapshot) -> Value {
    let workspace = &snapshot.workspace;
    let (configured, resolved) = snapshot.dashboard;
    let environments: Vec<Value> = snapshot.environments.iter().map(env_document).collect();
    let projects: Vec<Value> = snapshot
        .projects
        .iter()
        .map(|project| {
            let mut document = checkout_document(&project.checkout);
            document["drift"] = json!(project.drift);
            document
        })
        .collect();
    let standalones: Vec<Value> = snapshot.standalones.iter().map(checkout_document).collect();
    let orphans: Vec<Value> = workspace
        .orphans
        .iter()
        .map(|orphan| {
            let notes = orphan.retained.map_or("", |retained| retained.notes());
            prune::orphan_document(orphan, orphan.retained.is_none(), notes)
        })
        .collect();
    let pins: Vec<Value> = workspace.standalone_pins.iter().map(pin_document).collect();
    json!({
        "schema_version": SCHEMA_VERSION,
        "environments": environments,
        "projects": projects,
        "standalones": standalones,
        "workspace": {
            "root_path": workspace.root_path.to_string_lossy(),
            "extensions": workspace.extensions,
            "orphans": orphans,
            "drift_missing": workspace.drift_missing,
            "drift_undeclared": workspace.drift_undeclared,
            "standalone_pins": pins,
        },
        "dashboard": {
            "configured_layout": configured.as_str(),
            "resolved_layout": resolved.as_str(),
        },
    })
}

fn env_document(env: &EnvRow) -> Value {
    let worktrees: Vec<Value> = env
        .worktrees
        .iter()
        .map(|worktree| worktree_document(&worktree.row))
        .collect();
    json!({
        "name": env.name,
        "index": env.index,
        "port_base": env.port_base,
        "feature_branch": env.feature_branch,
        "worktrees": worktrees,
        "extensions": {},
    })
}

fn worktree_document(row: &WorktreeRow) -> Value {
    let mut document = json!({
        "repo": row.repo,
        "branch": row.branch,
        "upstream": row.upstream,
        "ahead": row.ahead,
        "behind": row.behind,
        "tracking_ahead": row.tracking_ahead,
        "tracking_behind": row.tracking_behind,
        "tracking_ref_present": row.tracking_ref_present,
        "staged": row.staged,
        "unstaged": row.unstaged,
        "untracked": row.untracked,
        "dirty": row.dirty,
        "last_commit_subject": row.last_commit_subject,
        "pinned": row.pinned,
        "main_branch": row.main_branch,
    });
    if let Some(nested) = &row.nested {
        document["nested"] = json!({
            "env_count": nested.env_count,
            "dirty": nested.dirty,
            "unpushed": nested.unpushed,
            "error": nested.error,
        });
    }
    document
}

fn checkout_document(row: &CheckoutRow) -> Value {
    json!({
        "repo": row.repo,
        "branch": row.branch,
        "behind_origin": row.behind_origin,
        "ahead_origin": row.ahead_origin,
        "dirty": row.dirty,
        "local_only_commits": row.local_only_commits,
        "stashes": row.stashes,
    })
}

fn pin_document(pin: &PinSnapshot) -> Value {
    json!({
        "name": pin.name,
        "ref": pin.r#ref,
        "kind": pin.kind.map(RefKind::as_str),
        "locked_commit": pin.locked_commit,
        "config_ref_drift": pin.config_ref_drift,
        "head_drift": pin.head_drift,
        "head_commit": pin.head_commit,
    })
}

/// The human text of `snapshot`: a section per environment, then the source checkouts, the standalones, and the
/// drift and orphans of the workspace, each left out when it has nothing to show. Each line ends in a newline, and
/// a blank line follows each section.
pub(crate) fn text(snapshot: &Snapshot) -> String {
    let mut lines = Vec::new();
    for env in &snapshot.environments {
        env_text(&mut lines, env);
    }
    if !snapshot.projects.is_empty() {
        let rows = snapshot
            .projects
            .iter()
            .map(|project| checkout_cells(&project.checkout, project.drift.join("; ")));
        section(&mut lines, "Projects:", "DRIFT", rows);
    }
    if !snapshot.standalones.is_empty() {
        let rows = snapshot
            .standalones
            .iter()
            .map(|checkout| checkout_cells(checkout, files(checkout.dirty)));
        section(&mut lines, "Standalones:", "DIRTY", rows);
    }
    workspace_text(&mut lines, &snapshot.workspace);
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn env_text(lines: &mut Vec<String>, env: &EnvRow) {
    lines.push(format!("Env: {}", env.name));
    if let Some(branch) = &env.feature_branch {
        lines.push(format!("Branch:   {branch}"));
    }
    lines.push(String::new());
    if env.worktrees.is_empty() {
        lines.push("  No repos".to_owned());
    } else {
        let header = ["REPO", "BRANCH", "UPSTREAM", "SYNC", "DIRTY"].map(str::to_owned);
        let mut rows = vec![header.to_vec()];
        rows.extend(env.worktrees.iter().map(worktree_cells));
        table(lines, &rows);
    }
    lines.extend(env.worktrees.iter().filter_map(|worktree| {
        let nested = worktree.row.nested.as_ref()?;
        Some(nested_line(&worktree.row.repo, nested))
    }));
    lines.push(String::new());
}

/// The line of the nested workspace in the worktree of `repo`.
fn nested_line(repo: &str, nested: &NestedMember) -> String {
    if let Some(error) = &nested.error {
        let first = error.lines().next().unwrap_or_default();
        return format!("  {repo} (nested): unreadable \u{2014} {first}");
    }
    let envs = match nested.env_count.unwrap_or_default() {
        1 => "1 env".to_owned(),
        count => format!("{count} envs"),
    };
    let dirty = if nested.dirty { ", dirty" } else { "" };
    let unpushed = if nested.unpushed { ", unpushed" } else { "" };
    format!("  {repo} (nested): {envs}{dirty}{unpushed}")
}

fn worktree_cells(worktree: &Probed) -> Vec<String> {
    let row = &worktree.row;
    let branch = match &row.branch {
        None => "(detached)".to_owned(),
        Some(branch) if worktree.unborn => format!("{branch} (unborn)"),
        Some(branch) => branch.clone(),
    };
    let upstream = match &row.upstream {
        None => NO_UPSTREAM.to_owned(),
        Some(upstream) if !row.tracking_ref_present => format!("{upstream} (not fetched)"),
        Some(upstream) => upstream.clone(),
    };
    vec![
        row.repo.clone(),
        branch,
        upstream,
        diverged_parts(row.ahead, row.behind).join(", "),
        files(row.dirty),
    ]
}

/// The cells of a source checkout or standalone, `last` among them.
fn checkout_cells(row: &CheckoutRow, last: String) -> Vec<String> {
    let mut sync = diverged_parts(row.ahead_origin, row.behind_origin);
    if row.local_only_commits > 0 {
        sync.push(format!("{} local-only", row.local_only_commits));
    }
    match row.stashes {
        0 => {}
        1 => sync.push("1 stash".to_owned()),
        stashes => sync.push(format!("{stashes} stashes")),
    }
    vec![
        row.repo.clone(),
        row.branch.clone().unwrap_or_else(|| NO_BRANCH.to_owned()),
        sync.join(", "),
        last,
    ]
}

/// `+<ahead>` and `-<behind>`, each only when it is not 0.
fn diverged_parts(ahead: u64, behind: u64) -> Vec<String> {
    [('+', ahead), ('-', behind)]
        .into_iter()
        .filter(|&(_, count)| count > 0)
        .map(|(sign, count)| format!("{sign}{count}"))
        .collect()
}

/// The DIRTY cell of `dirty` paths; empty for none.
fn files(dirty: u64) -> String {
    match dirty {
        0 => String::new(),
        1 => "1 file".to_owned(),
        dirty => format!("{dirty} files"),
    }
}

/// A titled table of checkouts, whose last column is `last`.
fn section(
    lines: &mut Vec<String>,
    title: &str,
    last: &str,
    checkouts: impl Iterator<Item = Vec<String>>,
) {
    lines.push(title.to_owned());
    let header = ["REPO", "BRANCH", "SYNC", last].map(str::to_owned);
    let mut rows = vec![header.to_vec()];
    rows.extend(checkouts);
    table(lines, &rows);
    lines.push(String::new());
}

fn table(lines: &mut Vec<String>, rows: &[Vec<String>]) {
    lines.extend(output::table(rows).lines().map(str::to_owned));
}

fn workspace_text(lines: &mut Vec<String>, workspace: &WorkspaceLevel) {
    let WorkspaceLevel {
        drift_missing,
        drift_undeclared,
        orphans,
        ..
    } = workspace;
    if drift_missing.is_empty() && drift_undeclared.is_empty() && orphans.is_empty() {
        return;
    }
    lines.push("Workspace:".to_owned());
    if !drift_missing.is_empty() {
        lines.push(format!("  missing: {}", drift_missing.join(", ")));
    }
    if !drift_undeclared.is_empty() {
        lines.push(format!("  undeclared: {}", drift_undeclared.join(", ")));
    }
    if !orphans.is_empty() {
        lines.push(format!("  orphans: {}", orphans.len()));
        lines.extend(orphans.iter().map(|orphan| {
            let marker = if orphan.retained.is_none() {
                "  "
            } else {
                "! "
            };
            let kind = orphan.kind.wire_name();
            format!("    {marker}{kind}  {}", orphan.path.display())
        }));
    }
    lines.push(String::new());
}

/// Everything of the snapshot of `workspace`, once it has loaded.
fn gather(
    ports: &Ports<'_>,
    env: &ProcessEnv,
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

    let selection = targets::select(
        ports.files,
        diagnostics,
        root,
        config,
        &registry,
        &targets::or_every(patterns),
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

    let nested: BTreeSet<&str> = config
        .project_repositories
        .iter()
        .filter(|project| project.nested.is_some())
        .map(|project| project.common.name.as_str())
        .collect();
    read_nested(ports, env, diagnostics, root, &nested, &mut environments)?;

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

    let set = extensions::resolve(ports.files, workspace);
    let extensions = set
        .extensions
        .iter()
        .filter(|member| member.kind == ExtensionKind::Standalone)
        .map(|member| member.name.clone())
        .collect();
    let orphans = prune::scan(ports, diagnostics, workspace, &set).orphans;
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

/// The results of `work` for each of `tasks`, in their order, at most [`STATUS_PROBES`] running at once. `path`
/// names the worktree of a task.
fn probe_each<T: Sync, R: Send>(
    diagnostics: &mut Diagnostics<'_>,
    tasks: Vec<T>,
    path: impl Fn(&T) -> &Path,
    work: &(dyn Fn(&T, &mut Diagnostics<'_>) -> R + Sync),
) -> Result<Vec<R>, Cause> {
    let groups = tasks
        .into_iter()
        .map(|task| Group {
            key: path(&task).display().to_string(),
            tasks: vec![task],
        })
        .collect();
    fan_out(STATUS_PROBES, groups, work, &mut |message| {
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
    })
}

/// Gives each row of `environments` whose repository `nested` names the member read of its worktree, below the
/// workspace `root`. A row is only of a worktree that is there, so no other worktree is read.
fn read_nested(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    root: &Path,
    nested: &BTreeSet<&str>,
    environments: &mut [EnvRow],
) -> Result<(), Cause> {
    let (paths, members): (Vec<PathBuf>, Vec<&mut Option<NestedMember>>) = environments
        .iter_mut()
        .flat_map(|environment| {
            let name = &environment.name;
            environment
                .worktrees
                .iter_mut()
                .filter(|worktree| nested.contains(worktree.row.repo.as_str()))
                .map(move |worktree| {
                    let path = location(root, &Path::new(name).join(&worktree.row.repo));
                    (path, &mut worktree.row.nested)
                })
        })
        .unzip();

    let nesting = Nesting::new(ports, env, root);
    let work = |path: &PathBuf, _: &mut Diagnostics<'_>| nested_member(nesting.state(path));
    let read = probe_each(diagnostics, paths, |path| path, &work)?;
    for (member, read) in members.into_iter().zip(read) {
        *member = Some(read);
    }
    Ok(())
}

/// The member of a row whose nested workspace `read` is of.
fn nested_member(read: Result<NestedState, Box<RepoError>>) -> NestedMember {
    match read {
        Ok(state) => NestedMember {
            env_count: Some(state.env_count()),
            dirty: state.dirty(),
            unpushed: !state.unpushed().is_empty(),
            error: None,
        },
        Err(error) => NestedMember {
            env_count: None,
            dirty: false,
            unpushed: false,
            error: Some(rendered(&error)),
        },
    }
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
    let results = probe_each(diagnostics, tasks, |task| &task.path, &work)?;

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
    followed(&worktrees.iter().collect::<Vec<_>>())
        .first()
        .map(|branch| (*branch).to_owned())
}

/// The distinct branches of `origin` that the unpinned `worktrees` follow, in order of first appearance.
pub(crate) fn followed<'a>(worktrees: &[&'a Probed]) -> Vec<&'a str> {
    let mut branches: Vec<&str> = Vec::new();
    for worktree in worktrees.iter().filter(|worktree| !worktree.row.pinned) {
        if let Some(branch) = worktree
            .row
            .upstream
            .as_deref()
            .and_then(|upstream| upstream.strip_prefix("origin/"))
            && !branches.contains(&branch)
        {
            branches.push(branch);
        }
    }
    branches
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
    let (status, (behind, ahead)) = in_status_span(ports.tracer, repo, || {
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
    let (branch, dirty, ahead, behind) = tracked(programs, tracer, name, path)?;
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

/// The branch, the changed paths, and the commits ahead of and behind what the branch tracks, of the checkout
/// `name` at `path`, in that order; 0 and 0 when nothing is tracked.
pub(crate) fn tracked(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    name: &str,
    path: &Path,
) -> Result<(Option<String>, u64, u64, u64), GitFailure> {
    let branch = git::symbolic_head(programs, tracer, name, path, GitOperation::Tracking)?
        .map(|branch| branch.to_string_lossy().into_owned());
    let dirty = in_status_span(tracer, name, || Ok(locations::dirty(programs, path, name)?))?;
    let (ahead, behind) = match refresh::tracking_operand_with(programs, tracer, name, path)? {
        Some(operand) => git::ahead_and_behind(programs, tracer, name, path, &operand)?,
        None => (0, 0),
    };
    Ok((branch, dirty, ahead, behind))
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
pub(crate) fn resolved_layout(
    configured: DashboardLayout,
    envs: usize,
    projects: usize,
) -> DashboardLayout {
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
    use std::io;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::files::{MemoryFiles, OsFiles};
    use crate::programs::{Call, Exit, Finished, Program, RunPrograms, StreamError};
    use crate::prune::{Entry, OrphanKind, Retained, Scanned};
    use crate::trace::NoTrace;

    fn checkout() -> CheckoutRow {
        CheckoutRow::zeros("api")
    }

    fn worktree(repo: &str, upstream: Option<&str>, pinned: bool) -> Probed {
        Probed {
            identity: HeadIdentity::default(),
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
                nested: None,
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

    /// A snapshot of one worktree in each state the text marks, with drift of every kind a document carries.
    fn marked() -> Snapshot {
        let mut snapshot = clean();
        let mut detached = worktree("api", None, false);
        detached.row.branch = None;
        let mut unborn = worktree("web", None, false);
        unborn.unborn = true;
        unborn.row.branch = Some("main".to_owned());
        let mut unfetched = worktree("cli", Some("origin/x"), false);
        (
            unfetched.row.ahead,
            unfetched.row.behind,
            unfetched.row.dirty,
        ) = (2, 1, 1);
        snapshot.environments[0].worktrees = vec![detached, unborn, unfetched];
        snapshot.workspace.drift_missing = vec!["gone".to_owned()];
        snapshot.workspace.standalone_pins = vec![PinSnapshot {
            name: "lib".to_owned(),
            r#ref: "main".to_owned(),
            kind: Some(RefKind::Branch),
            locked_commit: None,
            config_ref_drift: true,
            head_drift: false,
            head_commit: None,
        }];
        snapshot
    }

    #[test]
    fn the_text_marks_what_a_branch_and_an_upstream_cannot_say() {
        let text = text(&marked());
        let cells = |repo: &str| -> String {
            let line = text
                .lines()
                .find(|line| line.starts_with(repo))
                .expect("a row");
            line.split_whitespace().collect::<Vec<_>>().join(" ")
        };

        assert!(text.starts_with("Env: alpha\n\nREPO "), "{text}");
        assert_eq!(cells("api "), "api (detached) \u{2014}");
        assert_eq!(cells("web "), "web main (unborn) \u{2014}");
        assert_eq!(
            cells("cli "),
            "cli alpha origin/x (not fetched) +2, -1 1 file"
        );
        assert!(text.contains("\nWorkspace:\n  missing: gone\n"), "{text}");
        assert!(text.contains("1 local-only, 1 stash"), "{text}");
    }

    #[test]
    fn the_text_shows_the_feature_branch_and_says_when_an_environment_has_no_row() {
        let mut snapshot = clean();
        snapshot.environments[0].feature_branch = Some("topic".to_owned());
        snapshot.environments[0].worktrees.clear();
        snapshot.projects.clear();
        snapshot.standalones.clear();

        assert_eq!(
            text(&snapshot),
            "Env: alpha\nBranch:   topic\n\n  No repos\n\n"
        );
    }

    #[test]
    fn the_document_holds_the_keys_the_command_file_never_names() {
        let document = document(&marked());

        assert_eq!(document["schema_version"], 1);
        assert_eq!(document["environments"][0]["extensions"], json!({}));
        assert_eq!(
            document["environments"][0]["worktrees"][0]["branch"],
            Value::Null
        );
        assert_eq!(document["projects"][0]["drift"], json!([]));
        assert_eq!(document["workspace"]["drift_missing"], json!(["gone"]));
        assert_eq!(document["workspace"]["drift_undeclared"], json!([]));
        let pin = &document["workspace"]["standalone_pins"][0];
        assert_eq!(pin["kind"], "branch");
        assert_eq!(pin["config_ref_drift"], true);
        assert_eq!(pin["head_drift"], false);
        assert_eq!(
            document["dashboard"],
            json!({"configured_layout": "auto", "resolved_layout": "list"})
        );
    }

    /// A snapshot in which no two numbers of a row are equal, with drift of every kind and an orphan that may be
    /// removed beside one that stays.
    fn distinct() -> Snapshot {
        let checkout = |repo: &str, branch: Option<&str>, first: u64| CheckoutRow {
            repo: repo.to_owned(),
            branch: branch.map(str::to_owned),
            behind_origin: first,
            ahead_origin: first + 1,
            dirty: first + 2,
            local_only_commits: first + 3,
            stashes: first + 4,
        };
        let orphan = |kind, path: &str, retained| Orphan {
            kind,
            path: PathBuf::from(path),
            block: None,
            retained,
            scanned: Scanned {
                parent: PathBuf::from("/ws"),
                entry: Entry::Link,
            },
        };
        Snapshot {
            environments: vec![EnvRow {
                name: "alpha".to_owned(),
                index: 3,
                port_base: 4060,
                feature_branch: Some("topic".to_owned()),
                worktrees: vec![Probed {
                    identity: HeadIdentity::default(),
                    unborn: false,
                    row: WorktreeRow {
                        repo: "api".to_owned(),
                        branch: Some("work".to_owned()),
                        upstream: Some("origin/topic".to_owned()),
                        ahead: 1,
                        behind: 2,
                        tracking_ahead: 3,
                        tracking_behind: 4,
                        tracking_ref_present: true,
                        staged: 5,
                        unstaged: 6,
                        untracked: 7,
                        dirty: 8,
                        last_commit_subject: Some("subject".to_owned()),
                        pinned: true,
                        main_branch: "trunk".to_owned(),
                        nested: None,
                    },
                }],
            }],
            projects: vec![ProjectRow {
                checkout: checkout("web", Some("side"), 1),
                drift: vec!["one".to_owned(), "two".to_owned()],
            }],
            standalones: vec![
                checkout("lib", None, 10),
                CheckoutRow {
                    dirty: 1,
                    stashes: 1,
                    ..CheckoutRow::zeros("one")
                },
            ],
            workspace: WorkspaceLevel {
                root_path: PathBuf::from("/ws"),
                extensions: vec!["ext".to_owned()],
                orphans: vec![
                    orphan(OrphanKind::BrokenSymlink, "/ws/link", None),
                    orphan(OrphanKind::ProjectClone, "/ws/old", Some(Retained::Dirty)),
                ],
                drift_missing: vec!["gone".to_owned()],
                drift_undeclared: vec!["extra".to_owned()],
                standalone_pins: vec![PinSnapshot {
                    name: "lib".to_owned(),
                    r#ref: "v1".to_owned(),
                    kind: Some(RefKind::Tag),
                    locked_commit: Some("locked".to_owned()),
                    config_ref_drift: true,
                    head_drift: false,
                    head_commit: Some("head".to_owned()),
                }],
            },
            dashboard: (DashboardLayout::Auto, DashboardLayout::ReposAsRows),
            unseen: Unseen {
                missing_worktrees: 0,
                missing_standalones: 0,
                failed_standalones: 0,
                failed_refreshes: 0,
            },
        }
    }

    #[test]
    fn the_document_gives_every_value_under_its_own_key() {
        assert_eq!(
            document(&distinct()),
            json!({
                "schema_version": 1,
                "environments": [{
                    "name": "alpha", "index": 3, "port_base": 4060, "feature_branch": "topic",
                    "worktrees": [{
                        "repo": "api", "branch": "work", "upstream": "origin/topic", "ahead": 1,
                        "behind": 2, "tracking_ahead": 3, "tracking_behind": 4, "tracking_ref_present": true,
                        "staged": 5, "unstaged": 6, "untracked": 7, "dirty": 8,
                        "last_commit_subject": "subject", "pinned": true, "main_branch": "trunk",
                    }],
                    "extensions": {},
                }],
                "projects": [{
                    "repo": "web", "branch": "side", "behind_origin": 1, "ahead_origin": 2, "dirty": 3,
                    "local_only_commits": 4, "stashes": 5, "drift": ["one", "two"],
                }],
                "standalones": [
                    {
                        "repo": "lib", "branch": null, "behind_origin": 10, "ahead_origin": 11, "dirty": 12,
                        "local_only_commits": 13, "stashes": 14,
                    },
                    {
                        "repo": "one", "branch": null, "behind_origin": 0, "ahead_origin": 0, "dirty": 1,
                        "local_only_commits": 0, "stashes": 1,
                    },
                ],
                "workspace": {
                    "root_path": "/ws",
                    "extensions": ["ext"],
                    "orphans": [
                        {"kind": "broken_symlink", "path": "/ws/link", "safe_to_remove": true, "notes": ""},
                        {
                            "kind": "project_clone", "path": "/ws/old", "safe_to_remove": false,
                            "notes": "uncommitted or untracked changes",
                        },
                    ],
                    "drift_missing": ["gone"],
                    "drift_undeclared": ["extra"],
                    "standalone_pins": [{
                        "name": "lib", "ref": "v1", "kind": "tag", "locked_commit": "locked",
                        "config_ref_drift": true, "head_drift": false, "head_commit": "head",
                    }],
                },
                "dashboard": {"configured_layout": "auto", "resolved_layout": "repos-as-rows"},
            })
        );
    }

    #[test]
    fn the_text_gives_every_section_its_cells_and_marks_the_orphan_that_stays() {
        let lines: Vec<String> = text(&distinct())
            .lines()
            .map(|line| {
                let indent = line.len() - line.trim_start().len();
                let words: Vec<&str> = line.split_whitespace().collect();
                format!("{}{}", " ".repeat(indent), words.join(" "))
            })
            .collect();

        assert_eq!(
            lines,
            [
                "Env: alpha",
                "Branch: topic",
                "",
                "REPO BRANCH UPSTREAM SYNC DIRTY",
                "api work origin/topic +1, -2 8 files",
                "",
                "Projects:",
                "REPO BRANCH SYNC DRIFT",
                "web side +2, -1, 4 local-only, 5 stashes one; two",
                "",
                "Standalones:",
                "REPO BRANCH SYNC DIRTY",
                "lib - +11, -10, 13 local-only, 14 stashes 12 files",
                "one - 1 stash 1 file",
                "",
                "Workspace:",
                "  missing: gone",
                "  undeclared: extra",
                "  orphans: 2",
                "      broken_symlink /ws/link",
                "    ! project_clone /ws/old",
                "",
            ]
        );
    }

    /// The reads a [`Gated`] port holds, and what it has seen of them.
    #[derive(Default)]
    struct Reads {
        in_flight: Vec<usize>,
        started: usize,
        peak: usize,
        finished: Vec<usize>,
    }

    /// A program port that starts nothing and answers the status read of the worktree `/ws/<env>/r<n>` with `n`
    /// environments. A read is held until it is the last in configuration order of those in flight, and either
    /// as many as the bound are in flight or all have started, so that reads finish out of order.
    #[derive(Default)]
    struct Gated {
        reads: Mutex<Reads>,
        moved: Condvar,
    }

    impl RunPrograms for Gated {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            assert_eq!(call.program, Program::Workspace);
            let name = call.cwd.file_name().expect("a repository");
            let position: usize = name.to_str().expect("text")[1..].parse().expect("a number");
            let mut reads = self.reads.lock().expect("the reads");
            reads.started += 1;
            reads.in_flight.push(position);
            reads.peak = reads.peak.max(reads.in_flight.len());
            self.moved.notify_all();
            let held = |reads: &mut Reads| {
                let full = reads.in_flight.len() >= STATUS_PROBES || reads.started == 10;
                !full || reads.in_flight.iter().max() != Some(&position)
            };
            let (reads_held, waited) = self
                .moved
                .wait_timeout_while(reads, Duration::from_secs(10), held)
                .expect("the reads");
            assert!(!waited.timed_out(), "the reads never filled the bound");
            // A read beyond the bound would start while this one waits for it.
            let within = Duration::from_millis(20);
            let bounded = |reads: &mut Reads| reads.in_flight.len() <= STATUS_PROBES;
            (reads, _) = self
                .moved
                .wait_timeout_while(reads_held, within, bounded)
                .expect("the reads");
            reads.in_flight.retain(|&held| held != position);
            reads.finished.push(position);
            self.moved.notify_all();
            let environments = vec![json!({"name": "e", "worktrees": []}); position];
            let document = json!({
                "schema_version": 1,
                "workspace": {"root_path": call.cwd},
                "environments": environments,
                "projects": [],
                "standalones": [],
            });
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: document.to_string().into_bytes(),
                stderr: Vec::new(),
            })
        }

        fn stream(&self, _: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
            unreachable!("a status read is not streamed")
        }
    }

    #[test]
    fn nested_reads_keep_to_the_bound_and_each_fills_its_own_row_in_configuration_order() {
        let names: Vec<String> = (0..10).map(|position| format!("r{position}")).collect();
        let mut files = MemoryFiles::default();
        let mut environments = Vec::new();
        for (env, repos) in [("alpha", &names[..6]), ("beta", &names[6..])] {
            for repo in repos {
                files = files.with(&format!("/ws/{env}/{repo}/.winter/config.toml"), b"");
            }
            environments.push(EnvRow {
                name: env.to_owned(),
                index: 1,
                port_base: 4020,
                feature_branch: None,
                worktrees: repos
                    .iter()
                    .map(|repo| worktree(repo, None, false))
                    .collect(),
            });
        }
        let programs = Gated::default();
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let nested: BTreeSet<&str> = names.iter().map(String::as_str).collect();
        let mut err = Vec::new();

        read_nested(
            &ports,
            &ProcessEnv::from_vars([]),
            &mut Diagnostics {
                err: &mut err,
                log: crate::logging::Log::DEFAULT,
            },
            Path::new("/ws"),
            &nested,
            &mut environments,
        )
        .expect("the reads");

        let reads = programs.reads.lock().expect("the reads");
        assert_eq!(reads.peak, STATUS_PROBES);
        assert_eq!(reads.finished, [7, 8, 9, 6, 5, 4, 3, 2, 1, 0]);
        let counts: Vec<(&str, Option<usize>)> = environments
            .iter()
            .flat_map(|env| &env.worktrees)
            .map(|worktree| {
                let member = worktree.row.nested.as_ref().expect("a member");
                (worktree.row.repo.as_str(), member.env_count)
            })
            .collect();
        let expected: Vec<(&str, Option<usize>)> = names
            .iter()
            .enumerate()
            .map(|(position, name)| (name.as_str(), Some(position)))
            .collect();
        assert_eq!(counts, expected);
    }

    #[test]
    fn a_nested_line_names_the_count_and_what_holds_of_it() {
        let member = |env_count, dirty, unpushed| NestedMember {
            env_count: Some(env_count),
            dirty,
            unpushed,
            error: None,
        };

        assert_eq!(
            nested_line("api", &member(0, false, false)),
            "  api (nested): 0 envs"
        );
        assert_eq!(
            nested_line("api", &member(1, false, true)),
            "  api (nested): 1 env, unpushed"
        );
        assert_eq!(
            nested_line("api", &member(2, true, true)),
            "  api (nested): 2 envs, dirty, unpushed"
        );
    }

    #[test]
    fn a_nested_workspace_that_is_dirty_or_unreadable_exits_one_and_unpushed_alone_does_not() {
        let held = |dirty, unpushed, error: Option<&str>| {
            codes(|s| {
                s.environments[0].worktrees[0].row.nested = Some(NestedMember {
                    env_count: error.is_none().then_some(1),
                    dirty,
                    unpushed,
                    error: error.map(str::to_owned),
                });
            })
        };

        assert_eq!(held(true, false, None), (1, 1));
        assert_eq!(held(false, false, Some("why")), (1, 1));
        assert_eq!(held(false, true, None), (0, 0));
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

    #[test]
    fn followed_lists_the_distinct_origin_branches_of_unpinned_worktrees_in_order_of_first_appearance()
     {
        let worktrees = [
            worktree("pinned", Some("origin/held"), true),
            worktree("local", Some("main"), false),
            worktree("api", Some("origin/two"), false),
            worktree("web", Some("origin/one"), false),
            worktree("cli", Some("origin/two"), false),
        ];
        let refs: Vec<&Probed> = worktrees.iter().collect();

        assert_eq!(followed(&refs), ["two", "one"]);
        assert_eq!(feature_branch(&worktrees).as_deref(), Some("two"));
        assert!(followed(&refs[..2]).is_empty());
    }

    /// A git that answers a repository on `topic`, tracking `origin/topic`, three commits ahead of it and one
    /// behind, with two changed paths and two commits ahead of `origin/main`.
    struct Tracked;

    impl RunPrograms for Tracked {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args: Vec<String> = call
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let out: &[u8] = match args[0].as_str() {
                "symbolic-ref" => b"refs/heads/topic\n",
                "config" if args.last().is_some_and(|key| key.ends_with(".remote")) => b"origin\n",
                "config" => b"refs/heads/topic\n",
                "status" if args.iter().any(|arg| arg == "--porcelain=v2") => {
                    b"# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0# branch.ab +3 -1\0"
                }
                "status" => b" M a.txt\n M b.txt\n",
                "rev-list" if args.iter().any(|arg| arg == "^origin/topic") => b"3\n",
                "rev-list" if args.iter().any(|arg| arg == "^HEAD") => b"1\n",
                "rev-list" if args.iter().any(|arg| arg == "--left-right") => b"0\t2\n",
                "rev-list" => b"0\n",
                "log" => b"subject\n",
                _ => b"",
            };
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: out.to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    #[test]
    fn probe_with_answers_what_probe_answers() {
        let files = MemoryFiles::default();
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &Tracked,
            tracer: &NoTrace,
        };
        let path = Path::new("/ws/alpha/api");

        let through_ports = probe(&ports, "api", path, "main", false).expect("a probe");
        let without = probe_with(&Tracked, &NoTrace, "api", path, "main", false).expect("a probe");

        assert_eq!(without, through_ports);
        assert_eq!(without.row.branch.as_deref(), Some("topic"));
        assert_eq!(without.row.upstream.as_deref(), Some("origin/topic"));
        assert_eq!(without.row.tracking_ahead, 3);
        assert_eq!(without.row.tracking_behind, 1);
    }

    #[test]
    fn tracked_answers_the_branch_dirt_and_counts_standalone_puts_in_its_row() {
        let files = MemoryFiles::default();
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &Tracked,
            tracer: &NoTrace,
        };
        let path = Path::new("/ws/lib");

        let (branch, dirty, ahead, behind) =
            tracked(&Tracked, &NoTrace, "lib", path).expect("the tracked state");
        let row = standalone(&ports, "lib", path).expect("a row");

        assert_eq!(branch.as_deref(), Some("topic"));
        assert_eq!((ahead, behind), (3, 1));
        assert_eq!(row.branch, branch);
        assert_eq!(row.dirty, dirty);
        assert_eq!((row.ahead_origin, row.behind_origin), (ahead, behind));
    }
}
