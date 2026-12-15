//! `cargo dev bless`: records the scenarios with the `winter-workspace` binary Cargo builds, and so writes
//! what the binary does as the record every later replay is held to.
//!
//! [`run`] is the command. It reads its arguments, builds the binary, and hands the path of the binary to
//! [`bless`], which asks [`refusals`] whether the run may start and then goes through the record step for
//! every scenario that was not refused or skipped. What it reports goes to the writer it is given, one line
//! per scenario.
//!
//! # What is refused before the binary is started
//!
//! [`refusals`] decides over explicit inputs, the caller's `PATH` value, the scenarios root, and the
//! scenarios asked for, and starts nothing. It refuses the whole run when `PATH` names no directory that
//! holds an executable `git`. It refuses one scenario when its description does not read as the model reads
//! it, a path that is not confined included, when it has
//! a step that asks for what the runner refuses without a tree, a variable, a value, an argument that names
//! an absolute path, or an input, when its directory has an entry whose name starts with `record-`, which
//! only a run that did not end leaves there, and when it has `record/` and re-recording was not asked for.
//! A scenario that needs a facility the runner lacks is skipped, which fails nothing.
//!
//! What the runner can refuse only on the built tree, a working directory that resolves outside it and an
//! argument that leads out of it from there, is refused by the record step.
//!
//! # After a record is written
//!
//! When the scenario directory lies in a git repository, every file of the new `record/` is checked against
//! it: a file an ignore rule matches, and a file whose path git would not take into an index, fail the
//! scenario, and its `record/` is removed. A record the run is to replace is moved aside before the record
//! step, into a directory `record-XXXXXX` of the scenario directory, and removed once its successor is
//! taken; when none is written, or the one written is refused, it is moved back by a rename. When it cannot
//! be moved back, `record/` is left absent and the report names where the record is kept; a refused record
//! that cannot be moved out of its place stays there, with the same note. A panic during the record step
//! removes neither the record set aside nor its directory: the record is moved back when `record/` is
//! absent and the rename succeeds, and otherwise stays whole in that directory. A run that is killed during
//! the record step leaves `record/` absent and the record whole in that directory. Whatever leaves the
//! directory there, the next run that names the scenario, and the next for every missing record, whether
//! `record/` is there or not, refuses the scenario and names it, and removes nothing. The check adds nothing
//! to the repository: the paths are taken into an index of their own in the temporary directory, without
//! their content.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{BufReader, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use cargo_metadata::Message;

use winter_workspace_test_support::scenario::compare::Dimension;
use winter_workspace_test_support::scenario::record::{RecordError, RecordOptions, record};
use winter_workspace_test_support::scenario::runner::{RunFailure, SUPPORTED, refused};
use winter_workspace_test_support::scenario::{Facility, Malformed, Scenario, State, discover};

/// What every git command is given, beside `PATH` and `HOME`.
pub const GIT_ENVIRONMENT: [(&str, &str); 4] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("LC_ALL", "C.UTF-8"),
];

/// The directory of a scenario that holds its record.
const RECORD: &str = "record";

/// How the name of a directory starts that a run makes in a scenario directory and removes before it ends:
/// those of the record step, and the one a record is set aside in.
const UNENDED: &str = "record-";

const USAGE: &str = "usage: cargo dev bless <scenario id>... [--rerecord] [--keep]\n       \
                     cargo dev bless --all-missing";

/// What the arguments of the command ask for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// The scenarios named, each `<command>/<name>`.
    pub ids: Vec<String>,
    /// Record every scenario that has no record, and none that has. One that has a record and what a run
    /// that did not end left beside it is refused, as it is when it is named.
    pub all_missing: bool,
    /// Replace the record of a named scenario that has one.
    pub rerecord: bool,
    /// Leave both trees of every record on disk.
    pub keep: bool,
}

impl Request {
    /// Reads the arguments after `bless`. The error says what is wrong with them.
    pub fn parse(args: &[OsString]) -> Result<Self, String> {
        let mut request = Self::default();
        for arg in args {
            match arg.to_str() {
                Some("--rerecord") => request.rerecord = true,
                Some("--keep") => request.keep = true,
                Some("--all-missing") => request.all_missing = true,
                Some(id) if !id.starts_with('-') => {
                    if request.ids.iter().any(|named| named == id) {
                        return Err(format!("the scenario {id} is named twice"));
                    }
                    request.ids.push(id.to_owned());
                }
                _ => return Err(format!("unknown argument {}", arg.display())),
            }
        }
        if request.all_missing {
            if !request.ids.is_empty() {
                return Err("--all-missing takes no scenario id".to_owned());
            }
            if request.rerecord || request.keep {
                return Err("--all-missing takes no other option".to_owned());
            }
        } else if request.ids.is_empty() {
            return Err("no scenario is named".to_owned());
        }
        Ok(request)
    }
}

/// Why a run does not start, whatever scenarios it names.
#[derive(Debug)]
pub enum Refusal {
    /// The scenarios root cannot be listed.
    Scenarios { path: PathBuf, reason: String },
    /// The caller's `PATH` names no directory that holds an executable `git`.
    NoGit,
    /// No temporary home could be made for git.
    Git { command: String, reason: String },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scenarios { path, reason } => write!(f, "{}: {reason}", path.display()),
            Self::NoGit => f.write_str("PATH names no directory that holds an executable git"),
            Self::Git { command, reason } => write!(f, "`{command}` failed: {reason}"),
        }
    }
}

impl std::error::Error for Refusal {}

/// What is done with one scenario of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It is recorded.
    Record,
    /// It is not recorded, and the run fails: the reason, which names the scenario.
    Refused(String),
    /// It needs these facilities, which the runner lacks. It is not recorded, and the run does not fail.
    Skipped(Vec<Facility>),
}

/// One scenario of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub id: String,
    pub dir: PathBuf,
    pub verdict: Verdict,
}

/// A run that may start: what is done with each scenario, and the git its checks use.
#[derive(Debug)]
pub struct Admission {
    /// The scenarios of the run, in the order they are recorded.
    pub scenarios: Vec<Named>,
    git: Git,
}

/// The git every command of a run uses, and the environment it is given.
#[derive(Debug)]
struct Git {
    /// The directory of git.
    directory: PathBuf,
    /// The `HOME` of every command.
    home: tempfile::TempDir,
}

impl Git {
    /// Git as the first directory of `path` that is absolute and holds an executable `git` has it.
    fn find(path: Option<&OsStr>) -> Result<Self, Refusal> {
        let directory = path
            .and_then(|path| {
                std::env::split_paths(path).find(|directory| {
                    directory.is_absolute() && is_executable(&directory.join("git"))
                })
            })
            .ok_or(Refusal::NoGit)?;
        let home = tempfile::Builder::new()
            .prefix("winter-workspace-bless-")
            .tempdir()
            .map_err(|error| Refusal::Git {
                command: "git".to_owned(),
                reason: format!("no temporary directory for its HOME: {error}"),
            })?;
        Ok(Self { directory, home })
    }

    /// `git -C <directory> <args>`, under the cleared environment and `extra`, reading `input` when one is
    /// given. The error names the command.
    fn run(
        &self,
        directory: &Path,
        args: &[&str],
        extra: &[(&str, &Path)],
        input: Option<&Path>,
    ) -> Result<Output, (String, String)> {
        let named = format!("git -C {} {}", directory.display(), args.join(" "));
        let failed = |error: std::io::Error| (named.clone(), error.to_string());
        let mut search = self.directory.clone().into_os_string();
        search.push(":/usr/bin:/bin");
        let mut command = Command::new(self.directory.join("git"));
        command
            .arg("-C")
            .arg(directory)
            .args(args)
            .env_clear()
            .env("PATH", search)
            .env("HOME", self.home.path())
            .envs(GIT_ENVIRONMENT)
            .envs(extra.iter().copied())
            .stdin(match input {
                Some(input) => Stdio::from(File::open(input).map_err(failed)?),
                None => Stdio::null(),
            });
        command.output().map_err(failed)
    }
}

/// Whether `path`, every link followed, is a file some permission lets execute.
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Decides whether a run may start, and what it does with each scenario, starting nothing.
///
/// `path` is the value of the caller's `PATH`, `scenarios_root` the directory that holds the scenarios, and
/// `request` says which scenarios are asked for and whether a record may be replaced. The module lists what
/// is refused.
pub fn refusals(
    path: Option<&OsStr>,
    scenarios_root: &Path,
    request: &Request,
) -> Result<Admission, Refusal> {
    let git = Git::find(path)?;
    let scenarios = if request.all_missing {
        let found = discover(scenarios_root).map_err(|error| Refusal::Scenarios {
            path: scenarios_root.to_path_buf(),
            reason: error.to_string(),
        })?;
        // A scenario with a record is passed over unless a run that did not end left something beside it.
        let missing = found
            .into_iter()
            .filter(|entry| entry.state != State::Recorded || left_by_a_run(&entry.dir).is_some());
        missing
            .map(|entry| Named {
                verdict: match &entry.state {
                    State::Malformed(malformed) => Verdict::Refused(malformed.to_string()),
                    _ => verdict(&entry.id, &entry.dir, false),
                },
                id: entry.id,
                dir: entry.dir,
            })
            .collect()
    } else {
        let named = request.ids.iter().map(|id| {
            let dir = scenarios_root.join(id);
            let verdict = match id.split('/').collect::<Vec<_>>()[..] {
                [command, name] if !command.is_empty() && !name.is_empty() => {
                    verdict(id, &dir, request.rerecord)
                }
                _ => Verdict::Refused(format!("{id} is no scenario id: <command>/<name>")),
            };
            Named {
                id: id.clone(),
                dir,
                verdict,
            }
        });
        named.collect()
    };
    Ok(Admission { scenarios, git })
}

/// What is done with the scenario `id` of the directory `dir`, read without a tree and without a start of
/// anything.
fn verdict(id: &str, dir: &Path, rerecord: bool) -> Verdict {
    let scenario = match Scenario::load(dir) {
        Ok(scenario) => scenario,
        Err(malformed) => return Verdict::Refused(malformed.to_string()),
    };
    match refused(&scenario, &[]) {
        None => {}
        Some(RunFailure::Refused { step, key, reason }) => {
            let malformed = Malformed {
                scenario: scenario.id,
                key: key.to_owned(),
                reason: format!("step {step}: {reason}"),
            };
            return Verdict::Refused(malformed.to_string());
        }
        Some(failure) => return Verdict::Refused(format!("the scenario {id}: {failure}")),
    }
    if let Some(left) = left_by_a_run(dir) {
        return Verdict::Refused(format!(
            "the scenario {id} has {left}/, which a run that did not end left there: the record that \
             run set aside, when there was one, is {left}/{RECORD}"
        ));
    }
    let missing: Vec<Facility> = scenario
        .needs
        .iter()
        .copied()
        .filter(|facility| !SUPPORTED.contains(facility))
        .collect();
    if !missing.is_empty() {
        return Verdict::Skipped(missing);
    }
    if dir.join(RECORD).symlink_metadata().is_ok() && !rerecord {
        return Verdict::Refused(format!(
            "the scenario {id} has {RECORD}/, and --rerecord was not given"
        ));
    }
    Verdict::Record
}

/// The name of the first entry of the scenario directory `dir`, in the order of the names, that starts with
/// [`UNENDED`]: what a run that did not end left there.
fn left_by_a_run(dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    let names = entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
    names.filter(|name| name.starts_with(UNENDED)).min()
}

/// The names of `facilities`, joined.
fn names(facilities: &[Facility]) -> String {
    let names: Vec<&str> = facilities.iter().map(|facility| facility.name()).collect();
    names.join(", ")
}

/// Runs `cargo dev bless` with the arguments `args`, those after `bless`, and answers the exit code: 0 when
/// every scenario asked for was recorded or skipped, 1 when the binary was not built, the run or a scenario
/// was refused, or a record was unstable, 2 for arguments that do not read.
///
/// `env` looks up one variable of the caller's environment, and is asked for `CARGO` and `PATH`. `root` is
/// the repository root, where the binary is built; its scenarios are recorded. What the command reports is
/// written to `err`.
pub fn run(
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    root: &Path,
    err: &mut dyn Write,
) -> u8 {
    let request = match Request::parse(args) {
        Ok(request) => request,
        Err(reason) => {
            let _ = writeln!(err, "bless: {reason}\n{USAGE}");
            return 2;
        }
    };
    let Some(cargo) = env("CARGO").map(PathBuf::from) else {
        let _ = writeln!(
            err,
            "bless: the CARGO environment variable is not set; run the driver through `cargo dev`"
        );
        return 1;
    };
    let executable = match build(&cargo, root) {
        Ok(executable) => executable,
        Err(reason) => {
            let _ = writeln!(err, "bless: the binary was not built: {reason}");
            return 1;
        }
    };
    let path = env("PATH");
    bless(
        &request,
        &executable,
        path.as_deref(),
        &root.join(crate::SCENARIOS),
        err,
    )
}

/// The package of the binary the scenarios record.
const PACKAGE: &str = "winter-workspace";

/// Builds the binary of the repository at `root` with `cargo` and answers its path. The error says why
/// there is none.
fn build(cargo: &Path, root: &Path) -> Result<PathBuf, String> {
    let mut child = Command::new(cargo)
        .args([
            "build",
            "--locked",
            "--offline",
            "--package",
            PACKAGE,
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("`{}` did not start: {error}", cargo.display()))?;
    let stdout = child.stdout.take().ok_or("cargo gave no output")?;
    let mut executable = None;
    for message in Message::parse_stream(BufReader::new(stdout)).flatten() {
        if let Message::CompilerArtifact(artifact) = message
            && artifact.target.name == PACKAGE
            && let Some(path) = artifact.executable
        {
            executable = Some(path.into_std_path_buf());
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("cargo did not end: {error}"))?;
    if !status.success() {
        return Err(format!("cargo build ended with {status}"));
    }
    executable.ok_or_else(|| format!("cargo build made no executable of {PACKAGE}"))
}

/// Records the scenarios `request` asks for with the `executable`, an absolute path, under the `PATH` value
/// `path`, and answers the exit code [`run`] does.
pub fn bless(
    request: &Request,
    executable: &Path,
    path: Option<&OsStr>,
    scenarios_root: &Path,
    err: &mut dyn Write,
) -> u8 {
    let admission = match refusals(path, scenarios_root, request) {
        Ok(admission) => admission,
        Err(refusal) => {
            let _ = writeln!(err, "bless: refused: {refusal}");
            return 1;
        }
    };

    let mut failed = false;
    let mut admitted = Vec::new();
    for scenario in &admission.scenarios {
        match &scenario.verdict {
            Verdict::Record => admitted.push(scenario),
            Verdict::Refused(reason) => {
                failed = true;
                let _ = writeln!(err, "refused {}: {reason}", scenario.id);
            }
            Verdict::Skipped(facilities) => {
                let _ = writeln!(
                    err,
                    "skipped {}: it needs {}, which the runner lacks",
                    scenario.id,
                    names(facilities)
                );
            }
        }
    }

    let options = RecordOptions {
        executable: executable.to_path_buf(),
        extra_env: Vec::new(),
        rerecord: request.rerecord,
        keep: request.keep,
    };
    for scenario in admitted {
        match record_one(scenario, &options, &admission.git) {
            Ok(Recorded::Written) => {
                let _ = writeln!(err, "recorded {}", scenario.id);
            }
            Ok(Recorded::Skipped(facilities)) => {
                let _ = writeln!(
                    err,
                    "skipped {}: it needs {}, which the runner lacks",
                    scenario.id,
                    names(&facilities)
                );
            }
            Err(reason) => {
                failed = true;
                let _ = writeln!(err, "refused {}: {reason}", scenario.id);
            }
        }
    }
    u8::from(failed)
}

/// How the record step ended for a scenario it did not fail.
enum Recorded {
    Written,
    Skipped(Vec<Facility>),
}

/// The name a refused record has in the directory that holds the record set aside.
const REFUSED: &str = "refused";

/// A record set aside while its successor is made: `record` of a directory `record-XXXXXX` beside its
/// place, the name the record step gives its own temporary directories there, which discovery and replay
/// pass over. It got there by a rename, and leaves by one.
///
/// Nothing removes that directory but [`Aside::discard`] and a put-back that moved the record back. Dropped
/// while the thread unwinds from a panic, this moves the record back when nothing is at its place, and then
/// removes the directory only when it is empty; when something is at its place, or the record cannot be
/// moved, the directory is left as it is.
struct Aside {
    /// The directory `record-XXXXXX`.
    directory: PathBuf,
    /// Where the record was, and goes back to.
    place: PathBuf,
}

impl Aside {
    /// Moves the record at `place`, in the scenario directory `dir`, aside. An error leaves it in its place.
    fn take(dir: &Path, place: &Path) -> std::io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix(UNENDED)
            .tempdir_in(dir)?
            .keep();
        if let Err(error) = std::fs::rename(place, directory.join(RECORD)) {
            // It holds nothing, and what is not empty is not removed by this.
            let _ = std::fs::remove_dir(&directory);
            return Err(error);
        }
        Ok(Self {
            directory,
            place: place.to_path_buf(),
        })
    }

    /// Removes the record set aside and its directory, once its successor stands. The error names what is
    /// left.
    fn discard(self) -> Result<(), String> {
        std::fs::remove_dir_all(&self.directory).map_err(|error| {
            format!(
                "the new record is in its place, and the one before it could not be removed from {}: {error}",
                self.directory.display()
            )
        })
    }

    /// Moves the record set aside back to its place and removes the directory it was in. When `occupied`,
    /// its place holds a refused record, which is first moved into that directory and so removed with it.
    ///
    /// An error is the rest of the report. Whenever the record set aside is not back, its directory is
    /// kept and the error names where the record is: its place is then empty, or, when the refused record
    /// could not be moved out of it, holds that record whole.
    fn put_back(self, occupied: bool) -> Result<(), String> {
        let previous = self.directory.join(RECORD);
        let refused = self.directory.join(REFUSED);
        if occupied && let Err(error) = std::fs::rename(&self.place, &refused) {
            return Err(format!(
                "the record that was refused could not be moved out of its place: {error}; the one before \
                 it is kept at {}",
                previous.display()
            ));
        }
        if let Err(error) = std::fs::rename(&previous, &self.place) {
            let left = match occupied.then(|| std::fs::remove_dir_all(&refused)) {
                Some(Err(error)) => {
                    format!(
                        "; the one that was refused is left at {}: {error}",
                        refused.display()
                    )
                }
                _ => String::new(),
            };
            return Err(format!(
                "the one before it could not be put back: {error}; it is kept at {}{left}",
                previous.display()
            ));
        }
        std::fs::remove_dir_all(&self.directory).map_err(|error| {
            format!(
                "the one before it is back in its place, and {} could not be removed: {error}",
                self.directory.display()
            )
        })
    }
}

impl Drop for Aside {
    fn drop(&mut self) {
        if !std::thread::panicking() || self.place.symlink_metadata().is_ok() {
            return;
        }
        if std::fs::rename(self.directory.join(RECORD), &self.place).is_ok() {
            let _ = std::fs::remove_dir(&self.directory);
        }
    }
}

/// Why a scenario has no new record that stands.
struct Unrecorded {
    reason: String,
    /// Whether a record was written and is in its place, refused.
    written: bool,
}

/// Records `scenario` and checks the record that was written against the repository it lies in. The error
/// is the reason the scenario is reported as refused.
///
/// A record the run is to replace is moved aside before the record step, by a rename inside the scenario
/// directory, and removed only once its successor is written and the repository takes it. When the step
/// writes none, or the check refuses the one it wrote, the refused record is moved out of its place and the
/// one set aside is moved back, each by a rename, so `record/` is the record that was there, whole, or,
/// when it cannot be moved back, absent, and the error names where it is kept. Only a refused record that
/// cannot be moved out of its place stays there, whole, with the same note. A record that replaces none
/// and is refused is removed, and the error says so when it could not be.
///
/// A panic that unwinds through this while a record is set aside removes neither that record nor its
/// directory: the record is moved back when `record/` is absent and the rename succeeds, and is otherwise
/// left whole in its directory, as it is beside a record the step wrote, which was then not checked against
/// the repository. A process killed during the record step leaves `record/` absent and the record that was
/// there whole in that directory. The next run refuses a scenario with such a directory and names it.
fn record_one(scenario: &Named, options: &RecordOptions, git: &Git) -> Result<Recorded, String> {
    let place = scenario.dir.join(RECORD);
    let aside = if options.rerecord && place.symlink_metadata().is_ok() {
        Some(Aside::take(&scenario.dir, &place).map_err(|error| {
            format!("the record that is there could not be set aside, and nothing was run: {error}")
        })?)
    } else {
        None
    };
    match (written(scenario, options, git), aside) {
        (Ok(Recorded::Written), Some(aside)) => aside.discard().map(|()| Recorded::Written),
        (Ok(Recorded::Skipped(facilities)), Some(aside)) => match aside.put_back(false) {
            Ok(()) => Ok(Recorded::Skipped(facilities)),
            Err(rest) => Err(format!(
                "it needs {}, which the runner lacks; {rest}",
                names(&facilities)
            )),
        },
        (Ok(recorded), None) => Ok(recorded),
        (Err(unrecorded), Some(aside)) => {
            let reason = unrecorded.reason;
            Err(
                match (aside.put_back(unrecorded.written), unrecorded.written) {
                    (Ok(()), false) => reason,
                    (Ok(()), true) => format!(
                        "{reason}; the record was removed, and the one before it is back in its place"
                    ),
                    (Err(rest), _) => format!("{reason}; {rest}"),
                },
            )
        }
        (Err(unrecorded), None) if unrecorded.written => {
            let reason = unrecorded.reason;
            Err(match std::fs::remove_dir_all(&place) {
                Ok(()) => format!("{reason}; the record was removed"),
                Err(error) => format!("{reason}; the record could not be removed: {error}"),
            })
        }
        (Err(unrecorded), None) => Err(unrecorded.reason),
    }
}

/// The record step for `scenario`, and the check of what it wrote against the repository. A scenario that
/// has a record in its place when this is called is not recorded.
fn written(scenario: &Named, options: &RecordOptions, git: &Git) -> Result<Recorded, Unrecorded> {
    let unwritten = |reason: String| Unrecorded {
        reason,
        written: false,
    };
    match record(&scenario.dir, options) {
        Ok(()) => {}
        Err(RecordError::Deferred(facilities)) => return Ok(Recorded::Skipped(facilities)),
        // A comparison rule that does not read, or relaxes nothing, is a fault of the description: the
        // comparison answers it as a difference without a step, and the record step passes that on.
        Err(RecordError::Unstable(difference))
            if difference.dimension == Dimension::Malformed
                || (difference.step.is_none()
                    && matches!(difference.dimension, Dimension::Json | Dimension::Files)) =>
        {
            return Err(unwritten(format!(
                "the scenario {} is malformed at the comparison rule `{}`: {}",
                scenario.id, difference.subject, difference.recorded
            )));
        }
        Err(error) => return Err(unwritten(error.to_string())),
    }
    let reason = match unaccepted(git, &scenario.dir) {
        Ok(None) => return Ok(Recorded::Written),
        Ok(Some((path, why))) => {
            format!("the repository of the scenarios would not take {path}: {why}")
        }
        Err((command, reason)) => format!(
            "the record could not be checked against the repository of the scenarios: `{command}` failed: \
             {reason}"
        ),
    };
    Err(Unrecorded {
        reason,
        written: true,
    })
}

/// The first file of `record/` of the scenario directory `dir` that the git repository `dir` lies in would
/// not accept, by its path from `dir`, with the reason; `None` when it accepts every one, and when `dir`
/// lies in no repository.
fn unaccepted(git: &Git, dir: &Path) -> Result<Option<(String, &'static str)>, (String, String)> {
    let inside = git.run(dir, &["rev-parse", "--show-toplevel"], &[], None)?;
    if !inside.status.success() {
        return Ok(None);
    }
    let unread = |path: &Path| {
        let path = path.display().to_string();
        move |error: std::io::Error| (path, error.to_string())
    };
    let mut files = Vec::new();
    let mut pending = vec![PathBuf::from(RECORD)];
    while let Some(directory) = pending.pop() {
        let absolute = dir.join(&directory);
        for entry in std::fs::read_dir(&absolute).map_err(unread(&absolute))? {
            let entry = entry.map_err(unread(&absolute))?;
            let path = directory.join(entry.file_name());
            if entry.file_type().map_err(unread(&absolute))?.is_dir() {
                pending.push(path);
            } else {
                files.push(path.into_os_string().into_vec());
            }
        }
    }
    files.sort();
    let list = git.home.path().join("paths");
    let index = git.home.path().join("index");
    let mut listed = Vec::new();
    for file in &files {
        listed.extend_from_slice(file);
        listed.push(0);
    }
    std::fs::write(&list, listed).map_err(unread(&list))?;
    let _ = std::fs::remove_file(&index);
    let paths = |output: &[u8]| -> BTreeSet<Vec<u8>> {
        let paths = output.split(|byte| *byte == 0);
        paths
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    };
    let shown = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
    let failed = |args: &[&str], output: &Output| {
        let named = format!("git -C {} {}", dir.display(), args.join(" "));
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        (named, format!("{}: {stderr}", output.status))
    };

    // Exit 0 lists the paths an ignore rule matches, exit 1 says none is matched.
    let ignore = ["check-ignore", "-z", "--stdin"];
    let ignored = git.run(dir, &ignore, &[], Some(&list))?;
    match ignored.status.code() {
        Some(0) => {
            if let Some(path) = paths(&ignored.stdout).first() {
                return Ok(Some((shown(path), "an ignore rule matches it")));
            }
        }
        Some(1) => {}
        _ => return Err(failed(&ignore, &ignored)),
    }

    // The paths are taken into an index of their own, without their content: git leaves out, with a zero
    // exit, each path it would refuse in the index of the repository.
    let own_index = [("GIT_INDEX_FILE", index.as_path())];
    let add = ["update-index", "--add", "--info-only", "-z", "--stdin"];
    let added = git.run(dir, &add, &own_index, Some(&list))?;
    if !added.status.success() {
        return Err(failed(&add, &added));
    }
    let list_index = ["ls-files", "-z"];
    let taken = git.run(dir, &list_index, &own_index, None)?;
    if !taken.status.success() {
        return Err(failed(&list_index, &taken));
    }
    let taken = paths(&taken.stdout);
    let refused = files.iter().find(|file| !taken.contains(*file));
    Ok(refused.map(|path| (shown(path), "git takes no such path into an index")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_arguments_name_scenarios_or_every_missing_one() {
        let request = Request::parse(&args(&[
            "env-index/basic",
            "--rerecord",
            "doctor/clean",
            "--keep",
        ]))
        .unwrap();

        assert_eq!(request.ids, ["env-index/basic", "doctor/clean"]);
        assert!(request.rerecord && request.keep && !request.all_missing);

        let request = Request::parse(&args(&["--all-missing"])).unwrap();
        assert!(request.all_missing && request.ids.is_empty());
    }

    #[test]
    fn arguments_that_do_not_read_are_refused() {
        for unread in [
            &[][..],
            &["--rerecord"],
            &["a/b", "--reference"],
            &["a/b", "--unknown"],
            &["--all-missing", "a/b"],
            &["--all-missing", "--rerecord"],
            &["--all-missing", "--keep"],
            &["a/b", "a/b"],
            &["a/b", "c/d", "--rerecord", "a/b"],
        ] {
            assert!(Request::parse(&args(unread)).is_err(), "{unread:?}");
        }
    }
}
