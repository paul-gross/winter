//! The names of the files and the directories of a workspace, the paths those names give under a root, the
//! backends of the service providers, and the text rules of paths. Nothing here reads the file system.

use std::path::{Component, Path, PathBuf};

/// The shared configuration file. A directory is a workspace root when it holds this file.
pub(crate) const CONFIG_FILE: &str = ".winter/config.toml";

/// The standalone pin lock, committed beside the shared configuration.
pub(crate) const LOCK_FILE: &str = ".winter/config.lock";

/// The machine-local configuration file, layered over the shared one.
pub(crate) const LOCAL_CONFIG_FILE: &str = ".winter/config.local.toml";

/// The machine-local state file.
pub(crate) const STATE_FILE: &str = ".winter/state.toml";

/// The directory that holds the main checkout of each project repository, one directory per project name.
pub(crate) const PROJECTS_DIR: &str = "projects";

/// The backends of the service providers, in the order they are looked for.
pub(crate) const SERVICE_BACKENDS: [&str; 3] = ["docker", "process-compose", "tmux"];

/// The configuration files of the service provider of `backend` under `root`: the current name, then the one of
/// the old layout.
pub(crate) fn provider_configs(root: &Path, backend: &str) -> [PathBuf; 2] {
    ["service", "winter-service"]
        .map(|prefix| root.join(format!(".winter/config/{prefix}-{backend}/config.toml")))
}

/// `relative` under `root`, as a join of the two and nothing more: a repeated `/`, a `.` part, and a trailing
/// `/` are dropped, a `..` part is kept, and an absolute `relative` replaces the root.
pub(crate) fn location(root: &Path, relative: &Path) -> PathBuf {
    root.join(relative).components().collect()
}

/// The checkout of a standalone repository named `name` that declares `path`: the `path` under `root`, or the
/// name under `root` when `path` is empty.
pub(crate) fn standalone_location(root: &Path, name: &str, path: &str) -> PathBuf {
    location(root, Path::new(if path.is_empty() { name } else { path }))
}

/// `path` with each `.` part dropped and each `..` part taken with the part before it, as text and with no
/// link followed; a repeated or trailing `/` goes too. A `..` at the root stays at the root, and one that no
/// part precedes in a relative path is kept.
pub(crate) fn without_dot_parts(path: &Path) -> PathBuf {
    let mut kept = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(kept.components().next_back(), Some(Component::Normal(_))) {
                    kept.pop();
                } else if !kept.has_root() {
                    kept.push("..");
                }
            }
            other => kept.push(other),
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_is_configured_under_its_current_name_and_its_old_one() {
        assert_eq!(
            provider_configs(Path::new("/ws"), "tmux"),
            [
                "/ws/.winter/config/service-tmux/config.toml",
                "/ws/.winter/config/winter-service-tmux/config.toml",
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn dot_parts_are_dropped_as_text() {
        for (path, expected) in [
            (
                "/ws/alpha/api/../../projects/api/.git",
                "/ws/projects/api/.git",
            ),
            ("/ws/./a/./b", "/ws/a/b"),
            ("./a//b/", "a/b"),
            ("/../a", "/a"),
            ("a/../../b", "../b"),
            ("../bin", "../bin"),
            ("../../a/../bin", "../../bin"),
        ] {
            assert_eq!(
                without_dot_parts(Path::new(path)).as_os_str(),
                expected,
                "{path}"
            );
        }
    }
}
