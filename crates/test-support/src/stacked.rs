//! The fixture of stacked environments: a workspace whose environments `lower` and `upper` can be stacked on
//! each other, for the tests of what moves one onto the other.

use std::path::PathBuf;

use crate::git::{CommitSpec, Git};
use crate::tree::TempTree;
use crate::workspace::WorkspaceBuilder;

/// A workspace with a worktree of each project in the environments `lower` and `upper`, in its own tree. A
/// helper panics when git fails.
#[derive(Debug)]
pub struct StackedEnvs {
    pub tree: TempTree,
    /// The workspace directory.
    pub root: PathBuf,
}

impl StackedEnvs {
    /// The workspace of the configuration `config`, with each of `projects` in both environments, each on a
    /// branch of its environment's name at `origin/main`.
    pub fn at_main(config: &str, projects: &[&str]) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let mut builder = WorkspaceBuilder::new(&tree).config(config);
        for project in projects {
            builder = builder.seeded_project(project, &["lower", "upper"]);
        }
        let root = builder.build().expect("a workspace").root;
        Self { tree, root }
    }

    pub fn git(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    pub fn worktree(&self, env: &str, repo: &str) -> PathBuf {
        self.root.join(env).join(repo)
    }

    /// The clone of `repo`, which is on `main` until a test switches it.
    pub fn clone_of(&self, repo: &str) -> PathBuf {
        self.root.join("projects").join(repo)
    }

    /// What git writes for `args` in the worktree, trimmed.
    pub fn out(&self, env: &str, repo: &str, args: &[&str]) -> String {
        let out = self.git().run(&self.worktree(env, repo), args);
        out.expect("git output").trim().to_owned()
    }

    pub fn sha(&self, env: &str, repo: &str, rev: &str) -> String {
        self.out(env, repo, &["rev-parse", rev])
    }

    /// Commits the new file `file` in the worktree and answers the commit.
    pub fn commit(&self, env: &str, repo: &str, file: &str) -> String {
        self.git()
            .commit(&self.worktree(env, repo), &CommitSpec::adding(file))
            .expect("a commit")
    }

    /// Commits the new file `file` in the clone of `repo`, on `main`, and answers the commit.
    pub fn commit_main(&self, repo: &str, file: &str) -> String {
        self.git()
            .commit(&self.clone_of(repo), &CommitSpec::adding(file))
            .expect("a commit")
    }

    /// Puts `lower` one commit above `main`, and `upper` one commit above `lower`, in `repo`.
    pub fn stack(&self, repo: &str) {
        self.commit("lower", repo, "lower.txt");
        self.out("upper", repo, &["merge", "--ff-only", "lower"]);
        self.commit("upper", repo, "upper.txt");
    }
}
