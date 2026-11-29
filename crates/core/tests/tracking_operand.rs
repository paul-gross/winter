//! `tracking_operand`: what a branch tracks, with no commit check, read by the host's git in fixture
//! repositories.

use std::path::PathBuf;

use winter_workspace_core::{NoTrace, OsFiles, OsPrograms, PinPorts as Ports, tracking_operand};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/programs.rs"]
mod programs;

struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    clone: PathBuf,
}

/// A clone of a remote that has `main` alone.
fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let git = Git::new(&tree).expect("git");
    let first = CommitSpec {
        message: "one".to_owned(),
        files: vec![("a.txt".to_owned(), b"a\n".to_vec())],
        ..CommitSpec::default()
    };
    git.bare_remote("origin", "main", &[first])
        .expect("a remote");
    let clone = tree.root().join("clone");
    git.clone_remote("origin", &clone).expect("a clone");
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        programs,
        clone,
    }
}

impl Fixture {
    fn git(&self, args: &[&str]) {
        Git::new(&self.tree)
            .expect("git")
            .run(&self.clone, args)
            .expect("git output");
    }

    fn operand(&self) -> Option<String> {
        let files = OsFiles;
        let ports = Ports {
            files: &files,
            writer: &files,
            programs: &self.programs,
            tracer: &NoTrace,
        };
        tracking_operand(&ports, "api", &self.clone).expect("an operand")
    }
}

#[test]
fn a_branch_answers_its_remote_and_merge_also_when_never_fetched() {
    let fixture = fixture();
    assert_eq!(fixture.operand().as_deref(), Some("origin/main"));

    fixture.git(&["config", "branch.main.merge", "refs/heads/feat/x"]);

    assert_eq!(fixture.operand().as_deref(), Some("origin/feat/x"));
}

#[test]
fn a_local_upstream_answers_a_dot_for_its_remote() {
    let fixture = fixture();
    fixture.git(&["checkout", "--quiet", "-b", "topic"]);
    fixture.git(&["branch", "--quiet", "--set-upstream-to=main"]);

    assert_eq!(fixture.operand().as_deref(), Some("./main"));
}

#[test]
fn a_detached_head_and_a_branch_without_a_merge_or_a_remote_answer_none() {
    let fixture = fixture();
    fixture.git(&["checkout", "--quiet", "--detach"]);
    assert_eq!(fixture.operand(), None);

    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.git(&["config", "--unset", "branch.main.merge"]);
    assert_eq!(fixture.operand(), None);

    fixture.git(&["config", "branch.main.merge", "refs/heads/main"]);
    fixture.git(&["config", "--unset", "branch.main.remote"]);
    assert_eq!(fixture.operand(), None);
}
