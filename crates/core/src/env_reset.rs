//! Reset one environment only after every non-pinned worktree passes preflight.

mod paths;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::config_load;
use crate::diagnostics::{self, Diagnostics};
use crate::env_name::{self, Reserved};
use crate::files::ScratchFiles;
use crate::git::env_reset::{
    Publication, Repository, TrackedState, Tracking, supports_no_lazy_fetch,
};
use crate::git::{self, GitFailure, Sha};
use crate::pins::outcome::rendered;
use crate::ports::Ports;
use crate::termination::{CommandError, SelectionError, Termination};
use crate::workspace_files::PROJECTS_DIR;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("missing or unsafe worktree or source checkout: {}", .0.display())]
    Location(PathBuf),
    #[error("duplicate project name, or project name is not a single path component")]
    ProjectName,
    #[error("expected the worktree to be on {0}, held only by this worktree")]
    Branch(String),
    #[error("Git operation or lock is present: {}", .0.display())]
    Operation(PathBuf),
    #[error("invalid or missing local main ref {0}")]
    Target(String),
    #[error("target blob for {} is unavailable locally or is not a blob", .0.display())]
    TargetBlob(PathBuf),
    #[error("tracked changes or hidden index entries are present")]
    Dirty,
    #[error("cannot check tracked path {} without its configured Git filter {}", .0.display(), crate::termination::repr(.1))]
    Filter(PathBuf, String),
    #[error("env reset needs Git 2.45 or newer to disable lazy fetching; upgrade the Git on PATH")]
    GitPrerequisite,
    #[error("branch contains unpublished commits")]
    Unpublished,
    #[error("untracked or ignored path would be overwritten: {}", .0.display())]
    Collision(PathBuf),
    #[error("reset would change a submodule: {}", .0.display())]
    Submodule(PathBuf),
    #[error("tracking settings are not all in the repository's local config")]
    NonlocalTracking,
    #[error("worktree, refs or tracking changed since preflight")]
    Stale,
    #[error("the private checkout would read different Git configuration")]
    CheckoutConfig,
    #[error("cannot prepare the private checkout at {}: {}", .0.display(), .1)]
    CheckoutSetup(PathBuf, std::io::Error),
    #[error("cannot inspect {}: {}", .0.display(), .1)]
    Inspect(PathBuf, std::io::Error),
    #[error("{}", rendered(.0))]
    Git(Box<crate::termination::RepoError>),
    #[error("{0}")]
    Internal(Box<crate::termination::InternalError>),
}

impl From<GitFailure> for Refusal {
    fn from(error: GitFailure) -> Self {
        match error {
            GitFailure::Repo(error) => Self::Git(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Pinned,
    Refused,
    Unattempted,
    Preview,
    Reset,
    TreeFailed,
    RefFailed,
    TrackingFailed,
}

impl Status {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pinned => "skipped-pinned",
            Self::Refused => "refused",
            Self::Unattempted => "unattempted",
            Self::Preview => "would-reset",
            Self::Reset => "reset",
            Self::TreeFailed => "tree-update-failed",
            Self::RefFailed => "ref-update-failed",
            Self::TrackingFailed => "disconnect-failed",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::TreeFailed => "the index or tracked files may have changed",
            Self::RefFailed => {
                "the index and tracked files were updated; the branch tip update was not confirmed"
            }
            Self::TrackingFailed => {
                "the reset completed, but tracking may not have been fully removed"
            }
            _ => "",
        }
    }
}

pub(crate) struct Row {
    pub repo: String,
    pub target: String,
    pub status: Status,
    pub error: Option<Refusal>,
    plan: Option<Plan>,
}

impl Row {
    pub(crate) fn previous(&self) -> Option<&str> {
        self.plan.as_ref().map(|plan| plan.old.as_str())
    }

    pub(crate) fn commit(&self) -> Option<&str> {
        self.plan.as_ref().map(|plan| plan.new.as_str())
    }

    pub(crate) fn detail(&self) -> &'static str {
        self.status.detail()
    }
}

pub(crate) struct Report {
    pub rows: Vec<Row>,
    pub aborted: bool,
}

impl Report {
    pub(crate) fn success(&self) -> bool {
        !self.rows.iter().any(|row| row.error.is_some())
    }

    pub(crate) fn report_errors(&self, env: &str, diagnostics: &mut Diagnostics<'_>) {
        for row in &self.rows {
            if let Some(error) = &row.error {
                diagnostics::notice(
                    diagnostics.err,
                    &format!("[{env}/{}] {}: {error}", row.repo, row.status.name()),
                );
                if !row.detail().is_empty() {
                    diagnostics::notice(diagnostics.err, row.detail());
                }
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct Plan {
    admin: PathBuf,
    old: Sha,
    new: Sha,
    publication: Publication,
    tracking: Tracking,
}

struct Target<'a> {
    git: Repository<'a>,
    source: PathBuf,
    branch: &'a str,
    reference: &'a str,
    target: &'a str,
}

impl Target<'_> {
    fn preflight(&self) -> Result<Plan, Refusal> {
        let admin = self.check_worktree()?;
        let old = self.git.tip(self.reference)?;
        let new = self.main_tip()?;
        self.check_tracked()?;
        let publication = self
            .git
            .publication(&old, &new)?
            .ok_or(Refusal::Unpublished)?;
        let target = self.git.tree(&new)?;
        if let Some(path) = self.git.unavailable_blob(&target)? {
            return Err(Refusal::TargetBlob(path));
        }
        if old != new {
            paths::check_tree(&self.git, &old, &new, &target)?;
        }
        let tracking = self.git.tracking(self.branch, false)?;
        if tracking != self.git.tracking(self.branch, true)? {
            return Err(Refusal::NonlocalTracking);
        }
        if !tracking.disconnected() {
            paths::require_absent(self.git.ports.files, &self.source.join(".git/config.lock"))?;
        }
        Ok(Plan {
            admin,
            old,
            new,
            publication,
            tracking,
        })
    }

    fn check_tracked(&self) -> Result<(), Refusal> {
        check_tracked_state(self.git.tracked_state()?)
    }

    fn check_location(&self) -> Result<PathBuf, Refusal> {
        let admin = paths::worktree(&self.git, &self.source)?;
        let common = self.source.join(".git");
        for name in [
            "MERGE_HEAD",
            "AUTO_MERGE",
            "REBASE_HEAD",
            "rebase-merge",
            "rebase-apply",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "sequencer",
            "BISECT_START",
            "BISECT_LOG",
            "index.lock",
            "HEAD.lock",
            "locked",
        ] {
            paths::require_absent(self.git.ports.files, &admin.join(name))?;
        }
        let files = self.git.ports.files;
        if self.git.is_reftable()? {
            for gitdir in [&common, &admin] {
                paths::require_absent(files, &gitdir.join("reftable/tables.list.lock"))?;
            }
        } else {
            paths::require_absent(files, &common.join(format!("{}.lock", self.reference)))?;
        }
        Ok(admin)
    }

    fn check_branch(&self) -> Result<(), Refusal> {
        let common = self.source.join(".git");
        if self.git.symbolic("HEAD")?.as_deref() != Some(OsStr::new(self.reference))
            || self.git.symbolic(self.reference)?.is_some()
            || !self.git.holds_branch(self.reference)?
            || git::branch_in_operation(self.git.ports.files, &common, self.branch)
        {
            return Err(Refusal::Branch(self.reference.to_owned()));
        }
        Ok(())
    }

    fn check_worktree(&self) -> Result<PathBuf, Refusal> {
        let admin = self.check_location()?;
        self.check_branch()?;
        Ok(admin)
    }

    fn main_tip(&self) -> Result<Sha, Refusal> {
        if self.git.symbolic(self.target)?.is_some() {
            return Err(Refusal::Target(self.target.to_owned()));
        }
        let tip = self.git.tip(self.target)?;
        if !self.git.is_commit(&tip)? {
            return Err(Refusal::Target(self.target.to_owned()));
        }
        Ok(tip)
    }

    fn apply(&self, plan: &Plan, scratch: &dyn ScratchFiles) -> Result<(), (Status, Refusal)> {
        let current = self.preflight().map_err(|error| (Status::Refused, error))?;
        if current != *plan {
            return Err((Status::Refused, Refusal::Stale));
        }
        if plan.old != plan.new {
            self.move_tree(plan, scratch)
                .map_err(|error| (Status::TreeFailed, error))?;
            self.check_tips(plan, &plan.old)
                .map_err(|error| (Status::RefFailed, error))?;
            let moved = self
                .git
                .move_ref(
                    self.reference,
                    &plan.old,
                    self.target,
                    &plan.new,
                    &plan.publication,
                )
                .map_err(|error| (Status::RefFailed, error.into()))?;
            if !moved {
                return Err((Status::RefFailed, Refusal::Stale));
            }
        }
        self.finish(plan)
            .map_err(|error| (Status::TrackingFailed, error))
    }

    fn move_tree(&self, plan: &Plan, scratch: &dyn ScratchFiles) -> Result<(), Refusal> {
        let file = scratch
            .scratch_path(&plan.admin, "HEAD")
            .map_err(|error| Refusal::CheckoutSetup(plan.admin.clone(), error))?;
        let head = file.path();
        let directory = head
            .parent()
            .ok_or_else(|| Refusal::Location(head.to_owned()))?;
        let writer = self.git.ports.writer;
        let write = |path: &Path, bytes: &[u8]| {
            writer
                .replace(path, None, bytes)
                .map_err(|error| Refusal::CheckoutSetup(path.to_owned(), error))
        };
        write(head, format!("{}\n", plan.old).as_bytes())?;
        let settings = plan.admin.join("config.worktree");
        if self.git.ports.files.is_file(&settings) {
            let linked = directory.join("config.worktree");
            writer
                .symlink(&settings, &linked)
                .map_err(|error| Refusal::CheckoutSetup(linked, error))?;
        }
        let common = self.source.join(".git");
        let mut commondir = common.as_os_str().as_bytes().to_vec();
        commondir.push(b'\n');
        write(&directory.join("commondir"), &commondir)?;
        let index = plan.admin.join("index");
        let env = [
            (OsStr::new("GIT_DIR"), directory.as_os_str()),
            (OsStr::new("GIT_INDEX_FILE"), index.as_os_str()),
            (OsStr::new("GIT_WORK_TREE"), self.git.path.as_os_str()),
        ];
        let checkout = Repository {
            env: &env,
            path: self.git.path.clone(),
            ..self.git
        };
        if checkout.effective_config()? != self.git.effective_config()? {
            return Err(Refusal::CheckoutConfig);
        }
        if self.git.is_reftable()? {
            let tables = directory.join("reftable");
            writer
                .create_dir_all(&tables)
                .map_err(|error| Refusal::CheckoutSetup(tables, error))?;
            checkout.init_private_head(&plan.old)?;
        }
        if checkout.location("--absolute-git-dir")? != directory
            || checkout.location("--git-common-dir")? != common
            || checkout.location("--show-toplevel")? != self.git.path
            || checkout.symbolic("HEAD")?.is_some()
            || checkout.head()? != plan.old
        {
            return Err(Refusal::Location(directory.to_owned()));
        }
        checkout.move_tree(&plan.new)?;
        Ok(())
    }

    fn check_tips(&self, plan: &Plan, branch_tip: &str) -> Result<(), Refusal> {
        if self.check_location()? != plan.admin
            || self.git.head()? != branch_tip
            || self.git.tip(self.reference)? != branch_tip
            || self.main_tip()? != plan.new
        {
            return Err(Refusal::Stale);
        }
        self.check_branch()
    }

    fn finish(&self, plan: &Plan) -> Result<(), Refusal> {
        self.check_tips(plan, &plan.new)?;
        self.check_tracked()?;
        if self.git.tracking(self.branch, false)? != plan.tracking
            || self.git.tracking(self.branch, true)? != plan.tracking
        {
            return Err(Refusal::Stale);
        }
        self.git.disconnect(self.branch, &plan.tracking)?;
        if !self.git.tracking(self.branch, false)?.disconnected() {
            return Err(Refusal::Stale);
        }
        Ok(())
    }
}

fn check_tracked_state(state: TrackedState) -> Result<(), Refusal> {
    match state {
        TrackedState::Clean => Ok(()),
        TrackedState::Dirty => Err(Refusal::Dirty),
        TrackedState::Filter(path, driver) => Err(Refusal::Filter(path, driver)),
    }
}

pub(crate) fn run(
    ports: &Ports<'_>,
    scratch: &dyn ScratchFiles,
    start: &Path,
    env: &str,
    dry_run: bool,
) -> Result<Report, Termination> {
    let workspace = config_load::load(ports.files, start)
        .map_err(|error| Termination::Config(Box::new(error)))?;
    env_name::check(env, &Reserved::of(&workspace.config))
        .map_err(|error| Termination::Command(Box::new(CommandError::EnvName(error))))?;

    let root = ports.files.resolve(&workspace.root);
    let directory = root.join(env);
    if !ports.files.is_dir(&directory) || !matches!(ports.files.read_link(&directory), Ok(None)) {
        return Err(Termination::Command(Box::new(CommandError::Selection(
            SelectionError::UnknownEnv {
                env: env.to_owned(),
                path: directory,
            },
        ))));
    }

    let projects = &workspace.config.project_repositories;
    let mut names = BTreeMap::new();
    for project in projects {
        *names.entry(project.common.name.as_str()).or_insert(0) += 1;
    }
    let reference = format!("refs/heads/{env}");
    ports.in_own_repository(|ports| {
        let supported = if projects.iter().any(|project| !project.pinned) {
            supports_no_lazy_fetch(ports, &root).map_err(|error| match error {
                GitFailure::Repo(error) => Termination::Repo(error),
                GitFailure::Internal(error) => Termination::Internal(error),
            })?
        } else {
            true
        };
        let mut rows = Vec::new();
        for project in projects {
            let repo = project.common.name.as_str();
            let mut row = Row {
                repo: repo.to_owned(),
                target: format!("refs/remotes/origin/{}", project.common.main_branch),
                status: Status::Pinned,
                error: None,
                plan: None,
            };
            if !project.pinned {
                let result = if !supported {
                    Err(Refusal::GitPrerequisite)
                } else if names[repo] != 1 || !paths::one_component(repo) {
                    Err(Refusal::ProjectName)
                } else if env_name::feature_branch_fault(&project.common.main_branch).is_some() {
                    Err(Refusal::Target(row.target.clone()))
                } else {
                    target(ports, &root, &directory, env, &reference, &row).preflight()
                };
                match result {
                    Ok(plan) => {
                        row.plan = Some(plan);
                        row.status = Status::Unattempted;
                    }
                    Err(error) => {
                        row.error = Some(error);
                        row.status = Status::Refused;
                    }
                }
            }
            rows.push(row);
        }
        let aborted = rows.iter().any(|row| row.error.is_some());
        if !aborted {
            for row in &mut rows {
                let Some(plan) = &row.plan else { continue };
                if dry_run {
                    row.status = Status::Preview;
                } else {
                    match target(ports, &root, &directory, env, &reference, row)
                        .apply(plan, scratch)
                    {
                        Ok(()) => row.status = Status::Reset,
                        Err((status, error)) => {
                            row.status = status;
                            row.error = Some(error);
                            break;
                        }
                    }
                }
            }
        }
        Ok(Report { rows, aborted })
    })
}

fn target<'a>(
    ports: &'a Ports<'a>,
    root: &Path,
    directory: &Path,
    env: &'a str,
    reference: &'a str,
    row: &'a Row,
) -> Target<'a> {
    let path = directory.join(&row.repo);
    Target {
        git: Repository {
            ports,
            repo: &row.repo,
            path,
            env: &[],
        },
        source: root.join(PROJECTS_DIR).join(&row.repo),
        branch: env,
        reference,
        target: &row.target,
    }
}
