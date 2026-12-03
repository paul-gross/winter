//! Skill projection: the reads every pass starts with (where an extension's source skills are, and which they
//! are), the two install strategies, the pass of one extension, and retraction.
//!
//! A Link harness gets one relative symbolic link per skill, replaced through a staging link renamed over the
//! destination. A Copy harness gets each skill copied whole to a staging name, its `SKILL.md` given the
//! transform, and moved into place by one `rename_new` or one `exchange`, with the fallbacks of a filesystem
//! that takes no rename flag. Each prune removes the entries the prefix owns that the pass did not install.
//! Retraction is an install with no source, over every harness.

use std::collections::HashSet;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::config_model::{AdoptExtensions, Vendor};
use crate::extensions::{Extension, ExtensionManifest};
use crate::files::{ReadFiles, WriteFiles};
use crate::harness::skill_copy::{self, TreeHashError};
use crate::harness::skill_guard::{GuardError, name_offenders};
use crate::harness::{self, HARNESSES, Install, PassOutcome, RetractOutcome};
use crate::init_events::{Action, Emit, InitEvent};
use crate::termination::{ConfigValue, Termination, ValueType};

/// One skill of a source skills directory and the name it is installed under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSkill {
    pub dir: PathBuf,
    pub installed: String,
}

/// The skills of `root`, sorted by entry name: each entry that is a directory, links followed, holding a file
/// `SKILL.md`, as its entry name and directory.
pub(crate) fn skill_entries(
    files: &dyn ReadFiles,
    root: &Path,
) -> io::Result<Vec<(String, PathBuf)>> {
    let mut entries = files.entries(root)?;
    entries.sort();
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let dir = root.join(&entry);
            (files.is_dir(&dir) && files.is_file(&dir.join("SKILL.md")))
                .then(|| (entry.to_string_lossy().into_owned(), dir))
        })
        .collect())
}

/// The skills of `root`, sorted by entry name. A skill is installed as `prefix` when its entry is named
/// `prefix`, else as `<prefix>-<entry>`.
pub(crate) fn source_skills(
    files: &dyn ReadFiles,
    root: &Path,
    prefix: &str,
) -> io::Result<Vec<SourceSkill>> {
    Ok(skill_entries(files, root)?
        .into_iter()
        .map(|(name, dir)| {
            let installed = if name == prefix {
                prefix.to_owned()
            } else {
                format!("{prefix}-{name}")
            };
            SourceSkill { dir, installed }
        })
        .collect())
}

/// The source skills directory of an extension: the first candidate that is a directory under `source`, links
/// followed. The candidate is `declared` as written, else `skills` and then `.claude/skills`. A `declared` that
/// is not a string is the type found, and no candidate is tried.
pub(crate) fn skills_root(
    files: &dyn ReadFiles,
    source: &Path,
    declared: Option<&Result<String, ConfigValue>>,
) -> Result<Option<PathBuf>, ValueType> {
    let candidates: Vec<&str> = match declared {
        Some(Ok(own)) => vec![own.as_str()],
        Some(Err(value)) => return Err(value.found),
        None => vec!["skills", ".claude/skills"],
    };
    Ok(candidates
        .into_iter()
        .map(|candidate| source.join(candidate))
        .find(|path| files.is_dir(path)))
}

/// Why a skill link or copy could not be installed or pruned.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    /// The destination of a skill link holds a directory or a file.
    #[error("cannot create skill symlink {name}: path exists and is not a symlink")]
    NotASymlink { name: String },
    /// The destination of a skill copy is a link, or an entry that is no directory.
    #[error("cannot copy skill {name}: path exists and is not a directory")]
    NotACopy { name: String },
    /// An owned entry of a Copy harness's directory is a link to a directory, which the prune does not remove.
    #[error("cannot remove skill copy {name}: it is a symlink")]
    CopyIsLink { name: String },
    /// A tree could not be hashed.
    #[error("{0}")]
    Hash(#[from] TreeHashError),
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// Whose skills a pass installs, and where.
pub struct SkillTarget<'a> {
    /// The workspace root, which holds the harness skill directory.
    pub root: &'a Path,
    /// The prefix of the extension, which owns the names that start with it.
    pub prefix: &'a str,
    /// The repo of each event.
    pub owner: &'a str,
}

/// How often a staging name is drawn again when it exists.
const STAGING_DRAWS: usize = 16;

/// Installs each of `src` into the skill directory of the harness `v`, by link or by copy as the harness takes
/// them, and removes the entries of the prefix that this pass did not install. With no `src` nothing is
/// installed, and the directory is not created.
///
/// A failure is the inner error; the `Termination` of `emit` is the outer one.
pub fn install(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    v: Vendor,
    src: Option<&[SourceSkill]>,
    at: &SkillTarget<'_>,
    mut emit: Option<&mut Emit<'_>>,
) -> Result<Result<(), InstallError>, Termination> {
    let copy = harness::install(v) == Install::Copy;
    let dir = at.root.join(harness::skills_dir(v));
    let mut event = |action: Action, path: &Path| -> Result<(), Termination> {
        match emit.as_deref_mut() {
            Some(emit) => emit(InitEvent::RepoAction {
                repo: at.owner.to_owned(),
                location: path.display().to_string(),
                action,
                detail: String::new(),
            }),
            None => Ok(()),
        }
    };
    let mut kept = HashSet::new();
    if let Some(src) = src {
        if let Err(error) = writer.create_dir_all(&dir) {
            return Ok(Err(error.into()));
        }
        for skill in src {
            let destination = dir.join(&skill.installed);
            let done = if copy {
                copy_skill(files, writer, &dir, &destination, skill, at.prefix)
            } else {
                let target = relative(&dir, &skill.dir);
                link(files, writer, &dir, &destination, &target, at.prefix)
            };
            match done {
                Ok(Some(action)) => event(action, &destination)?,
                Ok(None) => {}
                Err(error) => return Ok(Err(error)),
            }
            kept.insert(skill.installed.clone());
        }
    }
    let pruned = if copy {
        prune_copies(files, writer, &dir, at.prefix, &kept)
    } else {
        prune(files, writer, &dir, at.prefix, &kept)
    };
    let removed = match pruned {
        Ok(removed) => removed,
        Err((removed, error)) => {
            for path in &removed {
                event(Action::SkillRemoved, path)?;
            }
            return Ok(Err(error));
        }
    };
    for path in &removed {
        event(Action::SkillRemoved, path)?;
    }
    Ok(Ok(()))
}

/// What one link needs: nothing when it already holds `target`, a staged replacement when it holds other text
/// or text that cannot be read, `symlink` when nothing is there, and the refusal for anything else.
fn link(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    dir: &Path,
    destination: &Path,
    target: &Path,
    prefix: &str,
) -> Result<Option<Action>, InstallError> {
    match files.read_link(destination) {
        Ok(Some(text)) if text == target => Ok(None),
        Ok(Some(_)) | Err(_) => {
            replace(writer, dir, destination, target, prefix)?;
            Ok(Some(Action::SkillUpdated))
        }
        Ok(None) if files.missing(destination) => {
            writer.symlink(target, destination)?;
            Ok(Some(Action::SkillCreated))
        }
        Ok(None) => Err(InstallError::NotASymlink {
            name: destination
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }),
    }
}

/// Makes the link at a staging name beside `destination` and renames it over `destination`. The staging
/// entry does not outlive a failure.
fn replace(
    writer: &dyn WriteFiles,
    dir: &Path,
    destination: &Path,
    target: &Path,
    prefix: &str,
) -> io::Result<()> {
    let mut draws = 0;
    let staging = loop {
        let staging = dir.join(format!(
            "{prefix}-.winter-staging-{:016x}",
            fastrand::u64(..)
        ));
        draws += 1;
        match writer.symlink(target, &staging) {
            Ok(()) => break staging,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && draws < STAGING_DRAWS => {
            }
            Err(error) => return Err(error),
        }
    };
    writer.rename(&staging, destination).inspect_err(|_| {
        let _ = writer.remove(&staging);
    })
}

/// Removes the symbolic links of `dir`, sorted by name, that `prefix` owns and `kept` does not name, and says
/// which. A failure carries those removed before it.
fn prune(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    dir: &Path,
    prefix: &str,
    kept: &HashSet<String>,
) -> Result<Vec<PathBuf>, (Vec<PathBuf>, InstallError)> {
    let mut removed = Vec::new();
    if files.missing(dir) {
        return Ok(removed);
    }
    let mut names = files.entries(dir).map_err(|e| (Vec::new(), e.into()))?;
    names.sort();
    for name in names {
        let text = name.to_string_lossy();
        if !harness::owned(&text, prefix) || kept.contains(text.as_ref()) {
            continue;
        }
        let path = dir.join(&name);
        match files.read_link(&path) {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(error) => return Err((removed, error.into())),
        }
        match writer.remove(&path) {
            Ok(()) => removed.push(path),
            Err(error) => return Err((removed, error.into())),
        }
    }
    Ok(removed)
}

/// Whether `error` says the filesystem takes no rename flag: `EINVAL`, or `ENOTSUP`.
fn takes_no_flag(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    )
}

/// A name for a staging entry beside the destinations of `dir`, owned by `prefix`.
fn staging_name(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!(
        "{prefix}-.winter-staging-{:016x}",
        fastrand::u64(..)
    ))
}

/// What one copy needs: nothing when the destination is a directory whose tree equals the source's, the
/// source copied whole beside it and swapped in when it is a real directory that differs, `rename_new` of
/// that copy when nothing is there, and the refusal for a link or an entry that is no directory.
fn copy_skill(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    dir: &Path,
    destination: &Path,
    skill: &SourceSkill,
    prefix: &str,
) -> Result<Option<Action>, InstallError> {
    let name = || {
        destination
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let replaced = if files.is_dir(destination) {
        let wanted = skill_copy::hash(files, &skill.dir, Some(&skill.installed))?;
        if wanted == skill_copy::hash(files, destination, None)? {
            return Ok(None);
        }
        if matches!(files.read_link(destination), Ok(Some(_))) {
            return Err(InstallError::NotACopy { name: name() });
        }
        true
    } else if files.missing(destination) {
        false
    } else {
        return Err(InstallError::NotACopy { name: name() });
    };
    let staging = stage_copy(writer, dir, skill, prefix)?;
    let placed = if replaced {
        swap_in(writer, dir, &staging, destination, prefix)
    } else {
        place_new(writer, &staging, destination)
    };
    if let Err(error) = placed {
        let _ = writer.remove(&staging);
        return Err(error.into());
    }
    Ok(Some(if replaced {
        Action::SkillUpdated
    } else {
        Action::SkillCreated
    }))
}

/// Copies the source of `skill` to a staging name and gives its `SKILL.md` the transform. A name that is
/// taken is another run's and is drawn again; any other failure removes the staging name.
fn stage_copy(
    writer: &dyn WriteFiles,
    dir: &Path,
    skill: &SourceSkill,
    prefix: &str,
) -> Result<PathBuf, InstallError> {
    let mut draws = 0;
    let staging = loop {
        let staging = staging_name(dir, prefix);
        draws += 1;
        match writer.copy_tree(&skill.dir, &staging) {
            Ok(()) => break staging,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && draws < STAGING_DRAWS => {
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(error.into()),
            Err(error) => {
                let _ = writer.remove(&staging);
                return Err(error.into());
            }
        }
    };
    let file = staging.join("SKILL.md");
    let mut not_utf8 = false;
    let written = writer.update(&file, &mut |bytes| {
        let Ok(text) = std::str::from_utf8(bytes?) else {
            not_utf8 = true;
            return None;
        };
        let current = text.replace("\r\n", "\n").replace('\r', "\n");
        let named = skill_copy::transform(&skill.installed, text);
        (named != current).then(|| named.into_bytes())
    });
    let error = match written {
        Ok(_) if !not_utf8 => return Ok(staging),
        Ok(_) => TreeHashError::NotUtf8(skill.dir.join("SKILL.md")).into(),
        Err(error) => error.into(),
    };
    let _ = writer.remove(&staging);
    Err(error)
}

/// Moves the staging tree to a destination where nothing was: `rename_new`, or `rename` where the filesystem
/// takes no flag.
fn place_new(writer: &dyn WriteFiles, staging: &Path, destination: &Path) -> io::Result<()> {
    match writer.rename_new(staging, destination) {
        Err(error) if takes_no_flag(&error) => writer.rename(staging, destination),
        result => result,
    }
}

/// Puts the staging tree where the old one is. The old tree is removed afterwards, and when that fails it
/// stays under a staging name for the prune.
fn swap_in(
    writer: &dyn WriteFiles,
    dir: &Path,
    staging: &Path,
    destination: &Path,
    prefix: &str,
) -> io::Result<()> {
    match writer.exchange(staging, destination) {
        Ok(()) => {
            let _ = writer.remove(staging);
            Ok(())
        }
        Err(error) if takes_no_flag(&error) => {
            let aside = staging_name(dir, prefix);
            writer.rename(destination, &aside)?;
            if let Err(error) = writer.rename(staging, destination) {
                let _ = writer.rename_new(&aside, destination);
                return Err(error);
            }
            let _ = writer.remove(&aside);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Removes the directories of `dir`, links followed, sorted by name, that `prefix` owns and `kept` does not
/// name, and says which. A link to a directory fails the pass. A failure carries those removed before it.
fn prune_copies(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    dir: &Path,
    prefix: &str,
    kept: &HashSet<String>,
) -> Result<Vec<PathBuf>, (Vec<PathBuf>, InstallError)> {
    let mut removed = Vec::new();
    if files.missing(dir) {
        return Ok(removed);
    }
    let mut names = files.entries(dir).map_err(|e| (Vec::new(), e.into()))?;
    names.sort();
    for name in names {
        let text = name.to_string_lossy();
        if !harness::owned(&text, prefix) || kept.contains(text.as_ref()) {
            continue;
        }
        let path = dir.join(&name);
        if !files.is_dir(&path) {
            continue;
        }
        match files.read_link(&path) {
            Ok(None) => {}
            Ok(Some(_)) => {
                let name = text.into_owned();
                return Err((removed, InstallError::CopyIsLink { name }));
            }
            Err(error) => return Err((removed, error.into())),
        }
        match writer.remove(&path) {
            Ok(()) => removed.push(path),
            Err(error) => return Err((removed, error.into())),
        }
    }
    Ok(removed)
}

/// Projects the skills of the extension `e`, whose manifest is `m`, into each harness's skill directory under
/// `root`, under the manifest's prefix and with `e` as the repo of each event.
///
/// The source is the skills directory [`skills_root`] finds; with none, every entry the prefix owns is pruned,
/// so a removed skills directory withdraws its skills. A source whose `SKILL.md` sets `name` is refused under
/// `mode` `winter`, before any harness directory is touched, and warned of under `all`. A failure is one
/// `RepoError` of `e`: `Abandoned` for a `skills_dir` that is not a string or a `SKILL.md` that is not UTF-8,
/// `Failed` otherwise, the later harnesses not visited.
pub(crate) fn project_skills(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    root: &Path,
    mode: AdoptExtensions,
    e: &Extension,
    m: &ExtensionManifest,
    emit: &mut Emit<'_>,
) -> Result<PassOutcome, Termination> {
    let error = |emit: &mut Emit<'_>, text: String, outcome| {
        emit(InitEvent::RepoError {
            repo: e.name.clone(),
            error: text,
        })?;
        Ok(outcome)
    };
    let source = match skills_root(files, &e.source, m.skills_dir.as_ref()) {
        Ok(source) => source,
        Err(found) => {
            return error(
                emit,
                format!("skills_dir must be a string, found {found}"),
                PassOutcome::Abandoned,
            );
        }
    };
    let skills = match &source {
        Some(source) => {
            match name_offenders(files, source) {
                Ok(offenders) if offenders.is_empty() => {}
                Ok(offenders) => {
                    let text = named_skills(&e.name, &offenders);
                    if mode != AdoptExtensions::All {
                        return error(emit, text, PassOutcome::Failed);
                    }
                    emit(InitEvent::RepoAction {
                        repo: e.name.clone(),
                        location: e.source.display().to_string(),
                        action: Action::ExtensionWarning,
                        detail: text,
                    })?;
                }
                Err(GuardError::Io(cause)) => {
                    return error(emit, cause.to_string(), PassOutcome::Failed);
                }
                Err(GuardError::NotUtf8 { path }) => {
                    return error(
                        emit,
                        format!("{} is not UTF-8", path.display()),
                        PassOutcome::Abandoned,
                    );
                }
            }
            match source_skills(files, source, &m.prefix) {
                Ok(skills) => Some(skills),
                Err(cause) => return error(emit, cause.to_string(), PassOutcome::Failed),
            }
        }
        None => None,
    };
    let at = SkillTarget {
        root,
        prefix: &m.prefix,
        owner: &e.name,
    };
    for vendor in HARNESSES {
        if let Err(cause) = install(
            files,
            writer,
            vendor,
            skills.as_deref(),
            &at,
            Some(&mut *emit),
        )? {
            return error(emit, cause.to_string(), PassOutcome::Failed);
        }
    }
    Ok(PassOutcome::Done)
}

/// The refusal, or the warning, of skills whose frontmatter sets `name`.
fn named_skills(extension: &str, offenders: &[String]) -> String {
    format!(
        "extension {extension} has SKILL.md files with frontmatter `name` set, which would override the prefixed \
         directory name and break namespacing. Remove the `name` field so the directory name (set by winter) is \
         authoritative. Offenders: {}",
        offenders.join("; ")
    )
}

/// Removes every skill `prefix` owns from each harness's skill directory under `root`, each removal a
/// `SkillRemoved` of `owner`. `Failed` when a directory cannot be read or an entry removed; the removals
/// before it were reported, and the later harnesses are not visited.
pub fn retract_skills(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    root: &Path,
    owner: &str,
    prefix: &str,
    emit: &mut Emit<'_>,
) -> Result<RetractOutcome, Termination> {
    let at = SkillTarget {
        root,
        prefix,
        owner,
    };
    for vendor in HARNESSES {
        if install(files, writer, vendor, None, &at, Some(&mut *emit))?.is_err() {
            return Ok(RetractOutcome::Failed);
        }
    }
    Ok(RetractOutcome::Done)
}

/// The path from the directory `from` to `to`, both absolute, made of their components alone: nothing is
/// resolved.
fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<Component<'_>> = from.components().collect();
    let to: Vec<Component<'_>> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut path = PathBuf::new();
    for _ in shared..from.len() {
        path.push("..");
    }
    for part in &to[shared..] {
        path.push(part);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;

    fn installed(skills: &[SourceSkill]) -> Vec<&str> {
        skills.iter().map(|s| s.installed.as_str()).collect()
    }

    #[test]
    fn skills_are_the_directories_holding_a_skill_file_sorted_and_named_by_prefix() {
        let files = MemoryFiles::default()
            .with("/r/b/SKILL.md", b"")
            .with("/r/a/SKILL.md", b"")
            .with("/r/kit/SKILL.md", b"")
            .with("/r/c", b"")
            .dir("/r/d")
            .with("/elsewhere/e/SKILL.md", b"")
            .link("/r/e", "../elsewhere/e");
        let skills = source_skills(&files, Path::new("/r"), "kit").expect("listed");
        assert_eq!(installed(&skills), ["kit-a", "kit-b", "kit-e", "kit"]);
        assert_eq!(skills[0].dir, Path::new("/r/a"));
    }

    #[test]
    fn a_root_that_cannot_be_listed_is_the_io_error() {
        let files = MemoryFiles::default().failing_dir("/r", io::ErrorKind::PermissionDenied);
        let error = source_skills(&files, Path::new("/r"), "kit").expect_err("not listed");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    fn declared(value: &str) -> Result<String, ConfigValue> {
        Ok(value.to_owned())
    }

    #[test]
    fn the_skills_directory_wins_over_the_claude_one() {
        let files = MemoryFiles::default()
            .dir("/s/skills")
            .dir("/s/.claude/skills");
        let root = skills_root(&files, Path::new("/s"), None);
        assert_eq!(root, Ok(Some(PathBuf::from("/s/skills"))));
    }

    #[test]
    fn the_claude_skills_directory_is_the_fallback() {
        let files = MemoryFiles::default().dir("/s/.claude/skills");
        let root = skills_root(&files, Path::new("/s"), None);
        assert_eq!(root, Ok(Some(PathBuf::from("/s/.claude/skills"))));
    }

    #[test]
    fn a_declared_directory_that_is_absent_tries_no_default() {
        let files = MemoryFiles::default().dir("/s/skills");
        let own = declared("own");
        assert_eq!(skills_root(&files, Path::new("/s"), Some(&own)), Ok(None));
    }

    #[test]
    fn a_declared_directory_is_used_as_written() {
        let files = MemoryFiles::default().dir("/s/own").dir("/s/skills");
        let own = declared("own");
        assert_eq!(
            skills_root(&files, Path::new("/s"), Some(&own)),
            Ok(Some(PathBuf::from("/s/own")))
        );
    }

    #[test]
    fn a_link_to_a_directory_is_followed() {
        let files = MemoryFiles::default()
            .dir("/s/real")
            .link("/s/skills", "real");
        assert_eq!(
            skills_root(&files, Path::new("/s"), None),
            Ok(Some(PathBuf::from("/s/skills")))
        );
    }

    #[test]
    fn no_directory_is_none() {
        let files = MemoryFiles::default().with("/s/skills", b"a file");
        assert_eq!(skills_root(&files, Path::new("/s"), None), Ok(None));
    }

    #[test]
    fn a_declared_value_that_is_not_a_string_is_its_type() {
        let files = MemoryFiles::default().dir("/s/skills");
        let own = Err(ConfigValue {
            text: "3".to_owned(),
            found: ValueType::Integer,
        });
        assert_eq!(
            skills_root(&files, Path::new("/s"), Some(&own)),
            Err(ValueType::Integer)
        );
    }

    /// A write port that records what it is asked and keeps no tree: the staging entries it holds are those
    /// made and not yet renamed or removed.
    #[derive(Default)]
    struct Recording {
        calls: std::sync::Mutex<Vec<String>>,
        staged: std::sync::Mutex<Vec<PathBuf>>,
        /// The `symlink` calls, counted from the first, that fail `AlreadyExists` at a staging name.
        staging_taken: usize,
        /// The destination at which `symlink` fails `AlreadyExists`.
        taken: Option<PathBuf>,
        rename_fails: bool,
    }

    impl Recording {
        fn log(&self, call: String) -> usize {
            let mut calls = self.calls.lock().unwrap();
            calls.push(call);
            calls.len()
        }
    }

    impl WriteFiles for Recording {
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            Ok(())
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            self.log(format!("remove {}", path.display()));
            self.staged.lock().unwrap().retain(|entry| entry != path);
            Ok(())
        }
        fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
            unimplemented!()
        }
        fn update(&self, _: &Path, _: &mut crate::files::Edit<'_>) -> io::Result<bool> {
            unimplemented!()
        }
        fn symlink(&self, _: &Path, link: &Path) -> io::Result<()> {
            let n = self.log(format!("symlink {}", link.display()));
            let exists = io::Error::from(io::ErrorKind::AlreadyExists);
            if self.taken.as_deref() == Some(link)
                || (self.staging_name(link) && n <= self.staging_taken)
            {
                return Err(exists);
            }
            if self.staging_name(link) {
                self.staged.lock().unwrap().push(link.to_path_buf());
            }
            Ok(())
        }
        fn rename(&self, from: &Path, _: &Path) -> io::Result<()> {
            self.log(format!("rename {}", from.display()));
            if self.rename_fails {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            self.staged.lock().unwrap().retain(|entry| entry != from);
            Ok(())
        }
        fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
            unimplemented!()
        }
        fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
            unimplemented!()
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
            unimplemented!()
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
            unimplemented!()
        }
        fn writable_mode(&self, _: &Path) -> io::Result<u32> {
            unimplemented!()
        }
    }

    impl Recording {
        fn staging_name(&self, link: &Path) -> bool {
            link.to_string_lossy().contains(".winter-staging-")
        }
    }

    fn skill() -> Vec<SourceSkill> {
        vec![SourceSkill {
            dir: PathBuf::from("/ext/skills/a"),
            installed: "kit-a".to_owned(),
        }]
    }

    fn at() -> SkillTarget<'static> {
        SkillTarget {
            root: Path::new("/ws"),
            prefix: "kit",
            owner: "ext",
        }
    }

    fn run(files: &MemoryFiles, writer: &Recording) -> Result<(), InstallError> {
        install(files, writer, Vendor::Claude, Some(&skill()), &at(), None).expect("no termination")
    }

    #[test]
    fn the_target_is_relative_and_lexical() {
        assert_eq!(
            relative(Path::new("/ws/.claude/skills"), Path::new("/ext/skills/a")),
            Path::new("../../../ext/skills/a")
        );
        assert_eq!(
            relative(Path::new("/ws/.claude/skills"), Path::new("/ws/x/a")),
            Path::new("../../x/a")
        );
    }

    #[test]
    fn a_symlink_that_finds_an_entry_there_ends_the_pass_with_that_error() {
        let files = MemoryFiles::default().dir("/ws/.claude/skills");
        let writer = Recording {
            taken: Some(PathBuf::from("/ws/.claude/skills/kit-a")),
            ..Recording::default()
        };
        let Err(InstallError::Io(error)) = run(&files, &writer) else {
            panic!("not the io error");
        };
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_failing_rename_leaves_no_staging_entry() {
        let files = MemoryFiles::default()
            .dir("/ws/.claude/skills")
            .link("/ws/.claude/skills/kit-a", "elsewhere");
        let writer = Recording {
            rename_fails: true,
            ..Recording::default()
        };
        let Err(InstallError::Io(error)) = run(&files, &writer) else {
            panic!("not the io error");
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(*writer.staged.lock().unwrap(), Vec::<PathBuf>::new());
        assert!(
            writer
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("remove "))
        );
    }

    #[test]
    fn a_staging_name_that_exists_is_retried_under_another_suffix() {
        let files = MemoryFiles::default()
            .dir("/ws/.claude/skills")
            .link("/ws/.claude/skills/kit-a", "elsewhere");
        let writer = Recording {
            staging_taken: 2,
            ..Recording::default()
        };
        run(&files, &writer).expect("installed");
        let calls = writer.calls.lock().unwrap().clone();
        let names: Vec<&String> = calls.iter().filter(|c| c.starts_with("symlink ")).collect();
        assert_eq!(names.len(), 3);
        assert!(names.iter().all(|n| n.contains("/kit-.winter-staging-")));
        assert_ne!(names[0], names[1]);
        assert!(calls.last().unwrap().starts_with("rename "));
    }
}

#[cfg(test)]
mod pass_tests {
    use winter_workspace_test_support::TempTree;

    use super::*;
    use crate::extensions::{ExtensionKind, Membership};
    use crate::files::OsFiles;

    fn mkdir(path: &Path) {
        OsFiles.create_dir_all(path).unwrap();
    }

    fn put(path: &Path, bytes: &[u8]) {
        mkdir(path.parent().unwrap());
        OsFiles.update(path, &mut |_| Some(bytes.to_vec())).unwrap();
    }

    fn link(at: &Path) {
        OsFiles.symlink(Path::new("nowhere"), at).unwrap();
    }

    const DIRS: [&str; 3] = [".claude/skills", ".codex/skills", ".opencode/skill"];

    struct Pass {
        _tree: TempTree,
        ws: PathBuf,
        source: PathBuf,
    }

    impl Pass {
        fn new() -> Self {
            let tree = TempTree::new().unwrap();
            let ws = tree.workspace_dir();
            let source = ws.join("standalone/ext");
            mkdir(&source);
            Pass {
                _tree: tree,
                ws,
                source,
            }
        }

        fn skill(&self, relative: &str, text: &[u8]) -> &Self {
            put(&self.source.join(relative).join("SKILL.md"), text);
            self
        }

        fn run(
            &self,
            mode: AdoptExtensions,
            skills_dir: Option<Result<String, ConfigValue>>,
        ) -> (PassOutcome, Vec<InitEvent>) {
            let e = Extension {
                name: "ext".to_owned(),
                kind: ExtensionKind::Standalone,
                membership: Membership::Adopted,
                manifest: true,
                source: self.source.clone(),
                prefix: None,
                load: None,
                entry: None,
                config_dir: self.ws.join(".winter/config/ext"),
            };
            let m = ExtensionManifest {
                prefix: "kit".to_owned(),
                skills_dir,
                agents_dir: None,
                hooks: Vec::new(),
                doctor: None,
                lint: Vec::new(),
                requires: Vec::new(),
                description: None,
                load: None,
                exclude_paths: Vec::new(),
                exclude_space_kinds: Vec::new(),
            };
            let mut events = Vec::new();
            let outcome =
                project_skills(&OsFiles, &OsFiles, &self.ws, mode, &e, &m, &mut |event| {
                    events.push(event);
                    Ok(())
                })
                .unwrap_or_else(|_| panic!("the sink refused"));
            (outcome, events)
        }

        fn listed(&self, dir: &str) -> Vec<String> {
            let Ok(entries) = OsFiles.entries(&self.ws.join(dir)) else {
                return Vec::new();
            };
            let mut names: Vec<String> = entries
                .into_iter()
                .map(|name| name.to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        /// Asserts that each harness's skill directory holds `names` alone.
        fn holds(&self, names: &[&str]) {
            for dir in DIRS {
                assert_eq!(self.listed(dir), names, "{dir}");
            }
        }

        fn holding_owned(&self, name: &str) {
            for dir in &DIRS[..2] {
                mkdir(&self.ws.join(dir));
                link(&self.ws.join(dir).join(name));
            }
            put(&self.ws.join(DIRS[2]).join(name).join("SKILL.md"), b"");
        }
    }

    fn errors(events: &[InitEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                InitEvent::RepoError { repo, error } => {
                    assert_eq!(repo, "ext");
                    Some(error.as_str())
                }
                _ => None,
            })
            .collect()
    }

    fn actions(events: &[InitEvent]) -> Vec<(Action, String)> {
        events
            .iter()
            .filter_map(|event| match event {
                InitEvent::RepoAction {
                    repo,
                    location,
                    action,
                    ..
                } => {
                    assert_eq!(repo, "ext");
                    Some((*action, location.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn own(dir: &str) -> Option<Result<String, ConfigValue>> {
        Some(Ok(dir.to_owned()))
    }

    #[test]
    fn the_skills_directory_wins_over_the_claude_one() {
        let pass = Pass::new();
        pass.skill("skills/a", b"").skill(".claude/skills/b", b"");
        let (outcome, _) = pass.run(AdoptExtensions::Winter, None);
        assert!(matches!(outcome, PassOutcome::Done));
        pass.holds(&["kit-a"]);
    }

    #[test]
    fn the_claude_skills_directory_is_the_fallback() {
        let pass = Pass::new();
        pass.skill(".claude/skills/b", b"");
        let (outcome, _) = pass.run(AdoptExtensions::Winter, None);
        assert!(matches!(outcome, PassOutcome::Done));
        pass.holds(&["kit-b"]);
    }

    #[test]
    fn an_absent_declared_directory_projects_nothing_and_prunes_every_owned_entry() {
        let pass = Pass::new();
        pass.skill("skills/a", b"");
        pass.holding_owned("kit-old");
        let (outcome, events) = pass.run(AdoptExtensions::Winter, own("own"));
        assert!(matches!(outcome, PassOutcome::Done));
        pass.holds(&[]);
        assert_eq!(
            actions(&events),
            DIRS.map(|dir| {
                let path = pass.ws.join(dir).join("kit-old");
                (Action::SkillRemoved, path.display().to_string())
            })
        );
    }

    #[test]
    fn a_skills_dir_that_is_not_a_string_abandons_before_any_harness_directory() {
        let pass = Pass::new();
        pass.skill("skills/a", b"");
        let three = Err(ConfigValue {
            text: "3".to_owned(),
            found: ValueType::Integer,
        });
        let (outcome, events) = pass.run(AdoptExtensions::Winter, Some(three));
        assert!(matches!(outcome, PassOutcome::Abandoned));
        assert_eq!(
            errors(&events),
            ["skills_dir must be a string, found integer"]
        );
        assert_eq!(events.len(), 1);
        for dir in DIRS {
            assert!(!pass.ws.join(dir).exists(), "{dir}");
        }
    }

    #[test]
    fn a_name_set_under_winter_fails_with_nothing_projected_or_pruned() {
        let pass = Pass::new();
        pass.skill("skills/a", b"---\nname: other\n---\n");
        mkdir(&pass.ws.join(".claude/skills"));
        link(&pass.ws.join(".claude/skills/kit-old"));
        let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
        assert!(matches!(outcome, PassOutcome::Failed));
        assert_eq!(events.len(), 1);
        let [error] = errors(&events)[..] else {
            panic!("not one error");
        };
        let offender = pass.source.join("skills/a/SKILL.md");
        assert!(
            error.contains(&format!("{} sets `name: other`", offender.display())),
            "{error}"
        );
        assert_eq!(pass.listed(".claude/skills"), ["kit-old"]);
        assert!(!pass.ws.join(".codex/skills").exists());
        assert!(!pass.ws.join(".opencode/skill").exists());
    }

    #[test]
    fn a_name_set_under_all_warns_and_projects_every_skill() {
        let pass = Pass::new();
        pass.skill("skills/a", b"---\nname: other\n---\n")
            .skill("skills/b", b"");
        let (outcome, events) = pass.run(AdoptExtensions::All, None);
        assert!(matches!(outcome, PassOutcome::Done));
        assert_eq!(errors(&events), Vec::<&str>::new());
        let warnings: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                InitEvent::RepoAction {
                    action: Action::ExtensionWarning,
                    location,
                    detail,
                    ..
                } => Some((location.clone(), detail.clone())),
                _ => None,
            })
            .collect();
        let [(location, detail)] = &warnings[..] else {
            panic!("not one warning: {warnings:?}");
        };
        assert_eq!(location, &pass.source.display().to_string());
        assert!(
            detail.contains("skills/a/SKILL.md sets `name: other`"),
            "{detail}"
        );
        pass.holds(&["kit-a", "kit-b"]);
    }

    #[test]
    fn a_skill_file_that_is_not_utf8_abandons() {
        let pass = Pass::new();
        pass.skill("skills/a", b"---\nname: \xff\n---\n");
        let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
        assert!(matches!(outcome, PassOutcome::Abandoned));
        assert_eq!(errors(&events).len(), 1);
        assert_eq!(events.len(), 1);
        for dir in DIRS {
            assert!(!pass.ws.join(dir).exists(), "{dir}");
        }
    }

    #[test]
    fn a_refused_destination_fails_and_leaves_the_later_harnesses_unvisited() {
        let pass = Pass::new();
        pass.skill("skills/a", b"");
        mkdir(&pass.ws.join(".codex/skills/kit-a"));
        let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
        assert!(matches!(outcome, PassOutcome::Failed));
        assert_eq!(
            errors(&events),
            ["cannot create skill symlink kit-a: path exists and is not a symlink"]
        );
        let link = pass.ws.join(".claude/skills/kit-a");
        assert_eq!(
            OsFiles.read_link(&link).unwrap().unwrap(),
            Path::new("../../standalone/ext/skills/a")
        );
        assert_eq!(
            actions(&events),
            [(Action::SkillCreated, link.display().to_string())]
        );
        assert!(!pass.ws.join(".opencode/skill").exists());
    }

    #[test]
    fn a_clean_run_creates_each_skill_on_each_harness_in_order() {
        let pass = Pass::new();
        pass.skill("skills/a", b"").skill("skills/b", b"");
        let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
        assert!(matches!(outcome, PassOutcome::Done));
        let wanted: Vec<_> = DIRS
            .iter()
            .flat_map(|dir| ["kit-a", "kit-b"].map(|name| pass.ws.join(dir).join(name)))
            .map(|path| (Action::SkillCreated, path.display().to_string()))
            .collect();
        assert_eq!(actions(&events), wanted);
        assert_eq!(events.len(), 6);
    }
}
