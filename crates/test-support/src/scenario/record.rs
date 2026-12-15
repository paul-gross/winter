//! The record of one scenario, made with a given executable: the fixture built twice, in two trees with
//! different roots, the steps run in each, the two runs compared, and `record/` written from the first
//! when they agree.
//!
//! Nothing is run for a description that may not be: [`record`] refuses a scenario that does not parse,
//! and one whose step asks for what the runner refuses
//! without a tree, each before any tree exists and before the executable is started. A step whose working
//! directory or argument the runner refuses on the built tree ends the record likewise, as a malformed
//! scenario.
//!
//! The two runs are compared by [`compare::fixture`], for the state before the first step, and by
//! [`compare::differences`], under the scenario's own rules, the first run standing as the record. The
//! first difference refuses the record as unstable. That is the comparison a replay makes, so stdout as
//! text and stderr are not compared, and a JSON output that is no stream of JSON values in either run is
//! refused as the difference the comparison reports for it.
//!
//! What is stored has the root of its tree replaced already, by the runner and the snapshot. The content
//! of a file that is as the fixture made it is not stored: a record keeps the hash alone.
//!
//! A record is written whole or not at all: into a directory beside `record/`, read back as a stored
//! snapshot is read, and only then moved into place, over the record that was there when re-recording was
//! asked for.

use std::fmt;
use std::fs::Permissions;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::compare::{
    self, Difference, EXIT_CODE_FILE, STDERR_FILE, STDOUT_FILE, STDOUT_JSON_FILE, StepRecord,
};
use super::fixture::{self, FixtureError, ROOT_TOKEN, Writable};
use super::model::{self, Facility, Malformed, Meta, Scenario};
use super::runner::{self, RunFailure};
use super::snapshot::{AFTER, BEFORE, Snapshot, SnapshotError};
use crate::env::PinnedEnv;
use crate::git::{Git, GitError};
use crate::tree::TempTree;

/// The directory of a record that holds its steps.
pub(super) const STEPS_DIRECTORY: &str = "steps";

/// The directory of a step that holds its calls to stubbed programs, one file for each.
pub(super) const CALLS_DIRECTORY: &str = "calls";

/// What `git --version` writes before the version.
const GIT_VERSION_PREFIX: &str = "git version ";

/// What a record is made with.
#[derive(Clone, Debug)]
pub struct RecordOptions {
    /// The executable every step runs: an absolute path.
    pub executable: PathBuf,
    /// Additions to the environment of every step, after the step's own. Every `<ROOT>` of a value becomes
    /// the root of the tree the step runs in. They are not part of the digest of the environment.
    pub extra_env: Vec<(String, String)>,
    /// Replace a record that is there.
    pub rerecord: bool,
    /// Leave both trees on disk and name them on stderr.
    pub keep: bool,
}

/// Why no record was written.
#[derive(Debug)]
pub enum RecordError {
    /// The scenario may not be recorded as it is described: it does not parse, names something that does
    /// not stay inside its tree, or has a step that asks for
    /// what the runner refuses.
    Malformed(Malformed),
    /// The scenario needs these facilities, which the runner does not have. Nothing was started.
    Deferred(Vec<Facility>),
    /// The scenario has a record, and re-recording was not asked for.
    Exists,
    /// The fixture was not built.
    Fixture(FixtureError),
    /// A step gave no observation, or the state of a tree could not be taken.
    Run(RunFailure),
    /// The two runs differ: the first difference, under the rules of the comparison.
    Unstable(Difference),
    /// Git did not tell its version.
    Git(GitError),
    /// The content a step stored for `path` holds the root of its tree, which is replaced only in content
    /// that is valid UTF-8.
    HoldsRoot { step: u32, path: String },
    /// The record does not write or read as a stored snapshot.
    Snapshot(SnapshotError),
    /// A file of the scenario directory could not be read, or one of the record not written.
    Io { path: PathBuf, error: io::Error },
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(malformed) => malformed.fmt(f),
            Self::Deferred(facilities) => {
                let names: Vec<&str> = facilities.iter().map(|facility| facility.name()).collect();
                write!(f, "the scenario needs {}", names.join(", "))
            }
            Self::Exists => f.write_str("the scenario has a record"),
            Self::Fixture(error) => error.fmt(f),
            Self::Run(failure) => failure.fmt(f),
            Self::Unstable(difference) => {
                let step = difference
                    .step
                    .map_or(String::new(), |step| format!(" of step {step}"));
                write!(
                    f,
                    "the record is not stable between two roots: {:?}{step} at {}: {} against {}",
                    difference.dimension,
                    difference.subject,
                    difference.recorded,
                    difference.observed
                )
            }
            Self::Git(error) => write!(f, "git did not tell its version: {error}"),
            Self::HoldsRoot { step, path } => write!(
                f,
                "the content step {step} stored for {path} holds the root of its tree"
            ),
            Self::Snapshot(error) => write!(f, "the record is no stored snapshot: {error}"),
            Self::Io { path, error } => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for RecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Malformed(malformed) => Some(malformed),
            Self::Fixture(error) => Some(error),
            Self::Run(failure) => Some(failure),
            Self::Git(error) => Some(error),
            Self::Snapshot(error) => Some(error),
            Self::Io { error, .. } => Some(error),
            Self::Deferred(_) | Self::Exists | Self::Unstable(_) | Self::HoldsRoot { .. } => None,
        }
    }
}

/// Records the scenario of the directory `scenario_dir` with the executable of `options`, and writes
/// `record/` with its `meta.toml` when two runs under two roots agree. The module says what is refused,
/// compared, and stored. An error leaves the scenario directory as it was, a record that was there included.
pub fn record(scenario_dir: &Path, options: &RecordOptions) -> Result<(), RecordError> {
    let scenario = Scenario::load(scenario_dir).map_err(RecordError::Malformed)?;
    let malformed = |key: &str, reason: String| {
        RecordError::Malformed(Malformed {
            scenario: scenario.id.clone(),
            key: key.to_owned(),
            reason,
        })
    };
    let not_run = |failure: RunFailure| match failure {
        RunFailure::Unconfined { step, cwd } => malformed(
            runner::CWD_KEY,
            format!(
                "step {step}: {} is no directory inside the tree",
                cwd.display()
            ),
        ),
        RunFailure::Refused { step, key, reason } => {
            malformed(key, format!("step {step}: {reason}"))
        }
        failure => RecordError::Run(failure),
    };
    if let Some(refused) = runner::refused(&scenario, &options.extra_env) {
        return Err(not_run(refused));
    }
    let missing: Vec<Facility> = scenario
        .needs
        .iter()
        .copied()
        .filter(|facility| !runner::SUPPORTED.contains(facility))
        .collect();
    if !missing.is_empty() {
        return Err(RecordError::Deferred(missing));
    }
    let place = scenario_dir.join(model::RECORD);
    if place.symlink_metadata().is_ok() && !options.rerecord {
        return Err(RecordError::Exists);
    }
    let unread = |path: &Path| {
        let path = path.to_path_buf();
        move |error| RecordError::Io { path, error }
    };
    let mut meta = Meta {
        git_version: String::new(),
        environment: PinnedEnv::for_root(&String::from_utf8_lossy(ROOT_TOKEN)).digest(),
        description: scenario
            .description_digest()
            .map_err(unread(scenario_dir))?,
    };

    let run = || -> Result<(Held, Vec<StepRecord>), RecordError> {
        let tree = fixture::build(&scenario).map_err(|error| match error {
            FixtureError::Malformed(malformed) => RecordError::Malformed(malformed),
            error => RecordError::Fixture(error),
        })?;
        let tree = Held {
            scenario: &scenario,
            tree: Some(tree),
            keep: options.keep,
        };
        let steps = runner::run_steps(
            &scenario,
            tree.get(),
            &options.executable,
            &options.extra_env,
        )
        .map_err(not_run)?;
        Ok((tree, steps))
    };
    let (first_tree, first) = run()?;
    let (_second_tree, second) = run()?;
    let tree = first_tree.get();
    meta.environment = tree.env().digest();
    meta.git_version = Git::new(tree)
        .and_then(|git| git.run(tree.root(), &["--version"]))
        .map_err(RecordError::Git)?
        .trim()
        .trim_start_matches(GIT_VERSION_PREFIX)
        .to_owned();

    let before = |steps: &[StepRecord]| steps.first().map(|step| step.before.clone());
    let fixture = match (before(&first), before(&second)) {
        (Some(first), Some(second)) => compare::fixture(&first, &second),
        _ => None,
    };
    let differences = || {
        compare::differences(&scenario, &first, &second)
            .into_iter()
            .next()
    };
    if let Some(difference) = fixture.or_else(differences) {
        return Err(RecordError::Unstable(difference));
    }
    let root = tree.root().as_os_str().as_bytes();
    for (index, step) in first.iter().enumerate() {
        let holds = |content: &Vec<u8>| content.windows(root.len()).any(|window| window == root);
        if let Some((path, _)) = step.after.files.iter().find(|(_, content)| holds(content)) {
            return Err(RecordError::HoldsRoot {
                step: number(index),
                path: path.clone(),
            });
        }
    }

    let staging = tempfile::Builder::new()
        .prefix("record-")
        .tempdir_in(scenario_dir)
        .map_err(unread(scenario_dir))?;
    write(staging.path(), &first, &meta)?;
    // The record that is there is moved aside and removed only once the new one is in its place.
    let retired = tempfile::Builder::new()
        .prefix("record-")
        .tempdir_in(scenario_dir)
        .map_err(unread(scenario_dir))?;
    let aside = retired.path().join(model::RECORD);
    let replaced = place.symlink_metadata().is_ok();
    if replaced {
        std::fs::rename(&place, &aside).map_err(unread(&place))?;
    }
    if let Err(error) = std::fs::rename(staging.path(), &place) {
        if replaced {
            let _ = std::fs::rename(&aside, &place);
        }
        return Err(unread(&place)(error));
    }
    // The directory was moved, so there is none left to remove.
    let _ = staging.keep();
    Ok(())
}

/// The number of the step at `index`, counted from 1.
fn number(index: usize) -> u32 {
    u32::try_from(index + 1).unwrap_or(u32::MAX)
}

/// A tree a record runs in. Dropping it makes the directories its fixture made read-only writable again;
/// a tree that is kept is then left on disk and named on stderr.
struct Held<'a> {
    scenario: &'a Scenario,
    tree: Option<TempTree>,
    keep: bool,
}

impl Held<'_> {
    fn get(&self) -> &TempTree {
        self.tree.as_ref().expect("the tree is held until the drop")
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(tree) = &self.tree {
            drop(Writable {
                scenario: self.scenario,
                tree,
            });
        }
        if !self.keep {
            return;
        }
        if let Some(tree) = self.tree.take() {
            let _ = writeln!(
                io::stderr(),
                "kept the isolated tree {}",
                tree.root().display()
            );
            std::mem::forget(tree);
        }
    }
}

/// Writes `steps` and `meta` to `directory` as a record, and reads every snapshot of it back.
fn write(directory: &Path, steps: &[StepRecord], meta: &Meta) -> Result<(), RecordError> {
    let unwritten = |path: &Path| {
        let path = path.to_path_buf();
        move |error| RecordError::Io { path, error }
    };
    let file =
        |path: PathBuf, content: &[u8]| std::fs::write(&path, content).map_err(unwritten(&path));
    // A temporary directory is its owner's alone, and a record is read by whoever reads the scenario.
    std::fs::set_permissions(directory, Permissions::from_mode(0o755))
        .map_err(unwritten(directory))?;
    let meta_file = Path::new(model::META)
        .strip_prefix(model::RECORD)
        .unwrap_or(Path::new(model::META));
    file(directory.join(meta_file), meta.to_toml().as_bytes())?;

    let mut previous: Option<Snapshot> = None;
    for (index, step) in steps.iter().enumerate() {
        let step_directory = directory
            .join(STEPS_DIRECTORY)
            .join(format!("{:02}", number(index)));
        std::fs::create_dir_all(&step_directory).map_err(unwritten(&step_directory))?;
        let exit = format!("{}\n", compare::exit_text(step.exit));
        file(step_directory.join(EXIT_CODE_FILE), exit.as_bytes())?;
        file(step_directory.join(STDOUT_FILE), &step.stdout)?;
        file(step_directory.join(STDERR_FILE), &step.stderr)?;
        if let Some(json) = &step.stdout_json {
            file(step_directory.join(STDOUT_JSON_FILE), json.as_bytes())?;
        }
        for (index, call) in step.calls.iter().enumerate() {
            let directory = step_directory.join(CALLS_DIRECTORY);
            std::fs::create_dir_all(&directory).map_err(unwritten(&directory))?;
            file(
                directory.join(format!("{:03}.json", index + 1)),
                call.to_json().as_bytes(),
            )?;
        }
        let (before, after) = (step_directory.join(BEFORE), step_directory.join(AFTER));
        step.before.write(&before).map_err(RecordError::Snapshot)?;
        step.after.write(&after).map_err(RecordError::Snapshot)?;
        let before = Snapshot::read(&before, previous.as_ref()).map_err(RecordError::Snapshot)?;
        let after = Snapshot::read(&after, Some(&before)).map_err(RecordError::Snapshot)?;
        previous = Some(after);
    }
    Ok(())
}
