//! Retracting an extension's skills from every harness, over a real tree.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use winter_workspace_core::{
    Action, InitEvent, OsFiles, RetractOutcome, retract_skills as retract,
};
use winter_workspace_test_support::{TempTree, set_mode};

/// Owned links in the two Link harnesses and an owned copy in the Copy one, with an unowned link beside each.
fn holding(workspace: &Path) {
    for dir in [".claude/skills", ".codex/skills"] {
        fs::create_dir_all(workspace.join(dir)).unwrap();
        symlink("nowhere", workspace.join(dir).join("kit-a")).unwrap();
        symlink("nowhere", workspace.join(dir).join("other-a")).unwrap();
    }
    fs::create_dir_all(workspace.join(".opencode/skill/kit-a")).unwrap();
    fs::write(workspace.join(".opencode/skill/kit-a/SKILL.md"), "").unwrap();
    fs::create_dir_all(workspace.join(".opencode/skill/other-a")).unwrap();
}

fn run(workspace: &Path) -> (RetractOutcome, Vec<(String, String, Action)>) {
    let mut events = Vec::new();
    let outcome = retract(&OsFiles, &OsFiles, workspace, "kit", "kit", &mut |event| {
        if let InitEvent::RepoAction {
            repo,
            location,
            action,
            ..
        } = event
        {
            events.push((repo, location, action));
        }
        Ok(())
    })
    .unwrap_or_else(|_| panic!("the sink refused"));
    (outcome, events)
}

#[test]
fn every_owned_link_and_copy_is_removed() {
    let tree = TempTree::new().unwrap();
    let workspace = tree.workspace_dir();
    holding(&workspace);
    let (outcome, events) = run(&workspace);
    assert!(matches!(outcome, RetractOutcome::Done));
    let wanted: Vec<_> = [".claude/skills", ".codex/skills", ".opencode/skill"]
        .map(|dir| {
            (
                "kit".to_owned(),
                workspace.join(dir).join("kit-a").display().to_string(),
                Action::SkillRemoved,
            )
        })
        .into();
    assert_eq!(events, wanted);
    for dir in [".claude/skills", ".codex/skills", ".opencode/skill"] {
        assert!(!workspace.join(dir).join("kit-a").exists());
        assert!(fs::symlink_metadata(workspace.join(dir).join("other-a")).is_ok());
    }
}

#[test]
fn a_directory_that_cannot_be_listed_fails_and_leaves_the_later_harnesses() {
    let tree = TempTree::new().unwrap();
    let workspace = tree.workspace_dir();
    holding(&workspace);
    let locked = workspace.join(".claude/skills");
    set_mode(&locked, 0o000);
    let (outcome, events) = run(&workspace);
    set_mode(&locked, 0o755);
    assert!(matches!(outcome, RetractOutcome::Failed));
    assert_eq!(events, []);
    assert!(fs::symlink_metadata(workspace.join(".codex/skills/kit-a")).is_ok());
    assert!(workspace.join(".opencode/skill/kit-a").exists());
}
