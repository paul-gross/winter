//! Workspace skill projection through bare reconciliation, inside isolated pinned fixtures.
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, symlink};

use serde_json::Value;
use winter_workspace_test_support::{CommitSpec, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const DIRS: [&str; 3] = [".claude/skills", ".codex/skills", ".opencode/skill"];
const BLOCK: &str = "winter-workspace/workspace-skills";

fn fixture(config: &str) -> TempTree {
    let tree = TempTree::new().unwrap();
    WorkspaceBuilder::new(&tree)
        .config(config)
        .root_repository("")
        .remote(
            "tools",
            vec![CommitSpec {
                message: "seed".into(),
                files: vec![("README".into(), b"fixture\n".to_vec())],
                ..CommitSpec::default()
            }],
        )
        .build()
        .unwrap();
    tree
}

fn skill(tree: &TempTree, root: &str, name: &str, body: &[u8]) {
    let dir = tree.workspace_dir().join(root).join(name);
    fs::create_dir_all(dir.join("assets/nested")).unwrap();
    fs::write(dir.join("SKILL.md"), body).unwrap();
    fs::write(dir.join("assets/nested/value"), b"asset\n").unwrap();
}

fn run(tree: &TempTree) -> Ended {
    InProcess::in_tree(tree, &["setup", "--json"]).run()
}

fn summaries(events: &[Value]) -> Vec<&Value> {
    events
        .iter()
        .filter(|event| event["action"] == "workspace_skills_installed")
        .collect()
}

fn assert_summary(events: &[Value], prefix: &str, count: usize) {
    let rows = summaries(events);
    assert_eq!(rows.len(), 1, "{events:?}");
    assert_eq!(rows[0]["repo"], "workspace");
    assert_eq!(rows[0]["detail"], format!("prefix={prefix} skills={count}"));
    assert!(!events.iter().any(|event| {
        event["action"]
            .as_str()
            .is_some_and(|action| action.starts_with("skill_"))
    }));
}

fn assert_projection(tree: &TempTree, prefix: &str, name: &str) {
    let workspace = tree.workspace_dir();
    for dir in DIRS {
        let dest = workspace.join(dir).join(format!("{prefix}-{name}"));
        let meta = fs::symlink_metadata(&dest).unwrap();
        if dir == ".opencode/skill" {
            assert!(meta.is_dir());
            assert!(
                fs::read_to_string(dest.join("SKILL.md"))
                    .unwrap()
                    .contains(&format!("name: {prefix}-{name}\n"))
            );
        } else {
            assert!(meta.is_symlink());
            assert!(fs::read_link(&dest).unwrap().is_relative());
        }
        assert_eq!(
            fs::read(dest.join("assets/nested/value")).unwrap(),
            b"asset\n"
        );
    }
}

#[test]
fn first_and_repeat_project_all_harnesses_without_touching_sources_or_metadata() {
    let tree = fixture("");
    for name in ["a", "b"] {
        skill(&tree, "skills", name, b"# Skill\n");
    }
    let workspace = tree.workspace_dir();
    let source = snapshot(&workspace.join("skills"));
    let first = run(&tree).events(0, "first projection");
    assert_summary(&first, "ws", 2);
    for name in ["a", "b"] {
        assert_projection(&tree, "ws", name);
    }
    let paths = [
        ".claude/skills/ws-a",
        ".codex/skills/ws-b",
        ".opencode/skill/ws-a",
        ".opencode/skill/ws-a/SKILL.md",
        ".opencode/skill/ws-a/assets/nested/value",
    ];
    let metadata = || {
        paths.map(|path| {
            let m = fs::symlink_metadata(workspace.join(path)).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec())
        })
    };
    let before = metadata();
    let repeat = run(&tree).events(0, "repeat projection");
    assert_summary(&repeat, "ws", 2);
    assert_eq!(metadata(), before);
    assert_eq!(snapshot(&workspace.join("skills")), source);
    let summary = first
        .iter()
        .position(|event| event["action"] == "workspace_skills_installed")
        .unwrap();
    let completed = first
        .iter()
        .position(|event| event["type"] == "target_completed" && event["target"] == "projects/")
        .unwrap();
    assert!(summary < completed);
    assert!(
        fs::read_to_string(workspace.join(".git/info/exclude"))
            .unwrap()
            .contains(BLOCK)
    );
}

#[test]
fn custom_source_and_prefix_work_under_every_adoption_mode_without_fallback() {
    for mode in ["none", "winter", "all"] {
        let tree = fixture(&format!(
            "prefix = 'custom'\nskills_dir = 'own'\nadopt_extensions = '{mode}'\n"
        ));
        skill(&tree, "own", "a", b"# Own\n");
        skill(&tree, "skills", "fallback", b"# Not selected\n");
        let events = run(&tree).events(0, mode);
        assert_summary(&events, "custom", 1);
        assert_projection(&tree, "custom", "a");
        for dir in DIRS {
            assert!(
                !tree
                    .workspace_dir()
                    .join(dir)
                    .join("custom-fallback")
                    .exists()
            );
        }
    }
}

#[test]
fn removed_skill_and_source_prune_only_owned_artifacts() {
    let tree = fixture("");
    for name in ["a", "b"] {
        skill(&tree, "skills", name, b"# Skill\n");
    }
    run(&tree).assert_success("baseline");
    let workspace = tree.workspace_dir();
    for dir in DIRS {
        fs::write(workspace.join(dir).join("other-note"), b"mine").unwrap();
    }
    fs::remove_dir_all(workspace.join("skills/b")).unwrap();
    assert_summary(&run(&tree).events(0, "remove b"), "ws", 1);
    for dir in DIRS {
        assert!(fs::symlink_metadata(workspace.join(dir).join("ws-b")).is_err());
    }
    fs::remove_dir_all(workspace.join("skills")).unwrap();
    let events = run(&tree).events(0, "remove root");
    assert!(summaries(&events).is_empty());
    for dir in DIRS {
        assert!(fs::symlink_metadata(workspace.join(dir).join("ws-a")).is_err());
        assert_eq!(
            fs::read(workspace.join(dir).join("other-note")).unwrap(),
            b"mine"
        );
    }
}

#[test]
fn absent_source_creates_no_harness_and_does_not_fall_back_to_claude() {
    let tree = fixture("");
    let events = run(&tree).events(0, "absent source");
    assert!(summaries(&events).is_empty());
    for dir in DIRS {
        assert!(!tree.workspace_dir().join(dir).exists());
    }
    skill(&tree, ".claude/skills", "local", b"# Local\n");
    let before = snapshot(&tree.workspace_dir().join(".claude"));
    run(&tree).assert_success("no extension fallback");
    assert_eq!(snapshot(&tree.workspace_dir().join(".claude")), before);
    assert!(!tree.workspace_dir().join(".codex").exists());
    assert!(!tree.workspace_dir().join(".opencode").exists());
}

const STANDALONE: &str = "\
[[standalone_repository]]
name = 'tools'
url = 'https://fixture.invalid/tools.git'
";

#[test]
fn guard_failures_precede_all_projection_and_pruning_and_allow_later_targets() {
    for body in [b"---\nname: forbidden\n---\n".as_slice(), &[0xff]] {
        for baseline in [false, true] {
            let tree = fixture(STANDALONE);
            skill(&tree, "skills", "a", b"# Good\n");
            let workspace = tree.workspace_dir();
            if baseline {
                run(&tree).assert_success("good baseline");
                fs::remove_dir_all(workspace.join("tools")).unwrap();
            }
            let before: Vec<_> = DIRS
                .iter()
                .map(|dir| snapshot(&workspace.join(dir)))
                .collect();
            let old_exclude =
                fs::read_to_string(workspace.join(".git/info/exclude")).unwrap_or_default();
            skill(&tree, "skills", "a", body);
            let events = run(&tree).events(1, "invalid source");
            let errors: Vec<_> = events
                .iter()
                .filter(|event| event["type"] == "repo_error")
                .collect();
            assert_eq!(errors.len(), 1, "{events:?}");
            assert_eq!(errors[0]["repo"], "workspace");
            assert!(errors[0].to_string().contains("SKILL.md"));
            assert!(summaries(&events).is_empty());
            assert!(events.iter().any(|event| {
                event["type"] == "target_completed"
                    && event["target"] == "projects/"
                    && event["success"] == false
            }));
            assert!(
                workspace.join("tools/README").exists(),
                "later checkout ran"
            );
            for (dir, before) in DIRS.iter().zip(before) {
                assert_eq!(snapshot(&workspace.join(dir)), before);
            }
            let after = fs::read_to_string(workspace.join(".git/info/exclude")).unwrap();
            assert_eq!(after.contains(BLOCK), baseline);
            if baseline {
                assert_eq!(after, old_exclude);
            }
        }
    }
}

#[test]
fn claude_conflict_preserves_destination_and_skips_later_harnesses() {
    let tree = fixture(STANDALONE);
    skill(&tree, "skills", "a", b"# Skill\n");
    let workspace = tree.workspace_dir();
    fs::create_dir_all(workspace.join(".claude/skills/ws-a")).unwrap();
    fs::write(workspace.join(".claude/skills/ws-a/keep"), b"mine").unwrap();
    let before = snapshot(&workspace.join(".claude"));
    let events = run(&tree).events(1, "destination conflict");
    assert!(events.iter().any(|event| {
        event["type"] == "repo_error"
            && event["repo"] == "workspace"
            && event.to_string().contains("ws-a")
    }));
    assert_eq!(snapshot(&workspace.join(".claude")), before);
    assert!(!workspace.join(".codex").exists());
    assert!(!workspace.join(".opencode").exists());
    assert!(workspace.join("tools/README").exists());
    assert!(summaries(&events).is_empty());
    assert!(
        !fs::read_to_string(workspace.join(".git/info/exclude"))
            .unwrap()
            .contains(BLOCK)
    );
}

#[test]
fn failed_project_does_not_suppress_workspace_projection() {
    let tree = fixture("[[project_repository]]\nname = 'broken'\n");
    skill(&tree, "skills", "a", b"# Skill\n");
    let events = run(&tree).events(1, "failed project");
    assert_summary(&events, "ws", 1);
    assert_projection(&tree, "ws", "a");
}

#[test]
fn exact_prefix_collision_refuses_before_any_changes() {
    let tree = fixture(&format!("prefix = 'same'\n{STANDALONE}prefix = 'same'\n"));
    skill(&tree, "skills", "a", b"# Skill\n");
    let before = snapshot(&tree.workspace_dir());
    let ending = run(&tree).wrote_nothing(1, "prefix collision");
    assert!(matches!(
        ending,
        winter_workspace_core::Termination::Config(_)
    ));
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

#[test]
fn configured_source_directory_symlink_is_followed() {
    let tree = fixture("skills_dir = 'selected'\n");
    skill(&tree, "own", "a", b"# Skill\n");
    symlink("own", tree.workspace_dir().join("selected")).unwrap();
    assert_summary(&run(&tree).events(0, "linked source"), "ws", 1);
    assert_projection(&tree, "ws", "a");
}

#[test]
fn failed_exclude_step_suppresses_summary_after_successful_projection() {
    let tree = fixture(
        "[[project_repository]]\nname = 'tools'\nurl = 'https://fixture.invalid/tools.git'\n\
         cmd = ['rm -f ../../.git/info/exclude; mkdir ../../.git/info/exclude']\n",
    );
    skill(&tree, "skills", "a", b"# Skill\n");
    let events = run(&tree).events(1, "exclude failure");
    assert_projection(&tree, "ws", "a");
    assert!(summaries(&events).is_empty());
    assert!(events.iter().any(|event| {
        event["type"] == "repo_error"
            && event["repo"] == "workspace"
            && event["error"]
                .as_str()
                .unwrap()
                .contains("workspace skills")
    }));
}

struct StopAtEvent {
    action: &'static str,
    stopped: bool,
    output: Vec<u8>,
}

impl Write for StopAtEvent {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let event: Value = serde_json::from_slice(bytes).expect("one JSON event per write");
        if event["action"] == self.action
            || (self.action == "repo_error" && event["type"] == "repo_error")
        {
            self.stopped = true;
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.output.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn summary_and_guard_error_sink_failures_stop_before_later_targets() {
    for (action, body) in [
        ("workspace_skills_installed", "# Skill\n"),
        ("repo_error", "---\nname: forbidden\n---\n"),
    ] {
        let tree = fixture(STANDALONE);
        skill(&tree, "skills", "a", body.as_bytes());
        let mut output = StopAtEvent {
            action,
            stopped: false,
            output: Vec::new(),
        };
        let ended = InProcess::in_tree(&tree, &["setup", "--json"]).run_with_stdout(&mut output);
        assert!(output.stopped, "reached {action}");
        assert!(matches!(
            ended.termination,
            winter_workspace_core::Termination::BrokenPipe
        ));
        assert_eq!(ended.stderr, "");
        assert!(!tree.workspace_dir().join("tools").exists());
        assert!(
            !String::from_utf8(output.output)
                .unwrap()
                .contains("target_completed")
        );
    }
}
