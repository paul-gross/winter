//! Competing built binaries publish whole workspace skills and converge on repair.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use serde_json::Value;
use winter_workspace_test_support::{
    CommitSpec, Exit, Found, Invocation, Observation, TempTree, WorkspaceBuilder, invoke, snapshot,
};

fn invocation(tree: &TempTree, participant: &str, round: usize) -> Invocation {
    let mut call = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
    call.args = ["ws", "init", "--json"].map(Into::into).into();
    call.env.set("WINTER_TEST_PARTICIPANT", participant);
    call.env.set("WINTER_TEST_ROUND", &round.to_string());
    call
}

// Context identifies a candidate failure site; it does not by itself prove which
// competing operation caused it. The deterministic component fixtures establish
// the prune mechanism; manual acceptance still needs per-failure causal evidence.
fn projection_race_site(error: &str, root: &Path) -> bool {
    let directory = root.join(".opencode/skill");
    let staging = |path: &Path| {
        path.parent() == Some(directory.as_path())
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.strip_prefix("ws-.winter-staging-")
                        .is_some_and(|suffix| {
                            suffix.len() == 16
                                && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                })
    };
    let published = |path: &Path| path == directory.join("ws-a") || path == directory.join("ws-b");
    let Some((context, cause)) = error.split_once(": ") else {
        return false;
    };
    let missing = "No such file or directory (os error 2)";
    if let Some(paths) = context.strip_prefix("skill link symlink ") {
        let Some((from, to)) = paths.split_once(" to ") else {
            return false;
        };
        return cause == "File exists (os error 17)"
            && ["a", "b"].iter().any(|name| {
                from == format!("../../skills/{name}")
                    && [".claude/skills", ".codex/skills"].iter().any(|harness| {
                        Path::new(to) == root.join(harness).join(format!("ws-{name}"))
                    })
            });
    }
    if let Some(path) = context.strip_prefix("update staged skill ") {
        let path = Path::new(path);
        return cause == missing
            && path.file_name().is_some_and(|name| name == "SKILL.md")
            && path.parent().is_some_and(staging);
    }
    if let Some(copy) = context.strip_prefix("copy skill tree ") {
        let Some((from, to)) = copy.split_once(" to ") else {
            return false;
        };
        let to = Path::new(to);
        if !staging(to)
            || !["a", "b"]
                .iter()
                .any(|name| Path::new(from) == root.join("skills").join(name))
        {
            return false;
        }
        let Some((operation_path, errno)) = cause.split_once(": ") else {
            return false;
        };
        return errno == missing
            && [
                "create_dir ",
                "open directory ",
                "create_new ",
                "set_permissions ",
            ]
            .iter()
            .any(|operation| {
                operation_path.strip_prefix(operation).is_some_and(|path| {
                    Path::new(path).strip_prefix(to).is_ok_and(|relative| {
                        relative
                            .components()
                            .all(|part| matches!(part, std::path::Component::Normal(_)))
                    })
                })
            });
    }
    for operation in ["rename_new ", "rename ", "exchange ", "rename aside "] {
        if let Some(paths) = context.strip_prefix(operation) {
            let Some((from, to)) = paths.split_once(" to ") else {
                return false;
            };
            let (from, to) = (Path::new(from), Path::new(to));
            let paths_match = if operation == "rename aside " {
                published(from) && staging(to)
            } else {
                staging(from) && published(to)
            };
            return paths_match
                && (cause == missing
                    || (operation != "exchange "
                        && matches!(
                            cause,
                            "File exists (os error 17)" | "Directory not empty (os error 39)"
                        )));
        }
    }
    if let Some(path) = context.strip_prefix("cannot read ") {
        return cause == missing
            && ["ws-a", "ws-b"].iter().any(|name| {
                Path::new(path)
                    .strip_prefix(directory.join(name))
                    .is_ok_and(|relative| {
                        relative
                            .components()
                            .all(|part| matches!(part, std::path::Component::Normal(_)))
                    })
            });
    }
    false
}

#[test]
fn race_site_classifier_rejects_unqualified_and_unrelated_io_failures() {
    let tree = TempTree::new().expect("isolated tree");
    let root = tree.workspace_dir();
    let stage = root.join(".opencode/skill/ws-.winter-staging-0123456789abcdef");
    let source = root.join("skills/a");
    let missing = "No such file or directory (os error 2)";
    for error in [
        missing.to_owned(),
        "File exists (os error 17)".into(),
        "Directory not empty (os error 39)".into(),
        format!(
            "update staged skill {}/SKILL.md: Input/output error (os error 5)",
            stage.display()
        ),
        format!(
            "copy skill tree {} to {}: {missing}",
            source.display(),
            stage.display()
        ),
        format!(
            "copy skill tree {} to {}: open file {}/SKILL.md: {missing}",
            source.display(),
            stage.display(),
            source.display()
        ),
        format!(
            "update staged skill {}/SKILL.md: {missing}",
            source.display()
        ),
        format!(
            "skill link symlink ../../skills/other to {}/.claude/skills/ws-a: File exists (os error 17)",
            root.display()
        ),
        format!(
            "skill link symlink ../../skills/a to {}/.claude/skills/ws-b: File exists (os error 17)",
            root.display()
        ),
        format!(
            "skill link symlink ../../skills/a to {}/.claude/skills/ws-a: {missing}",
            root.display()
        ),
    ] {
        assert!(!projection_race_site(&error, &root), "{error}");
    }
    for error in [
        format!(
            "update staged skill {}/SKILL.md: {missing}",
            stage.display()
        ),
        format!(
            "copy skill tree {} to {}: create_new {}/SKILL.md: {missing}",
            source.display(),
            stage.display(),
            stage.display()
        ),
        format!(
            "rename_new {} to {}/.opencode/skill/ws-a: File exists (os error 17)",
            stage.display(),
            root.display()
        ),
        format!(
            "exchange {} to {}/.opencode/skill/ws-a: {missing}",
            stage.display(),
            root.display()
        ),
        format!(
            "skill link symlink ../../skills/a to {}/.claude/skills/ws-a: File exists (os error 17)",
            root.display()
        ),
    ] {
        assert!(projection_race_site(&error, &root), "{error}");
    }
}

fn outcome(observed: &Observation, races: bool, root: &Path) {
    assert!(observed.stderr.is_empty(), "{observed:?}");
    let events: Vec<Value> = String::from_utf8_lossy(&observed.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("a whole JSON event"))
        .collect();
    let errors: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "repo_error")
        .collect();
    for event in &errors {
        assert!(races, "repair must succeed: {observed:?}");
        assert_eq!(event["repo"], "workspace", "{observed:?}");
        let error = event["error"].as_str().expect("error text");
        assert!(
            projection_race_site(error, root),
            "not a qualified projection failure site: {observed:?}"
        );
    }
    // This fixture bounds possible failure sites while checking whole publication
    // and repair. It witnesses overlapping commands, not what removed a particular
    // stage: manual verification must correlate each failed process with causal
    // evidence independently. Accepting this site is not proof of a pruning race.
    assert_eq!(
        observed.exit,
        Exit::Code(if errors.is_empty() { 0 } else { 1 }),
        "{observed:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["action"] == "workspace_skills_installed")
            .count(),
        usize::from(errors.is_empty()),
        "{observed:?}"
    );
    assert!(events.iter().all(|event| {
        !event["action"]
            .as_str()
            .is_some_and(|action| action.starts_with("skill_"))
    }));
}

fn expected(source: &Path, name: &str) -> BTreeMap<PathBuf, Found> {
    // These fixtures have plain LF bodies without frontmatter or symbolic links.
    // Compare every path and byte, with only the SKILL.md transform that the shared
    // tree hash applies to a source. This is stronger than comparing digest strings.
    let mut entries = snapshot(source);
    let body = fs::read_to_string(source.join("SKILL.md")).expect("source body");
    entries.insert(
        "SKILL.md".into(),
        Found::File(format!("---\nname: ws-{name}\n---\n\n{body}").into_bytes()),
    );
    entries
}

#[test]
fn concurrent_workspace_skill_rounds_publish_whole_copies_and_repair() {
    let tree = TempTree::new().expect("isolated tree");
    let barrier = tree.root().join("bin/projection-barrier");
    tree.executable(
        &barrier,
        &format!(
            r#"#!/bin/sh
if [ "$WINTER_TEST_PARTICIPANT" = repair ]; then exit 0; fi
calls='{calls}'
: > "$calls/$WINTER_TEST_ROUND.$WINTER_TEST_PARTICIPANT.ready"
while [ ! -f "$calls/$WINTER_TEST_ROUND.first.ready" ] ||
      [ ! -f "$calls/$WINTER_TEST_ROUND.second.ready" ]; do
    sleep 0.01
done
: > "$calls/$WINTER_TEST_ROUND.$WINTER_TEST_PARTICIPANT.overlapped"
"#,
            calls = tree.root().join("calls").display()
        ),
    )
    .expect("bounded invocation's barrier script");
    WorkspaceBuilder::new(&tree)
        .config(&format!(
            r#"[[project_repository]]
name = "api"
url = "https://fixture.invalid/api.git"
cmd = ["{}"]
"#,
            barrier.display()
        ))
        .remote(
            "api",
            vec![CommitSpec {
                message: "seed".into(),
                files: vec![("README".into(), b"fixture\n".to_vec())],
                ..CommitSpec::default()
            }],
        )
        .project("api")
        .root_repository("")
        .build()
        .expect("pre-existing checkout");
    // Reconcile identity/excludes before racing: no clone or Git mutation race
    // should mask the projection outcome.
    let warm = invoke(invocation(&tree, "repair", 0)).expect("warm invocation");
    assert_eq!(warm.exit, Exit::Code(0), "{warm:?}");
    assert!(warm.stderr.is_empty(), "{warm:?}");
    let root = tree.workspace_dir();
    let mut previous = BTreeMap::new();
    for round in 1..=4 {
        for name in ["a", "b"] {
            let source = root.join(format!("skills/{name}"));
            fs::create_dir_all(source.join("assets/nested")).expect("source directory");
            fs::write(
                source.join("SKILL.md"),
                format!("# {name}, round {round}\n"),
            )
            .expect("source body");
            for asset in 0..16 {
                fs::write(
                    source.join(format!("assets/nested/{asset}.bin")),
                    vec![round as u8; 64 * 1024],
                )
                .expect("source asset");
            }
        }
        let source_before = snapshot(&root.join("skills"));
        // Both processes reach the project cmd before either can leave it for
        // workspace projection. Readiness files, not launch-time sleeps, prove
        // overlap. invoke owns deadlines and group cleanup, including failures.
        let (first, second) = thread::scope(|scope| {
            let first = scope.spawn(|| invoke(invocation(&tree, "first", round)));
            let second = scope.spawn(|| invoke(invocation(&tree, "second", round)));
            (first.join(), second.join())
        });
        // Join both before any assertion or source edit.
        let first = first.expect("first worker").expect("first bounded process");
        let second = second
            .expect("second worker")
            .expect("second bounded process");
        outcome(&first, true, &root);
        outcome(&second, true, &root);
        for participant in ["first", "second"] {
            assert!(
                tree.root()
                    .join(format!("calls/{round}.{participant}.overlapped"))
                    .is_file(),
                "both binaries must witness the barrier"
            );
        }
        for name in ["a", "b"] {
            let copy = root.join(format!(".opencode/skill/ws-{name}"));
            let current = expected(&root.join(format!("skills/{name}")), name);
            if copy.exists() {
                assert!(!copy.is_symlink(), "published copy, not source link");
                let found = snapshot(&copy);
                assert!(
                    found == current || previous.get(name) == Some(&found),
                    "round {round}: published {name} is neither whole generation; paths: {:?}; first: {first:?}; second: {second:?}",
                    found.keys().collect::<Vec<_>>()
                );
            }
        }
        let repair = invoke(invocation(&tree, "repair", round)).expect("bounded repair");
        outcome(&repair, false, &root);
        for name in ["a", "b"] {
            let current = expected(&root.join(format!("skills/{name}")), name);
            assert_eq!(
                snapshot(&root.join(format!(".opencode/skill/ws-{name}"))),
                current,
                "repair converges on source plus transform"
            );
            previous.insert(name, current);
            for harness in [".claude/skills", ".codex/skills"] {
                assert_eq!(
                    fs::read_link(root.join(format!("{harness}/ws-{name}"))).expect("skill link"),
                    Path::new(&format!("../../skills/{name}"))
                );
            }
        }
        for harness in [".claude/skills", ".codex/skills", ".opencode/skill"] {
            let mut names: Vec<_> = fs::read_dir(root.join(harness))
                .expect("harness directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect();
            names.sort();
            assert_eq!(names, ["ws-a", "ws-b"], "repair prunes leftover staging");
        }
        assert_eq!(snapshot(&root.join("skills")), source_before);
    }
}
