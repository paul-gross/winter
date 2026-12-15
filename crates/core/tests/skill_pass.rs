//! Projecting one extension's skills onto every harness, over a real tree.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Action, AdoptExtensions, ConfigValue, Extension, ExtensionKind, ExtensionManifest, InitEvent,
    Membership, OsFiles, PassOutcome, ValueType, project_skills,
};
use winter_workspace_test_support::{TempTree, set_mode};

const DIRS: [&str; 3] = [".claude/skills", ".codex/skills", ".opencode/skill"];

/// A workspace holding the checkout of the extension `ext`, whose manifest's prefix is `kit`.
struct Pass {
    _tree: TempTree,
    workspace: PathBuf,
    source: PathBuf,
}

impl Pass {
    fn new() -> Self {
        let tree = TempTree::new().unwrap();
        let workspace = tree.workspace_dir();
        let source = workspace.join("standalone/ext");
        fs::create_dir_all(&source).unwrap();
        Pass {
            _tree: tree,
            workspace,
            source,
        }
    }

    fn skill(&self, relative: &str, text: &[u8]) -> &Self {
        let dir = self.source.join(relative);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), text).unwrap();
        self
    }

    fn run(
        &self,
        mode: AdoptExtensions,
        skills_dir: Option<Result<String, ConfigValue>>,
    ) -> (PassOutcome, Vec<InitEvent>) {
        let e = Extension {
            name: "ext".to_owned(),
            kind: ExtensionKind::Standalone,
            membership: Membership::Adopted,
            manifest: true,
            source: self.source.clone(),
            prefix: None,
            load: None,
            entry: None,
            config_dir: self.workspace.join(".winter/config/ext"),
        };
        let m = ExtensionManifest {
            prefix: "kit".to_owned(),
            skills_dir,
            agents_dir: None,
            hooks: Vec::new(),
            legacy_service_registration: false,
            doctor: None,
            lint: Vec::new(),
            requires: Vec::new(),
            description: None,
            load: None,
            exclude_paths: Vec::new(),
            exclude_space_kinds: Vec::new(),
        };
        let mut events = Vec::new();
        let outcome = project_skills(
            &OsFiles,
            &OsFiles,
            &self.workspace,
            mode,
            &e,
            &m,
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .unwrap_or_else(|_| panic!("the sink refused"));
        (outcome, events)
    }

    fn listed(&self, dir: &str) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.workspace.join(dir)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Asserts that each harness's skill directory holds `names` alone.
    fn holds(&self, names: &[&str]) {
        for dir in DIRS {
            assert_eq!(self.listed(dir), names, "{dir}");
        }
    }

    /// Asserts that no harness's skill directory exists.
    fn holds_no_directory(&self) {
        for dir in DIRS {
            assert!(!self.workspace.join(dir).exists(), "{dir}");
        }
    }

    /// An owned link in each Link harness and an owned copy in the Copy one, all named `name`.
    fn holding_owned(&self, name: &str) {
        for dir in &DIRS[..2] {
            fs::create_dir_all(self.workspace.join(dir)).unwrap();
            symlink("nowhere", self.workspace.join(dir).join(name)).unwrap();
        }
        let copy = self.workspace.join(DIRS[2]).join(name);
        fs::create_dir_all(&copy).unwrap();
        fs::write(copy.join("SKILL.md"), "").unwrap();
    }
}

fn errors(events: &[InitEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            InitEvent::RepoError { repo, error } => {
                assert_eq!(repo, "ext");
                Some(error.as_str())
            }
            _ => None,
        })
        .collect()
}

fn actions(events: &[InitEvent]) -> Vec<(Action, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            InitEvent::RepoAction {
                repo,
                location,
                action,
                ..
            } => {
                assert_eq!(repo, "ext");
                Some((*action, location.clone()))
            }
            _ => None,
        })
        .collect()
}

fn own(dir: &str) -> Option<Result<String, ConfigValue>> {
    Some(Ok(dir.to_owned()))
}

#[test]
fn the_skills_directory_wins_over_the_claude_one() {
    let pass = Pass::new();
    pass.skill("skills/a", b"").skill(".claude/skills/b", b"");
    let (outcome, _) = pass.run(AdoptExtensions::Winter, None);
    assert_eq!(outcome, PassOutcome::Done);
    pass.holds(&["kit-a"]);
}

#[test]
fn the_claude_skills_directory_is_the_fallback() {
    let pass = Pass::new();
    pass.skill(".claude/skills/b", b"");
    let (outcome, _) = pass.run(AdoptExtensions::Winter, None);
    assert_eq!(outcome, PassOutcome::Done);
    pass.holds(&["kit-b"]);
}

#[test]
fn an_absent_declared_directory_projects_nothing_and_prunes_every_owned_entry() {
    let pass = Pass::new();
    pass.skill("skills/a", b"");
    pass.holding_owned("kit-old");
    let (outcome, events) = pass.run(AdoptExtensions::Winter, own("own"));
    assert_eq!(outcome, PassOutcome::Done);
    pass.holds(&[]);
    assert_eq!(
        actions(&events),
        DIRS.map(|dir| {
            let path = pass.workspace.join(dir).join("kit-old");
            (Action::SkillRemoved, path.display().to_string())
        })
    );
}

#[test]
fn a_skills_dir_that_is_not_a_string_abandons_before_any_harness_directory() {
    let pass = Pass::new();
    pass.skill("skills/a", b"");
    let three = Err(ConfigValue {
        text: "3".to_owned(),
        found: ValueType::Integer,
    });
    let (outcome, events) = pass.run(AdoptExtensions::Winter, Some(three));
    assert_eq!(outcome, PassOutcome::Abandoned);
    assert_eq!(events.len(), 1);
    assert_eq!(
        errors(&events),
        ["skills_dir must be a string, found integer"]
    );
    pass.holds_no_directory();
}

#[test]
fn a_skills_root_that_cannot_be_listed_fails_before_any_harness_directory() {
    let pass = Pass::new();
    pass.skill("skills/a", b"");
    let root = pass.source.join("skills");
    set_mode(&root, 0o000);
    let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
    set_mode(&root, 0o755);
    assert_eq!(outcome, PassOutcome::Failed);
    assert_eq!(events.len(), 1);
    let [error] = errors(&events)[..] else {
        panic!("not one error");
    };
    assert!(
        error.starts_with(&format!("{} — ", root.display())),
        "{error}"
    );
    pass.holds_no_directory();
}

#[test]
fn a_name_set_under_winter_fails_with_nothing_projected_or_pruned() {
    let pass = Pass::new();
    pass.skill("skills/a", b"---\nname: other\n---\n");
    fs::create_dir_all(pass.workspace.join(".claude/skills")).unwrap();
    symlink("nowhere", pass.workspace.join(".claude/skills/kit-old")).unwrap();
    let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
    assert_eq!(outcome, PassOutcome::Failed);
    assert_eq!(events.len(), 1);
    let [error] = errors(&events)[..] else {
        panic!("not one error");
    };
    let offender = pass.source.join("skills/a/SKILL.md");
    assert!(
        error.contains(&format!("{} sets `name: other`", offender.display())),
        "{error}"
    );
    assert_eq!(pass.listed(".claude/skills"), ["kit-old"]);
    assert!(!pass.workspace.join(".codex/skills").exists());
    assert!(!pass.workspace.join(".opencode/skill").exists());
}

#[test]
fn a_name_set_under_all_warns_and_projects_every_skill() {
    let pass = Pass::new();
    pass.skill("skills/a", b"---\nname: other\n---\n")
        .skill("skills/b", b"");
    let (outcome, events) = pass.run(AdoptExtensions::All, None);
    assert_eq!(outcome, PassOutcome::Done);
    assert_eq!(errors(&events), Vec::<&str>::new());
    let warnings: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            InitEvent::RepoAction {
                action: Action::ExtensionWarning,
                location,
                detail,
                ..
            } => Some((location.clone(), detail.clone())),
            _ => None,
        })
        .collect();
    let [(location, detail)] = &warnings[..] else {
        panic!("not one warning: {warnings:?}");
    };
    assert_eq!(location, &pass.source.display().to_string());
    assert!(
        detail.contains("skills/a/SKILL.md sets `name: other`"),
        "{detail}"
    );
    pass.holds(&["kit-a", "kit-b"]);
}

#[test]
fn a_skill_file_that_is_not_utf8_abandons() {
    let pass = Pass::new();
    pass.skill("skills/a", b"---\nname: \xff\n---\n");
    let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
    assert_eq!(outcome, PassOutcome::Abandoned);
    assert_eq!(events.len(), 1);
    assert_eq!(errors(&events).len(), 1);
    pass.holds_no_directory();
}

#[test]
fn a_refused_destination_fails_and_leaves_the_later_harnesses_unvisited() {
    let pass = Pass::new();
    pass.skill("skills/a", b"");
    fs::create_dir_all(pass.workspace.join(".codex/skills/kit-a")).unwrap();
    let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
    assert_eq!(outcome, PassOutcome::Failed);
    assert_eq!(
        errors(&events),
        ["cannot create skill symlink kit-a: path exists and is not a symlink"]
    );
    let link = pass.workspace.join(".claude/skills/kit-a");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../../standalone/ext/skills/a")
    );
    assert_eq!(
        actions(&events),
        [(Action::SkillCreated, link.display().to_string())]
    );
    assert!(!pass.workspace.join(".opencode/skill").exists());
}

#[test]
fn a_harness_directory_that_cannot_be_created_fails_naming_it() {
    let pass = Pass::new();
    pass.skill("skills/a", b"");
    fs::create_dir_all(pass.workspace.join(".claude")).unwrap();
    fs::write(pass.workspace.join(".claude/skills"), "").unwrap();
    let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
    assert_eq!(outcome, PassOutcome::Failed);
    let [error] = errors(&events)[..] else {
        panic!("not one error");
    };
    let dir = pass.workspace.join(".claude/skills");
    assert!(
        error.starts_with(&format!("{} — ", dir.display())),
        "{error}"
    );
    assert!(!pass.workspace.join(".codex/skills").exists());
}

#[test]
fn a_clean_run_creates_each_skill_on_each_harness_in_order() {
    let pass = Pass::new();
    pass.skill("skills/a", b"").skill("skills/b", b"");
    let (outcome, events) = pass.run(AdoptExtensions::Winter, None);
    assert_eq!(outcome, PassOutcome::Done);
    let wanted: Vec<_> = DIRS
        .iter()
        .flat_map(|dir| ["kit-a", "kit-b"].map(|name| pass.workspace.join(dir).join(name)))
        .map(|path| (Action::SkillCreated, path.display().to_string()))
        .collect();
    assert_eq!(events.len(), wanted.len());
    assert_eq!(actions(&events), wanted);
}
