//! Skill drift inspection over real fixture workspaces.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    DriftError, OsFiles, SkillDrift, SkillIssue, SkillScope, Vendor, load_workspace,
    resolve_extensions, skill_drift,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, set_mode, snapshot};

const SOURCE: &str = "---\nname: a\n---\nbody\n";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Lays out one source skill `a` under `source` and installs it as `installed` on each harness of `root`.
fn install_all(root: &Path, source: &str, installed: &str) {
    write(&root.join(source).join("a/SKILL.md"), SOURCE);
    write(&root.join(source).join("a/asset.txt"), "x");
    for dir in [".claude/skills", ".codex/skills"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        symlink(format!("../../{source}/a"), root.join(dir).join(installed)).unwrap();
    }
    let copy = root.join(".opencode/skill").join(installed);
    write(
        &copy.join("SKILL.md"),
        &format!("---\nname: {installed}\n---\nbody\n"),
    );
    write(&copy.join("asset.txt"), "x");
}

struct Fixture {
    _tree: TempTree,
    root: PathBuf,
}

fn fixture(config: &str) -> Fixture {
    let tree = TempTree::new().unwrap();
    let root = WorkspaceBuilder::new(&tree)
        .config(&format!(
            "{config}\n[[project_repository]]\nname = \"kit\"\n"
        ))
        .file("projects/kit/winter-ext.toml", b"prefix = \"kit\"\n")
        .build()
        .unwrap()
        .root;
    install_all(&root, "skills", "ws-a");
    install_all(&root, "projects/kit/skills", "kit-a");
    Fixture { _tree: tree, root }
}

fn drift(root: &Path) -> (Vec<SkillDrift>, Vec<DriftError>) {
    let workspace = load_workspace(&OsFiles, root).unwrap();
    let set = resolve_extensions(&OsFiles, &workspace);
    skill_drift(&OsFiles, &workspace, &set)
}

fn of(all: &[SkillDrift], vendor: Vendor, scope: SkillScope) -> &SkillDrift {
    all.iter()
        .find(|d| d.vendor == vendor && d.scope == scope)
        .unwrap()
}

fn issues(root: &Path, vendor: Vendor, scope: SkillScope) -> Vec<SkillIssue> {
    of(&drift(root).0, vendor, scope).issues.clone()
}

const WORKSPACE: SkillScope = SkillScope::Workspace;
const EXT: SkillScope = SkillScope::Extensions;

#[test]
fn as_laid_out_every_harness_is_in_sync() {
    let f = fixture("");
    let (all, errors) = drift(&f.root);
    assert!(errors.is_empty());
    assert_eq!(all.len(), 6);
    for d in &all {
        assert_eq!(
            (d.expected, d.issues.as_slice()),
            (1, [].as_slice()),
            "{d:?}"
        );
    }
}

#[test]
fn a_removed_link_is_missing_and_a_link_without_source_is_orphaned() {
    let f = fixture("");
    fs::remove_file(f.root.join(".claude/skills/ws-a")).unwrap();
    symlink("../../skills/z", f.root.join(".claude/skills/ws-z")).unwrap();
    assert_eq!(
        issues(&f.root, Vendor::Claude, WORKSPACE),
        [
            SkillIssue::Missing("ws-a".into()),
            SkillIssue::Orphaned("ws-z".into())
        ]
    );
}

#[test]
fn link_entries_are_checked_for_what_they_are_and_where_they_lead() {
    let f = fixture("");
    let codex = f.root.join(".codex/skills");
    fs::remove_file(codex.join("kit-a")).unwrap();
    fs::create_dir(codex.join("kit-a")).unwrap();
    assert_eq!(
        issues(&f.root, Vendor::Codex, EXT),
        [SkillIssue::NotLink("kit-a".into())]
    );
    fs::remove_dir(codex.join("kit-a")).unwrap();
    symlink("../../nowhere", codex.join("kit-a")).unwrap();
    assert_eq!(
        issues(&f.root, Vendor::Codex, EXT),
        [SkillIssue::Dangling("kit-a".into())]
    );
    // A link whose source lost its SKILL.md; the skill the link names still has a live source.
    fs::remove_file(codex.join("kit-a")).unwrap();
    write(&f.root.join("projects/kit/skills/old/asset.txt"), "x");
    symlink("../../projects/kit/skills/old", codex.join("kit-a")).unwrap();
    assert_eq!(
        issues(&f.root, Vendor::Codex, EXT),
        [SkillIssue::SourceGone("kit-a".into())]
    );
    // Only resolution is checked: another existing skill directory is healthy.
    fs::remove_file(codex.join("kit-a")).unwrap();
    symlink("../../skills/a", codex.join("kit-a")).unwrap();
    assert_eq!(issues(&f.root, Vendor::Codex, EXT), []);
}

#[test]
fn a_changed_source_asset_makes_the_copy_stale_and_a_dangling_copy_missing() {
    let f = fixture("");
    write(&f.root.join("skills/a/asset.txt"), "changed");
    assert_eq!(
        issues(&f.root, Vendor::Opencode, WORKSPACE),
        [SkillIssue::CopyStale("ws-a".into())]
    );
    let copy = f.root.join(".opencode/skill/ws-a");
    fs::remove_dir_all(&copy).unwrap();
    assert_eq!(
        issues(&f.root, Vendor::Opencode, WORKSPACE),
        [SkillIssue::Missing("ws-a".into())]
    );
    symlink("../../nowhere", &copy).unwrap();
    assert_eq!(
        issues(&f.root, Vendor::Opencode, WORKSPACE),
        [SkillIssue::CopyMissing("ws-a".into())]
    );
}

#[test]
fn a_skill_installed_as_the_bare_prefix_is_missing_as_prefix_dash_prefix() {
    let f = fixture("");
    let source = f.root.join("projects/kit/skills");
    fs::rename(source.join("a"), source.join("kit")).unwrap();
    fs::remove_file(f.root.join(".claude/skills/kit-a")).unwrap();
    symlink(
        "../../projects/kit/skills/kit",
        f.root.join(".claude/skills/kit"),
    )
    .unwrap();
    assert_eq!(
        issues(&f.root, Vendor::Claude, EXT),
        [SkillIssue::Missing("kit-kit".into())]
    );
}

#[test]
fn under_none_extension_drift_is_empty_and_workspace_drift_is_reported() {
    let f = fixture("adopt_extensions = \"none\"\n");
    fs::remove_file(f.root.join(".claude/skills/ws-a")).unwrap();
    let (all, _) = drift(&f.root);
    assert_eq!(all.len(), 3);
    assert!(all.iter().all(|d| d.scope == WORKSPACE));
    assert_eq!(all[0].issues, [SkillIssue::Missing("ws-a".into())]);
}

#[test]
fn with_every_manifest_failing_workspace_skills_are_orphaned_in_the_extension_scope() {
    let f = fixture("");
    write(&f.root.join("projects/kit/winter-ext.toml"), "prefix = 3\n");
    let (all, errors) = drift(&f.root);
    assert!(errors.is_empty());
    for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
        let d = of(&all, vendor, EXT);
        assert_eq!(d.expected, 0);
        assert_eq!(
            d.issues,
            [
                SkillIssue::Orphaned("kit-a".into()),
                SkillIssue::Orphaned("ws-a".into())
            ]
        );
    }
}

#[test]
fn a_skills_dir_that_is_not_a_string_contributes_nothing() {
    let f = fixture("");
    write(
        &f.root.join("projects/kit/winter-ext.toml"),
        "prefix = \"kit\"\nskills_dir = 3\n",
    );
    let (all, errors) = drift(&f.root);
    assert_eq!(
        errors,
        [DriftError::SkillsDirType {
            extension: "kit".into()
        }]
    );
    assert_eq!(of(&all, Vendor::Claude, EXT).expected, 0);
}

#[test]
fn a_source_that_is_not_utf8_gives_an_error_and_no_issue() {
    let f = fixture("");
    fs::write(f.root.join("skills/a/SKILL.md"), [0xff, 0xfe]).unwrap();
    let (all, errors) = drift(&f.root);
    assert_eq!(
        errors,
        [DriftError::SkillNotUtf8 {
            path: f.root.join("skills/a/SKILL.md")
        }]
    );
    assert_eq!(of(&all, Vendor::Opencode, WORKSPACE).issues, []);
}

#[test]
fn a_copy_that_cannot_be_listed_gives_an_error_and_no_issue() {
    let f = fixture("");
    let copy = f.root.join(".opencode/skill/ws-a");
    set_mode(&copy, 0);
    let unreadable = fs::read_dir(&copy).is_err();
    let (all, errors) = drift(&f.root);
    set_mode(&copy, 0o755);
    if !unreadable {
        return; // running with privileges that ignore modes
    }
    assert_eq!(errors, [DriftError::SkillUnreadable { path: copy }]);
    assert_eq!(of(&all, Vendor::Opencode, WORKSPACE).issues, []);
}

#[test]
fn inspection_leaves_the_workspace_unchanged() {
    let f = fixture("");
    fs::remove_file(f.root.join(".claude/skills/ws-a")).unwrap();
    write(&f.root.join("skills/a/asset.txt"), "changed");
    let before = snapshot(&f.root);
    let times = |p: &str| fs::metadata(f.root.join(p)).unwrap().modified().unwrap();
    let stamp = times("skills/a/asset.txt");
    let _ = drift(&f.root);
    assert_eq!(snapshot(&f.root), before);
    assert_eq!(times("skills/a/asset.txt"), stamp);
}
