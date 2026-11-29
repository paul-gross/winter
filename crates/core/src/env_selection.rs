//! The environments the patterns of a command reach, and the refusal of a literal name that names none.
//!
//! A pattern half is literal unless [`is_glob`] holds for it. The reads are those of [`known_env`] and of the
//! environments present; no program is started.

use std::collections::BTreeSet;
use std::path::Path;

use crate::config_model::WorkspaceConfig;
use crate::environments::present;
use crate::files::ReadFiles;
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::termination::{InternalError, SelectionError};

/// Which environments a command's patterns can reach, and in which order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvRule {
    /// The environments present that some half matches, by ascending index.
    Present,
    /// The literal halves, present or not, then the environments present that some glob half matches and no
    /// literal half names; each of the two sorted by code point.
    Named,
}

/// Why the environments were not listed.
#[derive(Debug, thiserror::Error)]
pub enum ReachError {
    #[error(transparent)]
    Selection(#[from] SelectionError),
    #[error(transparent)]
    Internal(#[from] InternalError),
}

/// Whether `name` is an environment a literal pattern may name: `registry` (the env index registry) records it,
/// or `<root>/<name>` is a directory, symbolic links followed.
pub fn known_env(
    files: &dyn ReadFiles,
    root: &Path,
    registry: &[(String, i64)],
    name: &str,
) -> bool {
    registry.iter().any(|(recorded, _)| recorded == name) || files.is_dir(&root.join(name))
}

/// The environments `halves` reach under `rule`, in the rule's order, without repeats.
///
/// Each literal half must first pass [`known_env`]: the first that does not, in the order given, is refused as
/// [`SelectionError::UnknownEnv`] before anything is listed. The environments present are those of
/// [`present`], which [`EnvRule::Named`] lists only when some half is a glob.
pub fn reach(
    files: &dyn ReadFiles,
    root: &Path,
    config: &WorkspaceConfig,
    registry: &[(String, i64)],
    halves: &[String],
    rule: EnvRule,
) -> Result<Vec<String>, ReachError> {
    let (globs, literals): (Vec<&str>, Vec<&str>) = halves
        .iter()
        .map(String::as_str)
        .partition(|half| is_glob(half));
    if let Some(&unknown) = literals
        .iter()
        .find(|name| !known_env(files, root, registry, name))
    {
        return Err(SelectionError::UnknownEnv {
            env: unknown.to_owned(),
            path: root.join(unknown),
        }
        .into());
    }

    match rule {
        EnvRule::Present => {
            let mut reached = present(files, root, config, registry)?;
            reached.retain(|name| halves.iter().any(|half| fnmatchcase(name, half)));
            Ok(reached)
        }
        EnvRule::Named => {
            let literals: BTreeSet<&str> = literals.into_iter().collect();
            let mut reached: Vec<String> = literals.iter().map(|&name| name.to_owned()).collect();
            if !globs.is_empty() {
                let mut globbed = present(files, root, config, registry)?;
                globbed.retain(|name| {
                    !literals.contains(name.as_str())
                        && globs.iter().any(|glob| fnmatchcase(name, glob))
                });
                globbed.sort();
                reached.append(&mut globbed);
            }
            Ok(reached)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;
    use crate::files::MemoryFiles;

    fn config() -> WorkspaceConfig {
        let files = MemoryFiles::default().with(
            "/ws/.winter/config.toml",
            b"env_aliases = [\"zulu\", \"alpha\", \"mike\"]\n\n[[project_repository]]\nname = \"api\"\n",
        );
        crate::config_load::load(&files, Path::new("/ws"))
            .expect("a workspace")
            .config
    }

    fn registry(pairs: &[(&str, i64)]) -> Vec<(String, i64)> {
        pairs.iter().map(|(n, i)| ((*n).to_owned(), *i)).collect()
    }

    /// The three aliases present, in the index order `zulu`, `alpha`, `mike`.
    fn aliases_present() -> MemoryFiles {
        MemoryFiles::default()
            .dir("/ws/zulu/api")
            .dir("/ws/alpha/api")
            .dir("/ws/mike/api")
    }

    fn reached(
        files: &MemoryFiles,
        pairs: &[(&str, i64)],
        halves: &[&str],
        rule: EnvRule,
    ) -> Result<Vec<String>, ReachError> {
        let halves: Vec<String> = halves.iter().map(|&half| half.to_owned()).collect();
        reach(
            files,
            Path::new("/ws"),
            &config(),
            &registry(pairs),
            &halves,
            rule,
        )
    }

    fn known(files: &MemoryFiles, pairs: &[(&str, i64)], name: &str) -> bool {
        known_env(files, Path::new("/ws"), &registry(pairs), name)
    }

    #[test]
    fn a_recorded_name_with_no_directory_is_known() {
        assert!(known(&MemoryFiles::default(), &[("gone", 4)], "gone"));
    }

    #[test]
    fn a_directory_the_registry_does_not_record_is_known() {
        let files = MemoryFiles::default().dir("/ws/loose");

        assert!(known(&files, &[("other", 4)], "loose"));
    }

    #[test]
    fn a_link_to_a_directory_is_known() {
        let files = MemoryFiles::default()
            .dir("/elsewhere/real")
            .link("/ws/linked", "/elsewhere/real");

        assert!(known(&files, &[], "linked"));
    }

    #[test]
    fn a_regular_file_and_a_missing_entry_are_not_known() {
        let files = MemoryFiles::default().with("/ws/file", b"");

        assert!(!known(&files, &[], "file"));
        assert!(!known(&files, &[], "nothing"));
    }

    #[test]
    fn named_reaches_the_literals_sorted_then_the_globbed_present_ones_sorted() {
        // An uppercase name in each part sorts ahead by code point and not by letter. `delta` and `Echo` are
        // recorded and have no directory, so neither is present.
        let files = aliases_present().dir("/ws/Yankee/api");

        let found = reached(
            &files,
            &[("delta", 7), ("Echo", 8), ("Yankee", 9)],
            &["*", "mike", "delta", "Echo"],
            EnvRule::Named,
        )
        .expect("names");

        assert_eq!(found, ["Echo", "delta", "mike", "Yankee", "alpha", "zulu"]);
    }

    #[test]
    fn named_reaches_a_repeated_half_once() {
        let found = reached(
            &aliases_present(),
            &[],
            &["mike", "a*", "mike", "a*", "*a"],
            EnvRule::Named,
        )
        .expect("names");

        assert_eq!(found, ["mike", "alpha"]);
    }

    #[test]
    fn named_lists_the_environments_present_only_for_a_glob() {
        let files = MemoryFiles::default()
            .dir("/ws/mike/api")
            .failing_dir("/ws/alpha", ErrorKind::PermissionDenied);

        let literal = reached(&files, &[], &["mike"], EnvRule::Named).expect("names");
        let globbed = reached(&files, &[], &["mike", "z*"], EnvRule::Named).expect_err("a failure");

        assert_eq!(literal, ["mike"]);
        assert!(
            matches!(
                globbed,
                ReachError::Internal(InternalError::Unexpected { .. })
            ),
            "{globbed:?}"
        );
    }

    #[test]
    fn present_reaches_the_matches_of_any_half_by_index_and_once() {
        let found = reached(
            &aliases_present(),
            &[],
            &["mike", "*u*", "z*", "mike"],
            EnvRule::Present,
        )
        .expect("names");
        assert_eq!(found, ["zulu", "mike"]);

        // A recorded index takes `mike` ahead of the aliases before it.
        let found =
            reached(&aliases_present(), &[("mike", 0)], &["*"], EnvRule::Present).expect("names");
        assert_eq!(found, ["mike", "zulu", "alpha"]);
    }

    #[test]
    fn present_reaches_nothing_for_a_known_literal_that_is_not_present() {
        let files = aliases_present().dir("/ws/bare");

        let found =
            reached(&files, &[("gone", 7)], &["bare", "gone"], EnvRule::Present).expect("names");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn the_first_unknown_literal_given_is_refused_before_anything_is_listed() {
        // A listing would end in an internal failure, so the refusal shows that none was made.
        let files = MemoryFiles::default().failing_dir("/ws/alpha", ErrorKind::PermissionDenied);

        for rule in [EnvRule::Present, EnvRule::Named] {
            let error = reached(&files, &[], &["*", "alpha", "yankee", "bravo"], rule)
                .expect_err("a refusal");

            assert!(
                matches!(
                    &error,
                    ReachError::Selection(SelectionError::UnknownEnv { env, path })
                        if env == "yankee" && path == Path::new("/ws/yankee")
                ),
                "{rule:?}: {error:?}"
            );
        }
    }
}
