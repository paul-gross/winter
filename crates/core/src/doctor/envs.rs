//! The registry and the env directories one doctor run reads once and hands to the steps that need them.

use std::path::Path;

use crate::files::ReadFiles;
use crate::termination::ConfigError;

/// The answer of `state_registry::read_in_order`, kept whole: an unreadable registry stays an `Err` for the
/// steps that report it, never an empty one.
pub(super) type Registry = Result<Vec<(String, i64)>, ConfigError>;

/// The names of the envs under `root`, sorted: each directory entry that holds a child directory whose `.git`
/// is a file, as a worktree's is. A checkout's `.git` directory does not count, so `projects/` and
/// `.winter/ext/` are no envs. An entry whose child listing fails is no env and gives no message; a `root` that
/// cannot be listed is the `Err`.
pub(super) fn env_dirs(files: &dyn ReadFiles, root: &Path) -> std::io::Result<Vec<String>> {
    let mut envs: Vec<String> = files
        .entries(root)?
        .into_iter()
        .filter(|name| files.is_dir(&root.join(name)) && holds_worktree(files, &root.join(name)))
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    envs.sort();
    Ok(envs)
}

fn holds_worktree(files: &dyn ReadFiles, entry: &Path) -> bool {
    let Ok(children) = files.entries(entry) else {
        return false;
    };
    children.iter().any(|child| {
        let child = entry.join(child);
        files.is_dir(&child) && files.is_file(&child.join(".git"))
    })
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use super::env_dirs;
    use crate::files::MemoryFiles;

    fn dirs(files: &MemoryFiles) -> io::Result<Vec<String>> {
        env_dirs(files, Path::new("/ws"))
    }

    #[test]
    fn a_root_entry_holding_a_child_with_a_git_file_is_an_env() {
        let files = MemoryFiles::default().with("/ws/alpha/api/.git", b"gitdir: x");

        assert_eq!(dirs(&files).unwrap(), ["alpha"]);
    }

    #[test]
    fn a_git_directory_does_not_make_an_env() {
        let files = MemoryFiles::default()
            .with("/ws/projects/api/.git/HEAD", b"ref")
            .with("/ws/alpha/api/.git", b"gitdir: x");

        assert_eq!(dirs(&files).unwrap(), ["alpha"]);
    }

    #[test]
    fn an_entry_whose_child_listing_fails_is_left_out() {
        let files = MemoryFiles::default()
            .failing_dir("/ws/broken", io::ErrorKind::PermissionDenied)
            .with("/ws/alpha/api/.git", b"gitdir: x");

        assert_eq!(dirs(&files).unwrap(), ["alpha"]);
    }

    #[test]
    fn the_names_come_sorted() {
        let files = MemoryFiles::default()
            .with("/ws/zulu/api/.git", b"x")
            .with("/ws/alpha/api/.git", b"x")
            .with("/ws/mike/api/.git", b"x");

        assert_eq!(dirs(&files).unwrap(), ["alpha", "mike", "zulu"]);
    }

    #[test]
    fn a_root_that_cannot_be_listed_is_an_error() {
        let files = MemoryFiles::default().failing_dir("/ws", io::ErrorKind::PermissionDenied);

        assert_eq!(
            dirs(&files).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
