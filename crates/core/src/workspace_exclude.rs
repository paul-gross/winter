//! The workspace exclude file: where it is, and the blocks written into it.
//!
//! The file is `info/exclude` under the git directory of the workspace root, so each linked worktree used as a
//! root has its own. A block is one managed block of exclude patterns; the rest of the file is the user's.

use std::io;
use std::path::{Path, PathBuf};

use crate::config_model::AdoptExtensions;
use crate::files::{ReadFiles, WriteFiles};
use crate::git::{self, GitFailure};
use crate::managed_block::{Markers, Position, Shape, blocks, replace_or_insert, shape, strip};
use crate::ports::Ports;
use crate::programs::RunPrograms;
use crate::termination::{InternalError, Termination};
use crate::trace::CommandTracer;

/// The repository a git call made here is reported for.
const REPO: &str = "winter";

/// The block of the local configuration files, written whatever the adoption mode and never stripped.
const CONFIG_BLOCK: &str = "winter-config";
const CONFIG_LINE: &str = ".winter/config/**/*.local.*";

/// An exclude file that cannot be edited as text.
#[derive(Debug, thiserror::Error)]
#[error("the exclude file {} is not UTF-8", .path.display())]
struct ExcludeNotUtf8 {
    path: PathBuf,
}

/// The exclude file of a workspace root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Located {
    /// The root holds no `.git`.
    NotARepository,
    File(PathBuf),
}

/// An extension that gets a block of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Eligible {
    /// The name of its block, which holds no `/`.
    pub name: String,
    /// Its directory, relative to the root.
    pub relative: String,
}

/// The lines of an eligible extension's block after the one of its directory, and whether they were all
/// computed; a `false` marks a failure the callback already reported.
pub type Extra<'a> = dyn FnMut(&Eligible) -> Result<(Vec<String>, bool), Termination> + 'a;

/// What [`finalize`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finalized {
    NotARepository,
    /// No block of an extension changed. A change to the `winter-config` block alone is among these.
    Unchanged,
    /// The blocks of the extensions changed; `names` are those of the eligible ones, sorted.
    ///
    /// `changes` lists each extension block that was created, updated, or removed: the blocks of the new
    /// text in its order, then the removed ones in the order of the old. It is empty when the text differs
    /// but no extension block's lines do.
    Updated {
        file: PathBuf,
        names: Vec<String>,
        changes: Vec<(String, BlockChange)>,
    },
}

/// What happened to one extension block of the exclude file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockChange {
    Created,
    Updated,
    Removed,
}

/// The exclude file of the workspace at `root`, an absolute path. The root itself is looked at, and no
/// directory above it. Git configuration is not written.
pub fn locate(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    files: &dyn ReadFiles,
    root: &Path,
) -> Result<Located, GitFailure> {
    Ok(match git_directory(programs, tracer, files, root)? {
        Some(directory) => Located::File(exclude_file(&directory)),
        None => Located::NotARepository,
    })
}

/// [`locate`], for a caller about to write the file: a root that is a linked worktree is first given an
/// exclude file that its git reads and no other worktree does.
///
/// That takes `extensions.worktreeConfig`, before which `core.bare` and `core.worktree` move to the
/// `config.worktree` of the common directory, and a `core.excludesFile` of the worktree. Each setting is read
/// before it is written, so a run that finds them in place writes no configuration.
pub fn locate_for_write(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    files: &dyn ReadFiles,
    root: &Path,
) -> Result<Located, GitFailure> {
    let Some(directory) = git_directory(programs, tracer, files, root)? else {
        return Ok(Located::NotARepository);
    };
    let file = exclude_file(&directory);
    let common = git::exclude_common_directory(programs, tracer, REPO, root)?;
    let common = files.resolve(&root.join(common));
    if directory != common {
        separate_worktree_config(programs, tracer, root, &common)?;
        let current = git::worktree_excludes_file(programs, tracer, REPO, root)?;
        if current.as_deref() != Some(file.as_os_str()) {
            git::set_worktree_excludes_file(programs, tracer, REPO, root, &file)?;
        }
    }
    Ok(Located::File(file))
}

/// Writes the block `name` holding `lines` into the exclude file of the workspace at `root`, and answers the
/// file when it changed. `None` when the block already holds its lines, or the root is no repository.
pub fn write_block(
    ports: &Ports<'_>,
    root: &Path,
    name: &str,
    lines: &[String],
) -> Result<Option<PathBuf>, GitFailure> {
    let Located::File(file) = locate_for_write(ports.programs, ports.tracer, ports.files, root)?
    else {
        return Ok(None);
    };
    let body: Vec<&str> = lines.iter().map(String::as_str).collect();
    let written = rewrite(ports.writer, &file, &mut |content| {
        replace_or_insert(content, &Markers::exclude(name), &body, Position::Append)
    })?;
    Ok(written.then_some(file))
}

/// Why [`find_block`] or [`remove_block`] could not answer for a block.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BlockError {
    #[error("the exclude file could not be located")]
    Locate(GitFailure),
    /// The file could not be read or updated, or is not UTF-8 and keeps its bytes.
    #[error("{} — {cause}", .file.display())]
    File {
        file: PathBuf,
        #[source]
        cause: io::Error,
    },
}

/// The exclude file of the workspace at `root` when it holds the block `name`. `None` where
/// [`remove_block`] would have nothing to strip. Nothing is written.
pub(crate) fn find_block(
    ports: &Ports<'_>,
    root: &Path,
    name: &str,
) -> Result<Option<PathBuf>, BlockError> {
    let located =
        locate(ports.programs, ports.tracer, ports.files, root).map_err(BlockError::Locate)?;
    let Located::File(file) = located else {
        return Ok(None);
    };
    let content = ports.files.read(&file).and_then(|bytes| {
        String::from_utf8(bytes.unwrap_or_default()).map_err(|_| not_utf8(&file))
    });
    match content {
        Ok(content) => {
            Ok((shape(&content, &Markers::exclude(name)) != Shape::Absent).then_some(file))
        }
        Err(cause) => Err(BlockError::File { file, cause }),
    }
}

/// Strips the block `name` from the exclude file of the workspace at `root`, and answers the file when it
/// changed. `None` when the root is no repository, has no exclude file, or the file holds no such block.
///
/// Unlike [`write_block`] it creates nothing and writes no git configuration.
pub(crate) fn remove_block(
    ports: &Ports<'_>,
    root: &Path,
    name: &str,
) -> Result<Option<PathBuf>, BlockError> {
    let located =
        locate(ports.programs, ports.tracer, ports.files, root).map_err(BlockError::Locate)?;
    let Located::File(file) = located else {
        return Ok(None);
    };
    // An update would make the directory of a file that is not there.
    if ports.files.missing(&file) {
        return Ok(None);
    }
    let markers = Markers::exclude(name);
    match update_text(ports.writer, &file, &mut |content| strip(content, &markers)) {
        Ok(written) => Ok(written.then_some(file)),
        Err(cause) => Err(BlockError::File { file, cause }),
    }
}

/// Brings the blocks of the extensions in the exclude file of the workspace at `root` to those of
/// `eligible`, and writes the `winter-config` block.
///
/// Once the file is located, the `winter-config` block is written by one update. Under any mode but
/// [`AdoptExtensions::None`] `extra` is then called per eligible repository, in order, and the extension
/// blocks, each the line of its directory then the lines `extra` answered, are written by a second update. The
/// `bool` is the and of every `extra`'s; it is true when no callback ran. An `Err` of `extra` is returned at
/// once, before the second update.
///
/// A block whose name holds no `/` is the block of an extension: it is stripped unless its name is
/// `winter-config`, one of `eligible`, or one of `keep`.
pub fn finalize(
    ports: &Ports<'_>,
    root: &Path,
    mode: AdoptExtensions,
    eligible: &[Eligible],
    extra: &mut Extra<'_>,
    keep: &[String],
) -> Result<Result<(Finalized, bool), GitFailure>, Termination> {
    let file = match locate_for_write(ports.programs, ports.tracer, ports.files, root) {
        Ok(Located::File(file)) => file,
        Ok(Located::NotARepository) => return Ok(Ok((Finalized::NotARepository, true))),
        Err(failure) => return Ok(Err(failure)),
    };
    let config = Markers::exclude(CONFIG_BLOCK);
    if let Err(failure) = rewrite(ports.writer, &file, &mut |existing| {
        replace_or_insert(existing, &config, &[CONFIG_LINE], Position::Append)
    }) {
        return Ok(Err(failure));
    }
    if mode == AdoptExtensions::None {
        return Ok(Ok((Finalized::Unchanged, true)));
    }
    let mut complete = true;
    let mut lines = Vec::with_capacity(eligible.len());
    for entry in eligible {
        let (computed, ok) = extra(entry)?;
        complete &= ok;
        lines.push(computed);
    }
    let mut updated = false;
    let mut changes = Vec::new();
    let written = rewrite(ports.writer, &file, &mut |existing| {
        let content = extension_blocks(existing, eligible, &lines, keep);
        updated = content != existing;
        if updated {
            changes = block_changes(existing, &content);
        }
        content
    });
    if let Err(failure) = written {
        return Ok(Err(failure));
    }
    if !updated {
        return Ok(Ok((Finalized::Unchanged, complete)));
    }
    let mut names: Vec<String> = eligible.iter().map(|entry| entry.name.clone()).collect();
    names.sort();
    Ok(Ok((
        Finalized::Updated {
            file,
            names,
            changes,
        },
        complete,
    )))
}

/// The extension blocks that differ between `old` and `new`, matched by name. A name holding a `/` and the
/// `winter-config` block are not extension blocks.
fn block_changes(old: &str, new: &str) -> Vec<(String, BlockChange)> {
    let listed = |name: &str| !name.contains('/') && name != CONFIG_BLOCK;
    let before = blocks(old);
    let after = blocks(new);
    let mut changes = Vec::new();
    for (name, lines) in after.iter().filter(|(name, _)| listed(name)) {
        match before.iter().find(|(old_name, _)| old_name == name) {
            None => changes.push((name.clone(), BlockChange::Created)),
            Some((_, old_lines)) if old_lines != lines => {
                changes.push((name.clone(), BlockChange::Updated));
            }
            Some(_) => {}
        }
    }
    for (name, _) in before.iter().filter(|(name, _)| listed(name)) {
        if !after.iter().any(|(new_name, _)| new_name == name) {
            changes.push((name.clone(), BlockChange::Removed));
        }
    }
    changes
}

/// `content` without the blocks of extensions that are neither eligible nor kept, and with the block of each
/// eligible one, holding the corresponding entry of `lines` after the line of its directory.
fn extension_blocks(
    content: &str,
    eligible: &[Eligible],
    lines: &[Vec<String>],
    keep: &[String],
) -> String {
    let mut result = content.to_owned();
    for (name, _) in blocks(content) {
        let stays = name.contains('/')
            || name == CONFIG_BLOCK
            || keep.contains(&name)
            || eligible.iter().any(|entry| entry.name == name);
        if !stays {
            result = strip(&result, &Markers::exclude(&name));
        }
    }
    for (entry, extra) in eligible.iter().zip(lines) {
        let directory = format!("/{}/", entry.relative);
        let body: Vec<&str> = std::iter::once(directory.as_str())
            .chain(extra.iter().map(String::as_str))
            .collect();
        let markers = Markers::exclude(&entry.name);
        result = replace_or_insert(&result, &markers, &body, Position::Append);
    }
    result
}

/// The git directory of the root, resolved; `None` when the root holds no `.git`.
fn git_directory(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    files: &dyn ReadFiles,
    root: &Path,
) -> Result<Option<PathBuf>, GitFailure> {
    let dot_git = root.join(".git");
    if !files.is_file(&dot_git) && !files.is_dir(&dot_git) {
        return Ok(None);
    }
    let named = git::exclude_git_directory(programs, tracer, REPO, root)?;
    Ok(Some(files.resolve(&named)))
}

fn exclude_file(git_directory: &Path) -> PathBuf {
    git_directory.join("info").join("exclude")
}

/// Turns `extensions.worktreeConfig` on where it is off. The settings that would then apply to every worktree
/// from the common `config` move to the common `config.worktree` first.
fn separate_worktree_config(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    root: &Path,
    common: &Path,
) -> Result<(), GitFailure> {
    if git::worktree_config_enabled(programs, tracer, REPO, root)? {
        return Ok(());
    }
    let shared = common.join("config");
    let own = common.join("config.worktree");
    for key in ["core.bare", "core.worktree"] {
        let Some(value) = git::file_setting(programs, tracer, REPO, root, &shared, key)? else {
            continue;
        };
        git::set_file_setting(programs, tracer, REPO, root, &own, key, &value)?;
        git::unset_file_setting(programs, tracer, REPO, root, &shared, key)?;
    }
    git::enable_worktree_config(programs, tracer, REPO, root)
}

/// [`update_text`], for a caller that answers a git failure.
fn rewrite(
    writer: &dyn WriteFiles,
    file: &Path,
    edit: &mut dyn FnMut(&str) -> String,
) -> Result<bool, GitFailure> {
    update_text(writer, file, edit).map_err(internal)
}

/// One update of the exclude file to what `edit` makes of its text, and whether it was written.
///
/// A file that is not UTF-8 is an error and keeps its bytes.
fn update_text(
    writer: &dyn WriteFiles,
    file: &Path,
    edit: &mut dyn FnMut(&str) -> String,
) -> io::Result<bool> {
    let mut unreadable = false;
    let written = writer.update(file, &mut |current| {
        let Ok(content) = std::str::from_utf8(current.unwrap_or_default()) else {
            unreadable = true;
            return None;
        };
        let next = edit(content);
        (next != content).then(|| next.into_bytes())
    })?;
    if unreadable {
        return Err(not_utf8(file));
    }
    Ok(written)
}

fn not_utf8(file: &Path) -> io::Error {
    let path = file.to_path_buf();
    io::Error::new(io::ErrorKind::InvalidData, ExcludeNotUtf8 { path })
}

fn internal(error: io::Error) -> GitFailure {
    GitFailure::Internal(Box::new(InternalError::unexpected(error)))
}
