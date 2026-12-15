//! Read-only checks of the location and of paths a checkout could displace.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

use super::{Refusal, check_tracked_state};
use crate::files::ReadFiles;
use crate::git::env_reset::{Repository, Tree};

pub(super) fn one_component(name: &str) -> bool {
    matches!(Path::new(name).components().next(), Some(Component::Normal(part)) if part == name)
}

fn linked(files: &dyn ReadFiles, path: &Path) -> Result<bool, Refusal> {
    files
        .read_link(path)
        .map(|result| result.is_some())
        .map_err(|error| Refusal::Inspect(path.to_owned(), error))
}

pub(super) fn require_absent(files: &dyn ReadFiles, path: &Path) -> Result<(), Refusal> {
    if !files.missing(path) || linked(files, path)? {
        return Err(Refusal::Operation(path.to_owned()));
    }
    Ok(())
}

fn real_dir(files: &dyn ReadFiles, path: &Path) -> Result<(), Refusal> {
    if !files.is_dir(path) || files.resolve(path) != path || linked(files, path)? {
        return Err(Refusal::Location(path.to_owned()));
    }
    Ok(())
}

pub(super) fn worktree(git: &Repository<'_>, source: &Path) -> Result<PathBuf, Refusal> {
    let files = git.ports.files;
    real_dir(files, &git.path)?;
    let pointer = git.path.join(".git");
    if !files.is_file(&pointer) || linked(files, &pointer)? {
        return Err(Refusal::Location(pointer));
    }

    let common = source.join(".git");
    let worktrees = common.join("worktrees");
    real_dir(files, &worktrees)?;
    let pointer_text = read_path(files, &pointer)?;
    let admin_path = pointer_text
        .strip_prefix(b"gitdir: ")
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Refusal::Location(pointer.clone()))?;
    let admin = files.resolve(&git.path.join(OsString::from_vec(admin_path.to_vec())));
    if admin.parent() != Some(worktrees.as_path()) {
        return Err(Refusal::Location(pointer));
    }
    real_dir(files, &admin)?;
    let backlink = admin.join("gitdir");
    for file in [
        backlink.clone(),
        admin.join("commondir"),
        admin.join("HEAD"),
        admin.join("index"),
        common.join("config"),
    ] {
        if !files.is_file(&file) || linked(files, &file)? {
            return Err(Refusal::Location(file));
        }
    }
    for file in [common.join("refs"), common.join("refs/heads")] {
        if linked(files, &file)? {
            return Err(Refusal::Location(file));
        }
    }
    let back = read_path(files, &backlink)?;
    if files.resolve(&admin.join(OsString::from_vec(back))) != pointer
        || git.location("--absolute-git-dir")? != admin
        || git.location("--git-common-dir")? != common
        || git.location("--show-toplevel")? != git.path
    {
        return Err(Refusal::Location(pointer));
    }
    Ok(admin)
}

fn read_path(files: &dyn ReadFiles, file: &Path) -> Result<Vec<u8>, Refusal> {
    let mut value = files
        .read(file)
        .map_err(|error| Refusal::Inspect(file.to_owned(), error))?
        .ok_or_else(|| Refusal::Location(file.to_owned()))?;
    if value.last() == Some(&b'\n') {
        value.pop();
    }
    Ok(value)
}

pub(super) fn check_tree(
    git: &Repository<'_>,
    old: &str,
    target: &str,
    new: &Tree,
) -> Result<(), Refusal> {
    let old = git.tree(old)?;
    check_tracked_state(git.checkout_filters(new, target)?)?;
    for (a, b) in [(&old, new), (new, &old)] {
        for (path, entry) in a {
            if entry.starts_with(b"160000 ") && b.get(path) != Some(entry) {
                return Err(Refusal::Submodule(path.clone()));
            }
        }
    }
    let dirs: BTreeSet<_> = old
        .keys()
        .flat_map(|path| path.ancestors().skip(1))
        .collect();
    for path in new.keys().filter(|path| !old.contains_key(*path)) {
        check_incoming(git.ports.files, &git.path, &old, &dirs, path)?;
    }
    Ok(())
}

fn check_incoming(
    files: &dyn ReadFiles,
    root: &Path,
    old: &Tree,
    dirs: &BTreeSet<&Path>,
    path: &Path,
) -> Result<(), Refusal> {
    let mut relative = PathBuf::new();
    for part in path.components() {
        let Component::Normal(part) = part else {
            return Err(Refusal::Collision(path.to_owned()));
        };
        relative.push(part);
        if old.contains_key(&relative) {
            // A tracked file/symlink can become a directory. Never look through that entry.
            return Ok(());
        }
        let at = root.join(&relative);
        if linked(files, &at)? {
            return Err(Refusal::Collision(relative));
        }
        if files.missing(&at) {
            return Ok(());
        }
        if !files.is_dir(&at) {
            return Err(Refusal::Collision(relative));
        }
    }

    // A file may replace a directory consisting only of tracked leaves and their ancestors.
    // An empty untracked directory is otherwise invisible to Git's untracked listing.
    let mut pending = vec![relative];
    while let Some(dir) = pending.pop() {
        if !dirs.contains(dir.as_path()) {
            return Err(Refusal::Collision(dir));
        }
        let at = root.join(&dir);
        let entries = files
            .entries(&at)
            .map_err(|error| Refusal::Inspect(at, error))?;
        for entry in entries {
            let path = dir.join(entry);
            if !old.contains_key(&path) {
                let at = root.join(&path);
                if !files.is_dir(&at) || linked(files, &at)? {
                    return Err(Refusal::Collision(path));
                }
                pending.push(path);
            }
        }
    }
    Ok(())
}
