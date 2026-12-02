//! Installing and pruning the skill links of a Link harness, over a real tree.

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Action, InitEvent, InstallError, OsFiles, SkillTarget, SourceSkill, install_skills as install,
};
use winter_workspace_core::{Vendor, WriteFiles};
use winter_workspace_test_support::TempTree;

/// A tree with the workspace at `ws/` and two source skills under `ext/skills`.
fn tree() -> (TempTree, PathBuf, Vec<SourceSkill>) {
    let tree = TempTree::new().expect("a tree");
    let ws = tree.workspace_dir();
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
    (tree, ws, skills)
}

/// What a pass reported: the action and the path's last component.
fn run(ws: &Path, src: Option<&[SourceSkill]>) -> Result<Vec<(Action, String)>, InstallError> {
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
        root: ws,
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

fn skills(ws: &Path) -> PathBuf {
    ws.join(".claude/skills")
}

#[test]
fn a_first_run_links_relatively_and_a_second_run_changes_nothing() {
    let (_tree, ws, src) = tree();
    let first = run(&ws, Some(&src)).expect("installed");
    assert_eq!(
        first,
        [
            (Action::SkillCreated, "kit-a".to_owned()),
            (Action::SkillCreated, "kit-b".to_owned())
        ]
    );
    let link = skills(&ws).join("kit-a");
    assert!(fs::read_link(&link).unwrap().is_relative());
    assert_eq!(
        fs::read_to_string(link.join("SKILL.md")).unwrap(),
        "skill a"
    );
    let before = fs::symlink_metadata(&link).unwrap().mtime_nsec();
    assert_eq!(run(&ws, Some(&src)).unwrap(), []);
    assert_eq!(fs::symlink_metadata(&link).unwrap().mtime_nsec(), before);
}

#[test]
fn a_link_with_other_text_is_replaced() {
    let (_tree, ws, src) = tree();
    fs::create_dir_all(skills(&ws)).unwrap();
    symlink("elsewhere", skills(&ws).join("kit-a")).unwrap();
    let events = run(&ws, Some(&src)).unwrap();
    assert_eq!(events[0], (Action::SkillUpdated, "kit-a".to_owned()));
    assert_eq!(
        fs::read_to_string(skills(&ws).join("kit-a/SKILL.md")).unwrap(),
        "skill a"
    );
    let names: Vec<_> = fs::read_dir(skills(&ws)).unwrap().collect();
    assert_eq!(names.len(), 2, "no staging entry stays");
}

#[test]
fn a_real_directory_is_refused_and_nothing_after_it_changes() {
    let (_tree, ws, src) = tree();
    let held = skills(&ws).join("kit-a");
    fs::create_dir_all(&held).unwrap();
    fs::write(held.join("keep"), "mine").unwrap();
    symlink("gone", skills(&ws).join("kit-old")).unwrap();
    let error = run(&ws, Some(&src)).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "cannot create skill symlink kit-a: path exists and is not a symlink"
    );
    assert_eq!(fs::read_to_string(held.join("keep")).unwrap(), "mine");
    assert!(!skills(&ws).join("kit-b").exists());
    assert!(fs::symlink_metadata(skills(&ws).join("kit-old")).is_ok());
}

#[test]
fn owned_links_not_installed_are_pruned_and_the_rest_stays() {
    let (tree, ws, src) = tree();
    let dir = skills(&ws);
    fs::create_dir_all(&dir).unwrap();
    let live = tree.root().join("ext/live");
    fs::create_dir_all(&live).unwrap();
    symlink("nowhere", dir.join("kit-old")).unwrap();
    symlink(&live, dir.join("kit-gone")).unwrap();
    symlink("nowhere", dir.join("kit-x-a")).unwrap();
    symlink("nowhere", dir.join("other-a")).unwrap();
    fs::create_dir(dir.join("kit-dir")).unwrap();
    fs::write(dir.join("kit-note"), "").unwrap();
    let events = run(&ws, Some(&src)).unwrap();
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
    let (_tree, ws, mut src) = tree();
    src[0].installed = "kit".to_owned();
    run(&ws, Some(&src)).unwrap();
    assert!(fs::symlink_metadata(skills(&ws).join("kit")).is_ok());
}

#[test]
fn with_no_source_every_owned_link_goes_and_an_absent_directory_stays_absent() {
    let (_tree, ws, _src) = tree();
    assert_eq!(run(&ws, None).unwrap(), []);
    assert!(!skills(&ws).exists());
    fs::create_dir_all(skills(&ws)).unwrap();
    symlink("nowhere", skills(&ws).join("kit-a")).unwrap();
    assert_eq!(
        run(&ws, None).unwrap(),
        [(Action::SkillRemoved, "kit-a".to_owned())]
    );
}

#[test]
fn a_harness_directory_that_is_a_link_is_followed() {
    let (_tree, ws, src) = tree();
    fs::create_dir_all(ws.join(".claude/real")).unwrap();
    symlink("real", skills(&ws)).unwrap();
    run(&ws, Some(&src)).unwrap();
    assert!(fs::symlink_metadata(ws.join(".claude/real/kit-a")).is_ok());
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
    let ws = old.join("ws");
    run(&ws, Some(&src)).unwrap();
    let new = tree.root().join("new");
    fs::rename(&old, &new).unwrap();
    assert_eq!(
        fs::read_to_string(new.join("ws/.claude/skills/kit-a/SKILL.md")).unwrap(),
        "x"
    );
}

#[test]
fn source_files_are_unchanged_by_any_run() {
    let (_tree, ws, src) = tree();
    run(&ws, Some(&src)).unwrap();
    run(&ws, None).unwrap();
    run(&ws, Some(&src)).unwrap();
    for skill in &src {
        let file = skill.dir.join("SKILL.md");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!("skill {}", skill.installed.trim_start_matches("kit-"))
        );
    }
}
