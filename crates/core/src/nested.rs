//! The calls into the CLI of a nested workspace: the environment a child of one is given.
//!
//! Everything here is read from the environment snapshot of the invocation; nothing touches the file system.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use crate::process::ProcessEnv;

pub(crate) mod delegate;
pub(crate) mod state;
pub(crate) mod teardown;

/// How the environment of a child differs from that of the invocation: the names left out, and the values laid
/// over it. The names are removed first.
#[derive(Debug, Default)]
pub struct Scrub {
    pub remove: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

/// The snapshot without what ties a child to the enclosing workspace: its `WINTER_*` variables but the logging
/// and tracing ones, its virtual environment, and that environment's `bin` directory on `PATH`.
pub(crate) fn scrubbed(snapshot: &ProcessEnv) -> Scrub {
    let mut remove: Vec<OsString> = snapshot
        .names()
        .filter(|name| {
            let name = name.as_bytes();
            name.starts_with(b"WINTER_")
                && name != b"WINTER_LOG_LEVEL"
                && !name.starts_with(b"WINTER_OTEL_")
        })
        .map(OsStr::to_owned)
        .collect();
    remove.push("VIRTUAL_ENV".into());
    let mut env = Vec::new();
    if let (Some(virtual_env), Some(path)) = (snapshot.get("VIRTUAL_ENV"), snapshot.get("PATH")) {
        let dropped = normalise(&Path::new(virtual_env).join("bin"));
        let kept: Vec<&[u8]> = path
            .as_bytes()
            .split(|byte| *byte == b':')
            .filter(|entry| normalise(Path::new(OsStr::from_bytes(entry))) != dropped)
            .collect();
        env.push(("PATH".into(), OsString::from_vec(kept.join(&b':'))));
    }
    Scrub { remove, env }
}

/// `path` without `.`, with each `..` taken out together with the name before it, and without repeated or
/// trailing `/`. It is lexical: no symbolic link is followed. A `..` at the root stays at the root, and one
/// that no name precedes in a relative path is kept.
fn normalise(path: &Path) -> PathBuf {
    let mut kept: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match (component, kept.last()) {
            (Component::CurDir, _) | (Component::ParentDir, Some(Component::RootDir)) => {}
            (Component::ParentDir, Some(Component::Normal(_))) => {
                kept.pop();
            }
            _ => kept.push(component),
        }
    }
    kept.iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> ProcessEnv {
        ProcessEnv::from_vars(
            pairs
                .iter()
                .map(|&(name, value)| (name.into(), value.into())),
        )
    }

    fn path_of(virtual_env: &str, path: &str) -> OsString {
        let scrub = scrubbed(&env(&[("VIRTUAL_ENV", virtual_env), ("PATH", path)]));
        let [(name, value)] = scrub.env.as_slice() else {
            panic!("one variable: {:?}", scrub.env);
        };
        assert_eq!(name, "PATH");
        value.clone()
    }

    #[test]
    fn every_spelling_of_the_virtual_environments_bin_leaves_the_path() {
        for virtual_env in ["/venv", "/venv/", "/./venv", "/other/../venv"] {
            let path = "/venv/./bin:/a:/venv/bin/:/venv//bin:/venv/lib/../bin:/../venv/bin:/b";

            assert_eq!(path_of(virtual_env, path), "/a:/b", "{virtual_env}");
        }
    }

    #[test]
    fn the_entries_that_stay_keep_their_bytes_and_their_order() {
        let path = "/a/./x/::/venv/bin/sub:venv/bin:../venv/bin:/venv";

        assert_eq!(path_of("/venv", path), path);
    }

    #[test]
    fn a_relative_path_keeps_the_parents_nothing_precedes() {
        for (path, normal) in [
            ("../bin", "../bin"),
            ("../../a/../bin", "../../bin"),
            ("a/../../bin", "../bin"),
            ("./a/./b/", "a/b"),
            ("/../a", "/a"),
        ] {
            assert_eq!(normalise(Path::new(path)).as_os_str(), normal, "{path}");
        }
    }

    #[test]
    fn the_path_stays_unless_both_the_virtual_environment_and_the_path_are_held() {
        for pairs in [&[("PATH", "/venv/bin")], &[("VIRTUAL_ENV", "/venv")]] {
            let scrub = scrubbed(&env(pairs));

            assert!(scrub.env.is_empty(), "{:?}", scrub.env);
            assert_eq!(scrub.remove, ["VIRTUAL_ENV"]);
        }
    }

    #[test]
    fn the_enclosing_workspaces_variables_are_removed_but_the_logging_and_tracing_ones() {
        let scrub = scrubbed(&env(&[
            ("WINTER_ENV", "alpha"),
            ("WINTER_NESTED_CHAIN", "/ws"),
            ("WINTER_LOG_LEVEL", "debug"),
            ("WINTER_OTEL_ENDPOINT", "x"),
            ("HOME", "/home/a"),
        ]));
        let mut remove = scrub.remove;
        remove.sort();

        assert_eq!(remove, ["VIRTUAL_ENV", "WINTER_ENV", "WINTER_NESTED_CHAIN"]);
    }
}
