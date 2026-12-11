//! The environments present in a workspace: the directories under its root that hold a project's worktree.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;

use crate::config_model::WorkspaceConfig;
use crate::env_index;
use crate::files::ReadFiles;
use crate::termination::InternalError;

/// One directory that may hold an environment: a candidate name that is a directory under the workspace root.
#[derive(Debug)]
pub(crate) struct Candidate {
    pub name: String,
    /// The index [`env_index::lookup`] answers for the name.
    pub index: i64,
    /// `Ok(true)` when one of its entries is a directory named as a loaded project entry, symbolic links followed;
    /// the failure of listing a directory that exists and cannot be listed.
    pub listed: Result<bool, InternalError>,
}

/// The candidates of `config` whose `<root>/<name>` is a directory, by ascending index; none is dropped for a
/// failure to list it.
///
/// The candidates are the aliases of `config` in their order, then the names of `registry` (the env index
/// registry in the order of the state file); a name already a candidate is not repeated. Names of equal index
/// keep their candidate order.
pub(crate) fn candidates(
    files: &dyn ReadFiles,
    root: &Path,
    config: &WorkspaceConfig,
    registry: &[(String, i64)],
) -> Vec<Candidate> {
    let projects: BTreeSet<OsString> = config
        .project_repositories
        .iter()
        .map(|project| OsString::from(&project.common.name))
        .collect();
    let mut seen = BTreeSet::new();
    let names = config
        .ports
        .env_aliases
        .iter()
        .chain(registry.iter().map(|(name, _)| name))
        .filter(|name| seen.insert(name.as_str()));

    let recorded: BTreeMap<String, i64> = registry.iter().cloned().collect();
    let slots = env_index::saturating_u32(config.ports.envs_per_workspace);
    let mut found = Vec::new();
    for name in names {
        let directory = root.join(name);
        if !files.is_dir(&directory) {
            continue;
        }
        let listed = files
            .entries(&directory)
            .map_err(InternalError::unexpected)
            .map(|entries| {
                entries
                    .iter()
                    .any(|entry| projects.contains(entry) && files.is_dir(&directory.join(entry)))
            });
        let index = env_index::lookup(name, &config.ports.env_aliases, slots, &recorded).index;
        found.push(Candidate {
            name: name.clone(),
            index,
            listed,
        });
    }
    found.sort_by_key(|candidate| candidate.index);
    found
}

/// The names of the environments present under `root`, by ascending index.
///
/// A [`candidates`] entry is present when it holds a project entry. The order is that of `candidates`.
///
/// A candidate directory that exists and cannot be listed is [`InternalError::Unexpected`]; with several, the
/// first in candidate order, aliases then registry, answers.
pub(crate) fn present(
    files: &dyn ReadFiles,
    root: &Path,
    config: &WorkspaceConfig,
    registry: &[(String, i64)],
) -> Result<Vec<String>, InternalError> {
    let mut all = candidates(files, root, config, registry);
    // The failure is the first in candidate order, which the sort by index may have changed.
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    for name in config
        .ports
        .env_aliases
        .iter()
        .chain(registry.iter().map(|(name, _)| name))
    {
        if seen.insert(name.as_str()) {
            order.push(name.as_str());
        }
    }
    let first_failure = order.iter().find_map(|name| {
        all.iter()
            .position(|candidate| candidate.name == *name && candidate.listed.is_err())
    });
    if let Some(position) = first_failure {
        return Err(all.swap_remove(position).listed.expect_err("a failure"));
    }
    Ok(all
        .into_iter()
        .filter(|candidate| matches!(candidate.listed, Ok(true)))
        .map(|candidate| candidate.name)
        .collect())
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;
    use crate::files::MemoryFiles;

    fn config() -> WorkspaceConfig {
        let files = MemoryFiles::default().with(
            "/ws/.winter/config.toml",
            b"env_aliases = [\"alpha\", \"beta\"]\n\n[[project_repository]]\nname = \"api\"\n",
        );
        crate::config_load::load(&files, Path::new("/ws"))
            .expect("a workspace")
            .config
    }

    fn registry(pairs: &[(&str, i64)]) -> Vec<(String, i64)> {
        pairs.iter().map(|(n, i)| ((*n).to_owned(), *i)).collect()
    }

    fn found(files: &MemoryFiles, pairs: &[(&str, i64)]) -> Result<Vec<String>, InternalError> {
        present(files, Path::new("/ws"), &config(), &registry(pairs))
    }

    #[test]
    fn an_alias_directory_holding_a_project_is_present_and_one_holding_another_is_not() {
        let files = MemoryFiles::default()
            .dir("/ws/alpha/api")
            .dir("/ws/beta/other");

        assert_eq!(found(&files, &[]).expect("names"), ["alpha"]);
    }

    #[test]
    fn a_directory_neither_aliased_nor_recorded_is_no_candidate() {
        let files = MemoryFiles::default().dir("/ws/lambda/api");

        assert!(found(&files, &[]).expect("names").is_empty());
    }

    #[test]
    fn a_recorded_name_orders_by_its_index_among_aliases() {
        let files = MemoryFiles::default()
            .dir("/ws/alpha/api")
            .dir("/ws/beta/api")
            .dir("/ws/mine/api");

        assert_eq!(
            found(&files, &[("mine", 0)]).expect("names"),
            ["mine", "alpha", "beta"].map(String::from)
        );
        assert_eq!(
            found(&files, &[("mine", 9)]).expect("names"),
            ["alpha", "beta", "mine"].map(String::from)
        );
    }

    #[test]
    fn equal_indexes_keep_alias_then_registry_order() {
        let files = MemoryFiles::default()
            .dir("/ws/alpha/api")
            .dir("/ws/one/api")
            .dir("/ws/two/api");

        assert_eq!(
            found(&files, &[("two", 1), ("one", 1)]).expect("names"),
            ["alpha", "two", "one"].map(String::from)
        );
    }

    #[test]
    fn a_file_named_as_an_alias_is_not_present() {
        let files = MemoryFiles::default().with("/ws/alpha", b"");

        assert!(found(&files, &[]).expect("names").is_empty());
    }

    #[test]
    fn a_candidate_that_cannot_be_listed_is_an_unexpected_failure() {
        let files = MemoryFiles::default().failing_dir("/ws/alpha", ErrorKind::PermissionDenied);

        let error = found(&files, &[]).expect_err("a failure");

        assert!(
            matches!(error, InternalError::Unexpected { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn candidates_answer_each_directory_listed_with_whether_it_holds_a_project() {
        let files = MemoryFiles::default()
            .dir("/ws/alpha/api")
            .dir("/ws/beta/other")
            .dir("/ws/mine/api")
            .failing_dir("/ws/gone", ErrorKind::PermissionDenied);

        let listed = candidates(
            &files,
            Path::new("/ws"),
            &config(),
            &registry(&[("mine", 0), ("gone", 7)]),
        );

        let answers: Vec<(&str, i64, Option<bool>)> = listed
            .iter()
            .map(|c| (c.name.as_str(), c.index, c.listed.as_ref().ok().copied()))
            .collect();
        assert_eq!(answers.len(), 4, "{answers:?}");
        assert_eq!(answers[0].0, "mine");
        assert_eq!(answers[0].2, Some(true));
        assert!(answers.contains(&("alpha", answers[1].1, Some(true))));
        assert!(answers.iter().any(|a| a.0 == "beta" && a.2 == Some(false)));
        assert!(answers.iter().any(|a| a.0 == "gone" && a.2.is_none()));
    }

    #[test]
    fn present_answers_the_first_unlistable_candidate_in_candidate_order_not_in_index_order() {
        // `late` sorts first by index but is a candidate after `alpha`.
        let files = MemoryFiles::default()
            .failing_dir("/ws/alpha", ErrorKind::PermissionDenied)
            .failing_dir("/ws/late", ErrorKind::NotFound);

        let error = found(&files, &[("late", 0)]).expect_err("a failure");

        let InternalError::Unexpected { source, .. } = error else {
            panic!("not an unexpected failure");
        };
        assert_eq!(
            source
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::PermissionDenied)
        );
    }
}
