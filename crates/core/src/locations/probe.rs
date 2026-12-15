//! What git tells of a checkout location: the rule that tells a repository from any other directory, the
//! branch, upstream, and counts a worktree's status and history give, and the counts of the workspace root.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::Counts;
use crate::files::ReadFiles;
use crate::programs::{Call, Exit, Finished, Group, Program, RunPrograms};
use crate::termination::{GitOperation, InternalError, RepoError, RepoMessage};
use crate::workspace_files::without_dot_parts;

/// Why a probe gave no counts.
#[derive(Debug)]
pub(crate) enum Failure {
    /// A git call failed.
    Repo(Box<RepoError>),
    /// Git could not be started, or wrote what does not read as the result of the call.
    Internal(InternalError),
}

impl From<InternalError> for Failure {
    fn from(error: InternalError) -> Self {
        Self::Internal(error)
    }
}

/// What git wrote on a call that succeeded, when it does not read as the result of that call.
#[derive(Debug, thiserror::Error)]
#[error("git {subcommand} wrote what does not read as its result: {output:?}")]
struct UnreadOutput {
    subcommand: &'static str,
    output: String,
}

impl UnreadOutput {
    fn failure(subcommand: &'static str, output: &[u8]) -> InternalError {
        InternalError::unexpected(Self {
            subcommand,
            output: String::from_utf8_lossy(output).into_owned(),
        })
    }
}

/// How many files with a `gitdir: ` line are read one after the other before the last is taken to name
/// nothing.
const GITDIR_FILES_READ: usize = 40;

/// Whether `location` is a repository, with symbolic links followed and no directory above it searched.
///
/// It is one when it is a git directory itself, when its `.git` is one, when its `.git` is a file that
/// starts `gitdir: ` and names such a directory or another such file, and when its `.git` is a regular file
/// whose every line reads `<key>: <value>` with one key `gitdir`, whatever that names.
pub(super) fn is_repository(files: &dyn ReadFiles, location: &Path) -> bool {
    let dot_git = location.join(".git");
    is_git_directory(files, location)
        || leads_to_a_git_directory(files, &dot_git, GITDIR_FILES_READ)
        || names_a_gitdir(files, &dot_git)
}

/// Whether `directory` holds the directories `objects` and `refs`, and `HEAD` as a file or as a symbolic
/// link whose target text starts with `refs`.
fn is_git_directory(files: &dyn ReadFiles, directory: &Path) -> bool {
    let head = directory.join("HEAD");
    files.is_dir(directory)
        && files.is_dir(&directory.join("objects"))
        && files.is_dir(&directory.join("refs"))
        && (files.is_file(&head)
            || matches!(
                files.read_link(&head),
                Ok(Some(target)) if target.as_os_str().as_bytes().starts_with(b"refs")
            ))
}

/// Whether `path` is a git directory, or a file that starts `gitdir: ` whose path, read from the directory
/// of the file, is in turn such a directory or such a file. At most `files_left` files are read.
fn leads_to_a_git_directory(files: &dyn ReadFiles, path: &Path, files_left: usize) -> bool {
    if is_git_directory(files, path) {
        return true;
    }
    if files_left == 0 {
        return false;
    }
    let Ok(Some(content)) = files.read(path) else {
        return false;
    };
    let Ok(content) = String::from_utf8(content) else {
        return false;
    };
    let Some(named) = content.trim_end().strip_prefix("gitdir: ") else {
        return false;
    };
    let named = Path::new(named);
    let next = match path.parent() {
        Some(above) if named.is_relative() => without_dot_parts(&above.join(named)),
        _ => named.to_path_buf(),
    };
    leads_to_a_git_directory(files, &next, files_left - 1)
}

/// Whether `path` is a regular file whose every line reads `<key>: <value>` and one of whose keys is
/// `gitdir`.
fn names_a_gitdir(files: &dyn ReadFiles, path: &Path) -> bool {
    if !files.is_file(path) {
        return false;
    }
    let Ok(Some(content)) = files.read(path) else {
        return false;
    };
    let Ok(content) = String::from_utf8(content) else {
        return false;
    };
    let mut named = false;
    for line in content.lines() {
        let parts: Vec<&str> = line.trim().split(": ").collect();
        let [key, _] = parts.as_slice() else {
            return false;
        };
        named |= *key == "gitdir";
    }
    named
}

/// The counts of the worktree at `location` of the repository `name`, against the branch `main` of its
/// remote `origin`.
///
/// A location that is no repository has the counts 0, 0, 0, and git is not started for it. Otherwise one
/// `git status` gives the dirty count and one `git rev-list` the commits behind and ahead. When that
/// `rev-list` fails and `origin/<main>` does not resolve, the worktree is neither ahead nor behind.
pub(super) fn worktree(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    location: &Path,
    name: &str,
    main: &str,
) -> Result<Counts, Failure> {
    if !is_repository(files, location) {
        return Ok(Counts {
            ahead: Some(0),
            behind: Some(0),
            dirty: Some(0),
        });
    }

    let dirty = status(programs, location, name)?.dirty;
    let (behind, ahead) = main_behind_and_ahead(programs, location, name, main)?;

    Ok(Counts {
        ahead: Some(ahead),
        behind: Some(behind),
        dirty: Some(dirty),
    })
}

/// What the one `git status` of the worktree at `location` of the repository `name` reads: its branch headers
/// and the counts of its entries.
pub(crate) fn status(
    programs: &dyn RunPrograms,
    location: &Path,
    name: &str,
) -> Result<Status, Failure> {
    let args = [
        "status",
        "--porcelain=v2",
        "--branch",
        "--untracked-files=all",
        "-z",
    ];
    let finished = git(programs, location, &args)?;
    if finished.exit != Exit::Code(0) {
        return Err(failed(
            GitOperation::StatusProbe,
            name,
            location,
            &args,
            &finished,
        ));
    }
    Ok(read_status(&finished.stdout)
        .ok_or_else(|| UnreadOutput::failure("status", &finished.stdout))?)
}

/// The commits the `HEAD` of the worktree at `location` is behind and ahead of the branch `main` of its remote
/// `origin`, in that order: 0 and 0 when the count fails and `origin/<main>` does not resolve.
pub(crate) fn main_behind_and_ahead(
    programs: &dyn RunPrograms,
    location: &Path,
    name: &str,
    main: &str,
) -> Result<(u64, u64), Failure> {
    let main_ref = format!("origin/{main}");
    let range = format!("{main_ref}...HEAD");
    let rev_list = ["rev-list", "--left-right", "--count", &range];
    let counted = git(programs, location, &rev_list)?;
    if counted.exit == Exit::Code(0) {
        return Ok(behind_and_ahead(&counted.stdout)
            .ok_or_else(|| UnreadOutput::failure("rev-list", &counted.stdout))?);
    }
    let resolved = git(
        programs,
        location,
        &["rev-parse", "--verify", "--quiet", &main_ref],
    )?;
    if resolved.exit == Exit::Code(0) {
        return Err(failed(
            GitOperation::MainAheadBehindProbe,
            name,
            location,
            &rev_list,
            &counted,
        ));
    }
    Ok((0, 0))
}

/// The counts of the workspace root `root`, against the upstream of its branch.
///
/// Every count is `None` when the root is no repository, for which git is not started, when its `HEAD` is
/// detached, and when a git call ends in a way that is no answer; the calls stop at the first of these. No
/// such call is a failure: only a git that cannot be started, or one that wrote what does not read as a
/// count, is.
///
/// Otherwise the dirty count is the number of distinct paths that are staged or changed plus the number of
/// untracked files, with no path staged while `HEAD` has no commit, and the commits ahead and behind are
/// counted against the upstream the configuration of the branch names. A branch with no upstream is neither
/// ahead nor behind.
pub(super) fn workspace(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    root: &Path,
) -> Result<Counts, InternalError> {
    if !is_repository(files, root) {
        return Ok(Counts::UNCOUNTED);
    }
    Ok(workspace_counts(programs, root)?.unwrap_or(Counts::UNCOUNTED))
}

/// The counts of the repository at `root`, or `None` at the first call that gives none.
fn workspace_counts(
    programs: &dyn RunPrograms,
    root: &Path,
) -> Result<Option<Counts>, InternalError> {
    let named = git(
        programs,
        root,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    if named.exit != Exit::Code(0) {
        return Ok(None);
    }
    let branch = without_final_newline(&named.stdout);

    let Ok(dirty) = count_dirty(programs, root)? else {
        return Ok(None);
    };

    let mut upstream = Vec::new();
    for key in ["remote", "merge"] {
        let mut name = OsString::from("branch.");
        name.push(OsStr::from_bytes(branch));
        name.push(".");
        name.push(key);
        let finished = git(
            programs,
            root,
            &[OsStr::new("config"), OsStr::new("--get"), &name],
        )?;
        match finished.exit {
            Exit::Code(0) => upstream.push(finished.stdout),
            Exit::Code(1) => {
                return Ok(Some(Counts {
                    ahead: Some(0),
                    behind: Some(0),
                    dirty: Some(dirty),
                }));
            }
            _ => return Ok(None),
        }
    }
    let [remote, merge] = upstream.as_slice() else {
        return Ok(None);
    };
    let merge = without_final_newline(merge);
    let mut operand = without_final_newline(remote).to_vec();
    operand.push(b'/');
    operand.extend_from_slice(merge.strip_prefix(b"refs/heads/").unwrap_or(merge));

    let mut counted = Vec::new();
    for range in [
        [&operand[..], b"..HEAD"].concat(),
        [b"HEAD..", &operand[..]].concat(),
    ] {
        let args = [
            OsStr::new("rev-list"),
            OsStr::new("--count"),
            OsStr::from_bytes(&range),
        ];
        let finished = git(programs, root, &args)?;
        if finished.exit != Exit::Code(0) {
            return Ok(None);
        }
        let count = std::str::from_utf8(&finished.stdout)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .ok_or_else(|| UnreadOutput::failure("rev-list", &finished.stdout))?;
        counted.push(count);
    }
    let [ahead, behind] = counted.as_slice() else {
        return Ok(None);
    };

    Ok(Some(Counts {
        ahead: Some(*ahead),
        behind: Some(*behind),
        dirty: Some(dirty),
    }))
}

/// A call of the dirty count that ended in a way that is no answer.
struct Unanswered {
    args: &'static [&'static str],
    finished: Finished,
}

/// The number of distinct paths that are staged or changed in the checkout at `root`, plus the number of
/// untracked files, with no path staged while `HEAD` has no commit. The calls stop at the first that gives no
/// answer.
fn count_dirty(
    programs: &dyn RunPrograms,
    root: &Path,
) -> Result<Result<u64, Unanswered>, InternalError> {
    const HEAD: &[&str] = &["rev-parse", "--verify", "--quiet", "HEAD"];
    const STAGED: &[&str] = &["diff", "--cached", "--name-only", "-z", "-M", "HEAD"];
    const CHANGED: &[&str] = &["status", "--porcelain=v2", "--untracked-files=normal", "-z"];
    const UNTRACKED: &[&str] = &["ls-files", "--others", "--exclude-standard", "-z"];

    let finished = git(programs, root, HEAD)?;
    let has_commit = match finished.exit {
        Exit::Code(0) => true,
        Exit::Code(1) => false,
        _ => {
            return Ok(Err(Unanswered {
                args: HEAD,
                finished,
            }));
        }
    };

    let mut changed = BTreeSet::new();
    let mut untracked = 0;
    let staged = has_commit.then_some(STAGED);
    for args in staged.into_iter().chain([CHANGED, UNTRACKED]) {
        let finished = git(programs, root, args)?;
        if finished.exit != Exit::Code(0) {
            return Ok(Err(Unanswered { args, finished }));
        }
        if args == UNTRACKED {
            untracked = paths(&finished.stdout).count();
        } else if args == CHANGED {
            let mut records = finished.stdout.split(|byte| *byte == 0);
            while let Some(record) = records.next().filter(|record| !record.is_empty()) {
                let (tree, path) = match record[0] {
                    b'1' => (
                        changed_sides(record).map(|(_, tree)| tree),
                        field(record, 8),
                    ),
                    b'2' => {
                        records.next();
                        (
                            changed_sides(record).map(|(_, tree)| tree),
                            field(record, 9),
                        )
                    }
                    b'u' => (Some(true), field(record, 10)),
                    _ => continue,
                };
                if tree == Some(true)
                    && let Some(path) = path
                {
                    changed.insert(path.to_vec());
                }
            }
        } else {
            changed.extend(paths(&finished.stdout).map(<[u8]>::to_vec));
        }
    }
    let dirty = u64::try_from(changed.len() + untracked).map_err(InternalError::unexpected)?;
    Ok(Ok(dirty))
}

/// The dirty count of the checkout at `location` of the repository `name`, counted as that of the workspace
/// root is. A call that gives no answer is a failure of the status probe.
pub(crate) fn dirty(
    programs: &dyn RunPrograms,
    location: &Path,
    name: &str,
) -> Result<u64, Failure> {
    count_dirty(programs, location)?.map_err(|unanswered| {
        failed(
            GitOperation::StatusProbe,
            name,
            location,
            unanswered.args,
            &unanswered.finished,
        )
    })
}

/// `output` less the one newline git ends a value with.
fn without_final_newline(output: &[u8]) -> &[u8] {
    output.strip_suffix(b"\n").unwrap_or(output)
}

/// The paths of an output that ends each with a NUL.
fn paths(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
}

/// Runs a read-only git probe without optional index refreshes. A git that cannot start is an internal failure.
fn git<A: AsRef<OsStr>>(
    programs: &dyn RunPrograms,
    cwd: &Path,
    args: &[A],
) -> Result<Finished, InternalError> {
    let args: Vec<&OsStr> = args.iter().map(AsRef::as_ref).collect();
    programs
        .run(&Call {
            program: Program::Git,
            stdin: crate::programs::Stdin::Null,
            remove: &[],
            args: &args,
            cwd,
            timeout: None,
            env: &[(OsStr::new("GIT_OPTIONAL_LOCKS"), OsStr::new("0"))],
            group: Group::Inherit,
            interrupts: None,
        })
        .map_err(InternalError::unexpected)
}

/// The repo error of the git call `args` in `cwd` that ended as `finished`, made for `operation` on the
/// repository `name`.
fn failed(
    operation: GitOperation,
    name: &str,
    cwd: &Path,
    args: &[&str],
    finished: &Finished,
) -> Failure {
    let stderr = String::from_utf8_lossy(&finished.stderr);
    let stderr = stderr.trim();
    Failure::Repo(Box::new(RepoError {
        message: RepoMessage::GitFailure {
            operation,
            repo: name.to_owned(),
        },
        program: Some(Program::Git.name().to_owned()),
        subcommand: args.first().map(|subcommand| (*subcommand).to_owned()),
        args: args.iter().skip(1).map(|arg| (*arg).to_owned()).collect(),
        cwd: Some(cwd.to_path_buf()),
        exit: Some(finished.exit.number()),
        stderr: (!stderr.is_empty()).then(|| stderr.to_owned()),
    }))
}

/// What `git status --porcelain=v2 --branch -z` wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    /// The branch `HEAD` is on; `None` when it is detached, or no header names one.
    pub branch: Option<String>,
    /// Whether `HEAD` is a branch with no commit yet.
    pub unborn: bool,
    /// The upstream the branch is configured to track, fetched or not.
    pub upstream: Option<String>,
    /// The branch, upstream, and head object id exactly as git wrote them, for an identity that is never lossy.
    pub raw: RawHead,
    /// The commits ahead of and behind the upstream, in that order: `None` when git did not count them, for
    /// no upstream or one whose ref is not present.
    pub tracking: Option<(u64, u64)>,
    /// The entries that differ in the index, the unmerged ones among them.
    pub staged: u64,
    /// The entries that differ in the working tree, the unmerged ones among them.
    pub unstaged: u64,
    /// The untracked files.
    pub untracked: u64,
    /// The distinct paths of the staged and unstaged entries, plus the untracked files.
    pub dirty: u64,
    /// The paths of the staged entries in output order, then those of the unstaged ones not already listed, then
    /// the untracked files; a renamed or copied entry by its new path; each lossy UTF-8.
    pub paths: Vec<String>,
}

/// The identity headers of a status as the bytes git wrote: `None` for a detached branch, an unset upstream, and a
/// head with no commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RawHead {
    pub branch: Option<Vec<u8>>,
    pub upstream: Option<Vec<u8>>,
    pub oid: Option<Vec<u8>>,
}

/// What `output` holds, or `None` when a record of it does not read. A renamed or copied entry counts by its
/// new path, and ignored files count nothing.
fn read_status(output: &[u8]) -> Option<Status> {
    let mut records = output
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty());
    let mut status = Status::default();
    let mut changed: BTreeSet<&[u8]> = BTreeSet::new();
    let mut staged_paths: Vec<String> = Vec::new();
    let mut unstaged_paths: Vec<String> = Vec::new();
    let mut untracked_paths: Vec<String> = Vec::new();
    while let Some(record) = records.next() {
        let (index, tree, path) = match record[0] {
            b'#' => {
                read_header(record, &mut status)?;
                continue;
            }
            b'?' => {
                status.untracked += 1;
                if let Some(path) = field(record, 1) {
                    untracked_paths.push(String::from_utf8_lossy(path).into_owned());
                }
                continue;
            }
            b'1' => {
                let (index, tree) = changed_sides(record)?;
                (index, tree, field(record, 8))
            }
            b'2' => {
                // The path the entry was renamed or copied from is a record of its own.
                records.next()?;
                let (index, tree) = changed_sides(record)?;
                (index, tree, field(record, 9))
            }
            b'u' => (true, true, field(record, 10)),
            _ => continue,
        };
        status.staged += u64::from(index);
        status.unstaged += u64::from(tree);
        if index || tree {
            let path = path?;
            changed.insert(path);
            let listed = String::from_utf8_lossy(path).into_owned();
            if index {
                staged_paths.push(listed);
            } else {
                unstaged_paths.push(listed);
            }
        }
    }
    status.paths = staged_paths;
    status.paths.append(&mut unstaged_paths);
    status.paths.append(&mut untracked_paths);
    status.dirty = u64::try_from(changed.len())
        .ok()?
        .checked_add(status.untracked)?;
    Some(status)
}

/// Reads the header `record`, `# <key> <value>`, into `status`. A header of another key is skipped.
fn read_header(record: &[u8], status: &mut Status) -> Option<()> {
    let mut parts = record.splitn(3, |byte| *byte == b' ').skip(1);
    let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
        return Some(());
    };
    let text = || String::from_utf8_lossy(value).into_owned();
    match key {
        b"branch.oid" => {
            status.unborn = value == b"(initial)";
            status.raw.oid = (!status.unborn).then(|| value.to_vec());
        }
        b"branch.head" => {
            status.branch = (value != b"(detached)").then(text);
            status.raw.branch = (value != b"(detached)").then(|| value.to_vec());
        }
        b"branch.upstream" => {
            status.upstream = Some(text());
            status.raw.upstream = Some(value.to_vec());
        }
        b"branch.ab" => {
            let (ahead, behind) = std::str::from_utf8(value).ok()?.split_once(' ')?;
            let ahead = ahead.strip_prefix('+')?.parse().ok()?;
            let behind = behind.strip_prefix('-')?.parse().ok()?;
            status.tracking = Some((ahead, behind));
        }
        _ => {}
    }
    Some(())
}

/// Field `index` of a record whose fields are separated by one space, the last of them the rest of the
/// record: a path, which may hold spaces.
fn field(record: &[u8], index: usize) -> Option<&[u8]> {
    record.splitn(index + 1, |byte| *byte == b' ').nth(index)
}

/// Whether the entry of `record` differs in the index, and whether it does in the working tree: its second
/// field holds a state for each, and `.` is the state of no change.
fn changed_sides(record: &[u8]) -> Option<(bool, bool)> {
    match record.split(|byte| *byte == b' ').nth(1)? {
        [index, tree] => Some((*index != b'.', *tree != b'.')),
        _ => None,
    }
}

/// The two counts `git rev-list --left-right --count <main>...HEAD` wrote: the commits behind, then the
/// commits ahead. `None` when the output is not two numbers.
fn behind_and_ahead(output: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(output).ok()?;
    let mut counts = text.split_whitespace().map(str::parse::<u64>);
    match (counts.next(), counts.next(), counts.next()) {
        (Some(Ok(behind)), Some(Ok(ahead)), None) => Some((behind, ahead)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;

    /// The dirty count of the status `output` reads as.
    fn dirty(output: &[u8]) -> Option<u64> {
        read_status(output).map(|status| status.dirty)
    }

    fn repository(files: &MemoryFiles) -> bool {
        is_repository(files, Path::new("/ws/alpha/api"))
    }

    /// A git directory at `directory`, with `HEAD` a file.
    fn git_directory(files: MemoryFiles, directory: &str) -> MemoryFiles {
        files
            .dir(&format!("{directory}/objects"))
            .dir(&format!("{directory}/refs"))
            .with(&format!("{directory}/HEAD"), b"ref: refs/heads/main\n")
    }

    #[test]
    fn a_location_that_is_a_git_directory_is_a_repository() {
        assert!(repository(&git_directory(
            MemoryFiles::default(),
            "/ws/alpha/api"
        )));
    }

    #[test]
    fn a_location_whose_dot_git_is_a_git_directory_is_a_repository() {
        assert!(repository(&git_directory(
            MemoryFiles::default(),
            "/ws/alpha/api/.git"
        )));
    }

    #[test]
    fn a_git_directory_needs_objects_refs_and_head() {
        let without_objects = MemoryFiles::default()
            .dir("/ws/alpha/api/.git/refs")
            .with("/ws/alpha/api/.git/HEAD", b"");
        let without_refs = MemoryFiles::default()
            .dir("/ws/alpha/api/.git/objects")
            .with("/ws/alpha/api/.git/HEAD", b"");
        let without_head = MemoryFiles::default()
            .dir("/ws/alpha/api/.git/objects")
            .dir("/ws/alpha/api/.git/refs");
        let objects_a_file = MemoryFiles::default()
            .with("/ws/alpha/api/.git/objects", b"")
            .dir("/ws/alpha/api/.git/refs")
            .with("/ws/alpha/api/.git/HEAD", b"");

        for (files, case) in [
            (without_objects, "no objects"),
            (without_refs, "no refs"),
            (without_head, "no HEAD"),
            (objects_a_file, "objects a file"),
        ] {
            assert!(!repository(&files), "{case}");
        }
    }

    #[test]
    fn a_head_link_counts_when_its_target_starts_with_refs_or_is_a_file() {
        let head = |target: &str| {
            MemoryFiles::default()
                .dir("/ws/alpha/api/.git/objects")
                .dir("/ws/alpha/api/.git/refs")
                .with("/ws/elsewhere/HEAD", b"ref: refs/heads/main\n")
                .link("/ws/alpha/api/.git/HEAD", target)
        };

        assert!(repository(&head("refs/heads/main")), "a target under refs");
        assert!(!repository(&head("heads/main")), "a target that is gone");
        assert!(
            repository(&head("/ws/elsewhere/HEAD")),
            "a target that is a file"
        );
    }

    #[test]
    fn a_gitdir_file_that_names_a_git_directory_is_a_repository() {
        let relative = git_directory(MemoryFiles::default(), "/ws/projects/api/.git")
            .with("/ws/alpha/api/.git", b"gitdir: ../../projects/api/.git\n");
        let absolute = git_directory(MemoryFiles::default(), "/ws/projects/api/.git")
            .with("/ws/alpha/api/.git", b"gitdir: /ws/projects/api/.git\n");

        assert!(repository(&relative), "a path from the location");
        assert!(repository(&absolute), "an absolute path");
    }

    #[test]
    fn a_gitdir_file_that_names_another_gitdir_file_is_followed() {
        let files = git_directory(MemoryFiles::default(), "/ws/real")
            .with("/ws/alpha/api/.git", b"gitdir: ../hop\n")
            .with("/ws/alpha/hop", b"gitdir: ../real\n");

        assert!(leads_to_a_git_directory(
            &files,
            Path::new("/ws/alpha/api/.git"),
            GITDIR_FILES_READ
        ));
        assert!(
            !leads_to_a_git_directory(&files, Path::new("/ws/alpha/api/.git"), 1),
            "the second file is not read"
        );
        assert!(repository(&files));
    }

    #[test]
    fn gitdir_files_that_name_each_other_lead_to_no_git_directory() {
        let files = MemoryFiles::default()
            .with("/ws/alpha/api/.git", b"gitdir: other\n")
            .with("/ws/alpha/api/other", b"gitdir: .git\n");

        assert!(!leads_to_a_git_directory(
            &files,
            Path::new("/ws/alpha/api/.git"),
            GITDIR_FILES_READ
        ));
    }

    #[test]
    fn a_file_of_pairs_with_a_gitdir_key_is_a_repository_whatever_it_names() {
        let nothing = MemoryFiles::default().with("/ws/alpha/api/.git", b"gitdir: /nowhere\n");
        let among_others = MemoryFiles::default().with(
            "/ws/alpha/api/.git",
            b"worktree: /ws/alpha/api\n  gitdir: /nowhere  \n",
        );

        assert!(repository(&nothing));
        assert!(repository(&among_others));
    }

    #[test]
    fn a_location_without_a_dot_git_entry_is_none() {
        let files = MemoryFiles::default().with("/ws/alpha/api/README.md", b"");

        assert!(!repository(&files));
        assert!(!repository(&MemoryFiles::default()), "no location at all");
    }

    #[test]
    fn an_empty_dot_git_directory_is_none() {
        assert!(!repository(
            &MemoryFiles::default().dir("/ws/alpha/api/.git")
        ));
    }

    #[test]
    fn a_dot_git_file_of_another_form_is_none() {
        for (content, case) in [
            (&b""[..], "empty"),
            (b"worktree: /ws/alpha/api\n", "no gitdir line"),
            (b"gitdir: /nowhere\nnot a pair\n", "a line that is no pair"),
            (b"gitdir: /nowhere\n\n", "a blank line"),
            (b"gitdir: a: b\n", "a line of three parts"),
            (b"gitdir:/nowhere\n", "no space after the key"),
            (b"gitdir: \xff\n", "not UTF-8"),
        ] {
            let files = MemoryFiles::default().with("/ws/alpha/api/.git", content);

            assert!(!repository(&files), "{case}");
        }
    }

    #[test]
    fn the_dirty_count_is_the_distinct_changed_paths_plus_the_untracked_files() {
        let output = [
            &b"# branch.oid 1234"[..],
            b"# branch.head main",
            b"1 M. N... 100644 100644 100644 aaaa bbbb staged.txt",
            b"1 .M N... 100644 100644 100644 aaaa aaaa un staged.txt",
            b"1 MM N... 100644 100644 100644 aaaa bbbb both.txt",
            b"2 R. N... 100644 100644 100644 aaaa aaaa R100 new name.txt",
            b"old name.txt",
            b"u UU N... 100644 100644 100644 100644 aaaa bbbb cccc conflict.txt",
            b"? untracked.txt",
            b"? dir/one",
            b"? dir/two",
            b"! ignored.log",
        ]
        .join(&0u8);

        assert_eq!(dirty(&output), Some(8));
        assert_eq!(dirty(b""), Some(0));
        assert_eq!(dirty(b"# branch.head main\0"), Some(0));
    }

    #[test]
    fn staged_and_unstaged_count_by_the_state_of_each_and_an_unmerged_entry_in_both() {
        let output = [
            &b"1 M. N... 100644 100644 100644 aaaa bbbb staged.txt"[..],
            b"1 .M N... 100644 100644 100644 aaaa aaaa unstaged.txt",
            b"1 MM N... 100644 100644 100644 aaaa bbbb both.txt",
            b"2 R. N... 100644 100644 100644 aaaa aaaa R100 new.txt",
            b"1 old name.txt",
            b"u UU N... 100644 100644 100644 100644 aaaa bbbb cccc conflict.txt",
            b"? untracked.txt",
        ]
        .join(&0u8);

        let status = read_status(&output).expect("a status");

        assert_eq!(
            (
                status.staged,
                status.unstaged,
                status.untracked,
                status.dirty
            ),
            (4, 3, 1, 6)
        );
    }

    #[test]
    fn the_headers_give_the_branch_its_upstream_and_the_tracking_counts() {
        let output = [
            &b"# branch.oid 1234"[..],
            b"# branch.head topic/one",
            b"# branch.upstream origin/topic/one",
            b"# branch.ab +2 -3",
            b"# stash 1",
        ]
        .join(&0u8);

        assert_eq!(
            read_status(&output),
            Some(Status {
                branch: Some("topic/one".to_owned()),
                upstream: Some("origin/topic/one".to_owned()),
                raw: RawHead {
                    branch: Some(b"topic/one".to_vec()),
                    upstream: Some(b"origin/topic/one".to_vec()),
                    oid: Some(b"1234".to_vec()),
                },
                tracking: Some((2, 3)),
                ..Status::default()
            })
        );
        assert_eq!(
            read_status(b"# branch.oid (initial)\0# branch.head (detached)\0"),
            Some(Status {
                unborn: true,
                ..Status::default()
            })
        );
    }

    #[test]
    fn a_detached_head_has_no_branch_and_keeps_its_object_id() {
        let status =
            read_status(b"# branch.oid abc123\0# branch.head (detached)\0").expect("a status");

        assert_eq!(
            status.raw,
            RawHead {
                oid: Some(b"abc123".to_vec()),
                ..RawHead::default()
            }
        );
        assert!(!status.unborn);
    }

    #[test]
    fn a_header_that_is_not_utf8_is_kept_as_written() {
        let status = read_status(b"# branch.oid abc\0# branch.head caf\xe9\0").expect("a status");

        assert_eq!(status.raw.branch.as_deref(), Some(&b"caf\xe9"[..]));
        assert_eq!(status.branch.as_deref(), Some("caf\u{fffd}"));
    }

    #[test]
    fn the_paths_are_the_staged_then_the_unstaged_then_the_untracked_with_a_rename_by_its_new_path()
    {
        let output = b"# branch.head topic\0\
            1 .M N... 100644 100644 100644 a b unstaged.rs\0\
            1 M. N... 100644 100644 100644 a b staged one.rs\0\
            2 R. N... 100644 100644 100644 a b R100 new name.rs\0old name.rs\0\
            u UU N... 100644 100644 100644 100644 a b c merged.rs\0\
            1 MM N... 100644 100644 100644 a b both.rs\0\
            ? untracked.rs\0\
            ! ignored.rs\0";
        let status = read_status(output).expect("a status");

        assert_eq!(
            status.paths,
            [
                "staged one.rs",
                "new name.rs",
                "merged.rs",
                "both.rs",
                "unstaged.rs",
                "untracked.rs"
            ]
        );
        assert_eq!(
            (status.staged, status.unstaged, status.untracked),
            (4, 3, 1)
        );
        assert_eq!(status.dirty, 6);
    }

    #[test]
    fn a_tracking_header_that_does_not_read_gives_no_status() {
        for record in [
            &b"# branch.ab +1"[..],
            b"# branch.ab 1 -2",
            b"# branch.ab +1 2",
            b"# branch.ab +x -2",
        ] {
            assert_eq!(
                read_status(record),
                None,
                "{}",
                String::from_utf8_lossy(record)
            );
        }
    }

    #[test]
    fn an_entry_without_a_change_counts_nothing_and_a_path_is_counted_once() {
        let output = [
            &b"1 .. N... 100644 100644 100644 aaaa aaaa same.txt"[..],
            b"1 M. N... 100644 100644 100644 aaaa bbbb twice.txt",
            b"u UU N... 100644 100644 100644 100644 aaaa bbbb cccc twice.txt",
        ]
        .join(&0u8);

        assert_eq!(dirty(&output), Some(1));
    }

    #[test]
    fn a_status_record_that_does_not_read_gives_no_count() {
        for record in [
            &b"1 M."[..],
            b"1 M N... 100644 100644 100644 aaaa bbbb short-state.txt",
            b"2 R. N... 100644 100644 100644 aaaa aaaa R100 new.txt",
            b"u UU N... 100644",
        ] {
            assert_eq!(dirty(record), None, "{}", String::from_utf8_lossy(record));
        }
    }

    #[test]
    fn the_counts_of_rev_list_are_behind_and_then_ahead() {
        assert_eq!(behind_and_ahead(b"3\t5\n"), Some((3, 5)));
        assert_eq!(behind_and_ahead(b"0\t0\n"), Some((0, 0)));
        for output in [
            &b""[..],
            b"3\n",
            b"3\tx\n",
            b"1\t2\t3\n",
            b"-1\t2\n",
            b"\xff",
        ] {
            assert_eq!(behind_and_ahead(output), None, "{output:?}");
        }
    }
}
