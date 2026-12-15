//! Installing and pruning the skill links of a Link harness, over a real tree.

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Action, InitEvent, InstallError, OsFiles, SkillTarget, SourceSkill, install_skills as install,
};
use winter_workspace_core::{Vendor, WriteFiles};
use winter_workspace_test_support::TempTree;

/// A tree with the workspace at `workspace/` and two source skills under `ext/skills`.
fn tree() -> (TempTree, PathBuf, Vec<SourceSkill>) {
    let tree = TempTree::new().expect("a tree");
    let workspace = tree.workspace_dir();
    let mut skills = Vec::new();
    for name in ["a", "b"] {
        let dir = tree.root().join("ext/skills").join(name);
        fs::create_dir_all(&dir).expect("a skill");
        fs::write(dir.join("SKILL.md"), format!("skill {name}")).expect("a file");
        skills.push(SourceSkill {
            dir,
            installed: format!("kit-{name}"),
        });
    }
    (tree, workspace, skills)
}

/// What a pass reported: the action and the path's last component.
fn run(
    workspace: &Path,
    src: Option<&[SourceSkill]>,
) -> Result<Vec<(Action, String)>, InstallError> {
    let mut events = Vec::new();
    let mut emit = |event: InitEvent| {
        if let InitEvent::RepoAction {
            repo,
            location,
            action,
            detail,
        } = event
        {
            assert_eq!((repo.as_str(), detail.as_str()), ("ext", ""));
            events.push((action, location.rsplit('/').next().unwrap().to_owned()));
        }
        Ok(())
    };
    let at = SkillTarget {
        root: workspace,
        prefix: "kit",
        owner: "ext",
    };
    install(
        &OsFiles,
        &OsFiles as &dyn WriteFiles,
        Vendor::Claude,
        src,
        &at,
        Some(&mut emit),
    )
    .expect("no termination")?;
    Ok(events)
}

fn skills(workspace: &Path) -> PathBuf {
    workspace.join(".claude/skills")
}

#[test]
fn a_first_run_links_relatively_and_a_second_run_changes_nothing() {
    let (_tree, workspace, src) = tree();
    let first = run(&workspace, Some(&src)).expect("installed");
    assert_eq!(
        first,
        [
            (Action::SkillCreated, "kit-a".to_owned()),
            (Action::SkillCreated, "kit-b".to_owned())
        ]
    );
    let link = skills(&workspace).join("kit-a");
    assert!(fs::read_link(&link).unwrap().is_relative());
    assert_eq!(
        fs::read_to_string(link.join("SKILL.md")).unwrap(),
        "skill a"
    );
    let before = fs::symlink_metadata(&link).unwrap().mtime_nsec();
    assert_eq!(run(&workspace, Some(&src)).unwrap(), []);
    assert_eq!(fs::symlink_metadata(&link).unwrap().mtime_nsec(), before);
}

#[test]
fn a_link_with_other_text_is_replaced() {
    let (_tree, workspace, src) = tree();
    fs::create_dir_all(skills(&workspace)).unwrap();
    symlink("elsewhere", skills(&workspace).join("kit-a")).unwrap();
    let events = run(&workspace, Some(&src)).unwrap();
    assert_eq!(events[0], (Action::SkillUpdated, "kit-a".to_owned()));
    assert_eq!(
        fs::read_to_string(skills(&workspace).join("kit-a/SKILL.md")).unwrap(),
        "skill a"
    );
    let names: Vec<_> = fs::read_dir(skills(&workspace)).unwrap().collect();
    assert_eq!(names.len(), 2, "no staging entry stays");
}

#[test]
fn a_real_directory_is_refused_and_nothing_after_it_changes() {
    let (_tree, workspace, src) = tree();
    let held = skills(&workspace).join("kit-a");
    fs::create_dir_all(&held).unwrap();
    fs::write(held.join("keep"), "mine").unwrap();
    symlink("gone", skills(&workspace).join("kit-old")).unwrap();
    let error = run(&workspace, Some(&src)).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "cannot create skill symlink kit-a: path exists and is not a symlink"
    );
    assert_eq!(fs::read_to_string(held.join("keep")).unwrap(), "mine");
    assert!(!skills(&workspace).join("kit-b").exists());
    assert!(fs::symlink_metadata(skills(&workspace).join("kit-old")).is_ok());
}

#[test]
fn owned_links_not_installed_are_pruned_and_the_rest_stays() {
    let (tree, workspace, src) = tree();
    let dir = skills(&workspace);
    fs::create_dir_all(&dir).unwrap();
    let live = tree.root().join("ext/live");
    fs::create_dir_all(&live).unwrap();
    symlink("nowhere", dir.join("kit-old")).unwrap();
    symlink(&live, dir.join("kit-gone")).unwrap();
    symlink("nowhere", dir.join("kit-x-a")).unwrap();
    symlink("nowhere", dir.join("other-a")).unwrap();
    fs::create_dir(dir.join("kit-dir")).unwrap();
    fs::write(dir.join("kit-note"), "").unwrap();
    let events = run(&workspace, Some(&src)).unwrap();
    let removed: Vec<_> = events
        .iter()
        .filter(|(action, _)| *action == Action::SkillRemoved)
        .map(|(_, name)| name.as_str())
        .collect();
    assert_eq!(removed, ["kit-gone", "kit-old", "kit-x-a"]);
    assert!(live.exists());
    for stays in ["kit-dir", "kit-note", "other-a"] {
        assert!(fs::symlink_metadata(dir.join(stays)).is_ok(), "{stays}");
    }
}

#[test]
fn the_bare_prefix_is_linked_as_itself() {
    let (_tree, workspace, mut src) = tree();
    src[0].installed = "kit".to_owned();
    run(&workspace, Some(&src)).unwrap();
    assert!(fs::symlink_metadata(skills(&workspace).join("kit")).is_ok());
}

#[test]
fn with_no_source_every_owned_link_goes_and_an_absent_directory_stays_absent() {
    let (_tree, workspace, _src) = tree();
    assert_eq!(run(&workspace, None).unwrap(), []);
    assert!(!skills(&workspace).exists());
    fs::create_dir_all(skills(&workspace)).unwrap();
    symlink("nowhere", skills(&workspace).join("kit-a")).unwrap();
    assert_eq!(
        run(&workspace, None).unwrap(),
        [(Action::SkillRemoved, "kit-a".to_owned())]
    );
}

#[test]
fn a_harness_directory_that_is_a_link_is_followed() {
    let (_tree, workspace, src) = tree();
    fs::create_dir_all(workspace.join(".claude/real")).unwrap();
    symlink("real", skills(&workspace)).unwrap();
    run(&workspace, Some(&src)).unwrap();
    assert!(fs::symlink_metadata(workspace.join(".claude/real/kit-a")).is_ok());
}

#[test]
fn a_moved_root_still_resolves_every_link() {
    let tree = TempTree::new().unwrap();
    let old = tree.root().join("old");
    let dir = old.join("ext/skills/a");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "x").unwrap();
    let src = [SourceSkill {
        dir,
        installed: "kit-a".to_owned(),
    }];
    let workspace = old.join("workspace");
    run(&workspace, Some(&src)).unwrap();
    let new = tree.root().join("new");
    fs::rename(&old, &new).unwrap();
    assert_eq!(
        fs::read_to_string(new.join("workspace/.claude/skills/kit-a/SKILL.md")).unwrap(),
        "x"
    );
}

#[test]
fn source_files_are_unchanged_by_any_run() {
    let (_tree, workspace, src) = tree();
    run(&workspace, Some(&src)).unwrap();
    run(&workspace, None).unwrap();
    run(&workspace, Some(&src)).unwrap();
    for skill in &src {
        let file = skill.dir.join("SKILL.md");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!("skill {}", skill.installed.trim_start_matches("kit-"))
        );
    }
}
