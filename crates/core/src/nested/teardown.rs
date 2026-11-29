//! What the destruction of an environment reads of the nested workspaces it holds before it removes anything:
//! the state of each child, and the work in them that the removal would delete.
//!
//! [`audit`] learns what each child holds from its status read, and runs nothing else in one. [`losses`] is
//! pure.

use std::path::PathBuf;

use crate::bootstrap::InitEvent;
use crate::config_model::ProjectRepository;
use crate::nested::Nesting;
use crate::nested::state::NestedState;
use crate::pins::outcome::rendered;

/// One nested workspace of an environment, as its status read found it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Child<'c> {
    pub project: &'c ProjectRepository,
    /// The worktree of `project` in the environment.
    pub root: PathBuf,
    pub state: NestedState,
}

/// What reading every child came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Audit<'c> {
    /// Every child was read, in the order given.
    Read(Vec<Child<'c>>),
    /// The names of the projects whose child could not be read, in the order given.
    Unreadable(Vec<String>),
}

/// Reads the state of the nested workspace at each of `worktrees`, in order. One that cannot be read is handed
/// to `sink` as an error of its project, and the others are still read.
pub(crate) fn audit<'c>(
    nesting: &Nesting<'_>,
    worktrees: &[(&'c ProjectRepository, PathBuf)],
    sink: &mut dyn FnMut(InitEvent),
) -> Audit<'c> {
    let mut children = Vec::new();
    let mut unreadable = Vec::new();
    for &(project, ref root) in worktrees {
        match nesting.state(root) {
            Ok(state) => children.push(Child {
                project,
                root: root.clone(),
                state,
            }),
            Err(error) => {
                let name = &project.common.name;
                sink(InitEvent::RepoError {
                    repo: name.clone(),
                    error: format!("nested workspace state — {}", rendered(&error)),
                });
                unreadable.push(name.clone());
            }
        }
    }
    if unreadable.is_empty() {
        Audit::Read(children)
    } else {
        Audit::Unreadable(unreadable)
    }
}

/// The work of `children` that removing their worktrees would delete, as the entries of a refusal: first those
/// of uncommitted work, each naming the child's environments that hold it, then those of unpushed work, each
/// naming where in the child it is.
pub(crate) fn losses(children: &[Child<'_>]) -> (Vec<String>, Vec<String>) {
    let entry = |child: &Child<'_>, held: Vec<String>| {
        (!held.is_empty()).then(|| {
            let name = &child.project.common.name;
            format!("{name} (nested: {})", held.join(", "))
        })
    };
    let dirty = children
        .iter()
        .filter_map(|child| {
            let envs = child.state.envs.iter();
            let dirty = envs.filter(|env| !env.dirty.is_empty());
            entry(child, dirty.map(|env| env.name.clone()).collect())
        })
        .collect();
    let unpushed = children
        .iter()
        .filter_map(|child| entry(child, child.state.unpushed()))
        .collect();
    (dirty, unpushed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_model::RepositoryCommon;
    use crate::nested::state::NestedEnv;

    fn project(name: &str) -> ProjectRepository {
        ProjectRepository {
            common: RepositoryCommon {
                name: name.to_owned(),
                url: None,
                main_branch: "main".to_owned(),
                git_excludes: Vec::new(),
                cmd: Vec::new(),
                extension: false,
                load: None,
                entry: None,
            },
            pinned: false,
            nested: None,
        }
    }

    fn env(name: &str, dirty: &[&str], unpushed: &[&str]) -> NestedEnv {
        NestedEnv {
            name: name.to_owned(),
            dirty: dirty.iter().map(|&repo| repo.to_owned()).collect(),
            unpushed: unpushed.iter().map(|&entry| entry.to_owned()).collect(),
        }
    }

    fn child<'c>(
        project: &'c ProjectRepository,
        envs: Vec<NestedEnv>,
        checkouts: &[&str],
    ) -> Child<'c> {
        Child {
            project,
            root: PathBuf::from("/ws/alpha").join(&project.common.name),
            state: NestedState {
                envs,
                checkouts: checkouts.iter().map(|&entry| entry.to_owned()).collect(),
            },
        }
    }

    #[test]
    fn each_child_gives_one_entry_of_each_kind_it_holds_in_the_order_given() {
        let [web, api, idle] = ["web", "api", "idle"].map(project);
        let children = [
            child(
                &web,
                vec![
                    env("b", &["lib"], &["lib (unpushed branch)"]),
                    env("clean", &[], &[]),
                    env("a", &["app", "lib"], &[]),
                ],
                &["projects/lib (stashes)"],
            ),
            child(&idle, vec![env("a", &[], &[])], &[]),
            child(&api, vec![env("a", &["lib"], &[])], &[]),
        ];

        let (dirty, unpushed) = losses(&children);

        assert_eq!(dirty, ["web (nested: b, a)", "api (nested: a)"]);
        assert_eq!(
            unpushed,
            ["web (nested: b/lib (unpushed branch), projects/lib (stashes))"]
        );
    }

    #[test]
    fn no_child_loses_nothing() {
        assert_eq!(losses(&[]), (Vec::new(), Vec::new()));
    }
}
