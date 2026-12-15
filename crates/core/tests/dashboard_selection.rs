//! The pre-launch check of a dashboard selection over fixture repositories: what it captures from real git, and
//! which change refuses with which reason. No call answers another checkout in place of the captured one.

use std::fs;
use std::path::PathBuf;

use winter_workspace_core::{
    CapturedSelection, FocusIdentity, NoTrace, OsFiles, OsPrograms, PluginScope, SelectedScope,
    SelectionRefusal, TableTarget, capture_selection, confirm_selection,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/programs.rs"]
mod programs;

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\"]\n\
    base_port = 5000\nports_per_env = 10\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n\n\
    [[standalone_repository]]\nname = \"lib\"\n";

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    programs: OsPrograms,
}

fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(CONFIG)
        .seeded_project("api", &["alpha"])
        .seeded_project("web", &["alpha"])
        .remote(
            "lib",
            vec![CommitSpec {
                message: "seed".to_owned(),
                files: vec![("README".to_owned(), b"x\n".to_vec())],
                ..CommitSpec::default()
            }],
        )
        .build()
        .expect("a workspace")
        .root;
    Git::new(&tree)
        .expect("git")
        .clone_remote("lib", &root.join("lib"))
        .expect("a clone");
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        root,
        programs,
    }
}

impl Fixture {
    fn git(&self, relative: &str, args: &[&str]) -> String {
        Git::new(&self.tree)
            .expect("git")
            .run(&self.root.join(relative), args)
            .expect("git output")
            .trim()
            .to_owned()
    }

    fn capture(
        &self,
        focus: &FocusIdentity,
        scope: PluginScope,
    ) -> Result<CapturedSelection, SelectionRefusal> {
        capture_selection(&OsFiles, &self.programs, &NoTrace, &self.root, focus, scope)
    }

    fn confirm(&self, captured: &CapturedSelection) -> Result<(), SelectionRefusal> {
        confirm_selection(&OsFiles, &self.programs, &NoTrace, &self.root, captured)
    }
}

fn worktree(repository: &str) -> FocusIdentity {
    FocusIdentity::Worktree {
        environment: "alpha".into(),
        repository: repository.into(),
    }
}

/// Name, branch, upstream and head of one member.
type Member = (String, Option<String>, Option<String>, Option<String>);

fn members(captured: &CapturedSelection) -> Vec<Member> {
    let SelectedScope::Worktree { environment, .. } = &captured.context.selection else {
        panic!("a worktree selection");
    };
    environment
        .worktrees
        .iter()
        .map(|member| {
            (
                member.repository.name.clone(),
                member.branch.clone(),
                member.upstream.clone(),
                member.head.clone(),
            )
        })
        .collect()
}

#[test]
fn an_unchanged_selection_is_confirmed_with_its_real_identities() {
    let f = fixture();
    let head = f.git("alpha/api", &["rev-parse", "HEAD"]);

    let captured = f
        .capture(&worktree("api"), PluginScope::Worktree)
        .expect("a capture");

    assert_eq!(
        members(&captured),
        [
            ("api".to_owned(), Some("alpha".to_owned()), None, Some(head)),
            (
                "web".to_owned(),
                Some("alpha".to_owned()),
                None,
                Some(f.git("alpha/web", &["rev-parse", "HEAD"]))
            ),
        ]
    );
    assert_eq!(f.confirm(&captured), Ok(()));
}

#[test]
fn detached_and_unborn_heads_are_valid_nulls_that_confirm() {
    let f = fixture();
    f.git("alpha/api", &["checkout", "--quiet", "--detach"]);
    f.git("alpha/web", &["checkout", "--quiet", "--orphan", "fresh"]);

    let captured = f
        .capture(&worktree("api"), PluginScope::Worktree)
        .expect("a capture");

    let listed = members(&captured);
    assert_eq!(listed[0].1, None, "detached: no branch");
    assert!(listed[0].3.is_some());
    assert_eq!(listed[1].1.as_deref(), Some("fresh"));
    assert_eq!(listed[1].3, None, "unborn: no head");
    assert_eq!(f.confirm(&captured), Ok(()));
}

#[test]
fn a_changed_upstream_is_refused_as_changed() {
    let f = fixture();
    let captured = f
        .capture(&worktree("api"), PluginScope::Worktree)
        .expect("a capture");

    f.git("alpha/api", &["branch", "--set-upstream-to=origin/main"]);

    assert!(matches!(
        f.confirm(&captured),
        Err(SelectionRefusal::Changed { .. })
    ));
}

#[test]
fn a_moved_head_is_refused_as_changed_even_for_a_sibling() {
    let f = fixture();
    let captured = f
        .capture(&worktree("api"), PluginScope::Worktree)
        .expect("a capture");

    f.git(
        "alpha/web",
        &["commit", "--quiet", "--allow-empty", "-m", "move"],
    );

    assert!(matches!(
        f.confirm(&captured),
        Err(SelectionRefusal::Changed { .. })
    ));
}

#[test]
fn a_removed_sibling_is_refused_and_the_remaining_checkout_is_not_returned() {
    let f = fixture();
    let captured = f
        .capture(&worktree("api"), PluginScope::Worktree)
        .expect("a capture");

    fs::remove_dir_all(f.root.join("alpha/web")).expect("a removed sibling");

    assert!(matches!(
        f.confirm(&captured),
        Err(SelectionRefusal::Changed { .. })
    ));
}

#[test]
fn a_removed_selected_worktree_is_missing() {
    let f = fixture();
    let captured = f
        .capture(&worktree("api"), PluginScope::Worktree)
        .expect("a capture");

    fs::remove_dir_all(f.root.join("alpha/api")).expect("a removed worktree");

    assert!(matches!(
        f.confirm(&captured),
        Err(SelectionRefusal::Missing { .. })
    ));
}

#[test]
fn an_unreadable_sibling_makes_the_inventory_incomplete() {
    let f = fixture();
    let captured = f
        .capture(&worktree("api"), PluginScope::Worktree)
        .expect("a capture");

    fs::write(f.root.join("alpha/web/.git"), "gitdir: /nowhere/at/all\n")
        .expect("a broken checkout");

    let refused = f.confirm(&captured);

    assert!(
        matches!(refused, Err(SelectionRefusal::IncompleteInventory { .. })),
        "{refused:?}"
    );
}

#[test]
fn a_standalone_confirms_by_name_and_path_and_is_missing_once_removed() {
    let f = fixture();
    let focus = FocusIdentity::Table {
        name: "lib".into(),
        kind: TableTarget::Standalone,
    };
    let captured = f
        .capture(&focus, PluginScope::Standalone)
        .expect("a capture");
    assert_eq!(f.confirm(&captured), Ok(()));

    fs::remove_dir_all(f.root.join("lib")).expect("a removed standalone");

    assert!(matches!(
        f.confirm(&captured),
        Err(SelectionRefusal::Missing { .. })
    ));
}
