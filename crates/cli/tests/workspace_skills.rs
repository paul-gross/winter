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

fn outcome(observed: &Observation, races: bool) {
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
        // writes.md permits a competing publication or a prune removing staging.
        // Do not accept arbitrary I/O errors, Git failures, panics, or timeouts.
        assert!(
            matches!(
                error,
                "File exists (os error 17)"
                    | "No such file or directory (os error 2)"
                    | "Directory not empty (os error 39)"
            ) || (error.starts_with("cannot read ")
                && error.contains("/.opencode/skill/ws-")
                && error.ends_with(": No such file or directory (os error 2)")),
            "not a permitted projection race: {observed:?}"
        );
    }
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
        outcome(&first, true);
        outcome(&second, true);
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
        outcome(&repair, false);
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
