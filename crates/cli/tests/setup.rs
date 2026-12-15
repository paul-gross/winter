//! Overlapping executable reconciliation, with real Git and locked workspace persistence.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::thread;

use winter_workspace_core::{OsFiles, allocate_index, read_lock};
use winter_workspace_test_support::{
    CommitSpec, Exit, Git, Invocation, Observation, TempTree, WorkspaceBuilder, invoke,
};

fn invocation(tree: &TempTree, participant: &str) -> Invocation {
    let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
    invocation.args = ["setup"].map(Into::into).into();
    invocation.env.set("WINTER_TEST_PARTICIPANT", participant);
    invocation
}

fn success(observed: &Observation) {
    assert_eq!(observed.exit, Exit::Code(0), "{observed:?}");
    assert!(observed.stderr.is_empty(), "{observed:?}");
}

fn unique_state(tree: &TempTree) {
    let exclude = fs::read_to_string(tree.workspace_dir().join(".git/info/exclude"))
        .expect("workspace exclude");
    for name in [
        "winter-dir/projects",
        "winter-workspace/artifacts",
        "winter-workspace/workspace-skills",
        "winter-config",
        "tools",
    ] {
        for marker in [
            format!("# >>> {name} (managed by winter)"),
            format!("# <<< {name}"),
        ] {
            assert_eq!(
                exclude.lines().filter(|line| *line == marker).count(),
                1,
                "{marker}: {exclude}"
            );
        }
    }
    for entry in ["/projects/", "/tools/", ".claude/skills/concurrent-*"] {
        assert_eq!(
            exclude.lines().filter(|line| *line == entry).count(),
            1,
            "{entry}: {exclude}"
        );
    }
    let root = tree.workspace_dir();
    let lock = fs::read_to_string(root.join(".winter/config.lock")).expect("pinned lock");
    // The reader merges duplicate names, so check raw records as well as their interpreted values.
    assert_eq!(lock.matches("[[standalone]]").count(), 1, "{lock}");
    let entries = read_lock(&OsFiles, &root).expect("valid lock");
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries["tools"].r#ref, "v1");
    let git = Git::new(tree).expect("git");
    for (remote, location) in [("api", "projects/api"), ("tools", "tools")] {
        let expected = git
            .run(
                &tree.root().join(format!("remotes/{remote}.git")),
                &["rev-parse", "HEAD"],
            )
            .expect("seed HEAD");
        let actual = git
            .run(&root.join(location), &["rev-parse", "HEAD"])
            .expect("clone HEAD");
        assert_eq!(actual, expected, "{location}");
        if remote == "tools" {
            assert_eq!(entries["tools"].commit.as_str(), actual.trim());
        }
    }
}

#[test]
fn overlapping_initializations_preserve_unique_state_and_recover_on_rerun() {
    let tree = TempTree::new().expect("isolated tree");
    let seed = CommitSpec {
        message: "seed".into(),
        files: vec![("README".into(), b"fixture\n".to_vec())],
        tag: Some("v1".into()),
        ..CommitSpec::default()
    };
    WorkspaceBuilder::new(&tree)
        .config(
            r#"
prefix = "concurrent"
[[project_repository]]
name = "api"
url = "https://fixture.invalid/api.git"
[[standalone_repository]]
name = "tools"
url = "https://fixture.invalid/tools.git"
ref = "v1"
"#,
        )
        .remote("api", vec![seed.clone()])
        .remote("tools", vec![seed])
        .root_repository("")
        .build()
        .expect("workspace and seeded remotes");

    // Both binaries must reach each clone *before* either can create its destination. This
    // witnesses overlap inside reconciliation, rather than guessing from launch times. Once
    // both have observed absence, let the first Git finish before the second Git attempts the
    // same clone: the latter reports the real, permitted destination-exists race, not an
    // unrelated index/ref lock conflict. No persistence operation is replaced by the fixture.
    //
    // All waits belong to invoke's process groups and 30-second deadlines; joining both calls
    // before inspecting results also guarantees cleanup if either participant fails.
    let shim = tree.root().join("bin/git");
    fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
PATH=${{PATH#*:}}
export PATH
if [ "$1" = clone ] && [ "$WINTER_TEST_PARTICIPANT" != rerun ]; then
    repo=
    for arg do
        case "$arg" in
            https://fixture.invalid/api.git) repo=api ;;
            https://fixture.invalid/tools.git) repo=tools ;;
        esac
    done
    if [ -n "$repo" ]; then
        calls='{calls}'
        : > "$calls/$repo.$WINTER_TEST_PARTICIPANT.ready"
        while [ ! -f "$calls/$repo.first.ready" ] || [ ! -f "$calls/$repo.second.ready" ]; do
            sleep 0.01
        done
        if [ "$WINTER_TEST_PARTICIPANT" = first ]; then
            git "$@"
            result=$?
            : > "$calls/$repo.finished"
            exit "$result"
        fi
        while [ ! -f "$calls/$repo.finished" ]; do sleep 0.01; done
    fi
fi
exec git "$@"
"#,
            calls = tree.root().join("calls").display(),
        ),
    )
    .expect("clone barrier");
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("executable shim");

    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| invoke(invocation(&tree, "first")));
        let second = scope.spawn(|| invoke(invocation(&tree, "second")));
        (first.join(), second.join())
    });
    let first = first
        .expect("first worker")
        .expect("first bounded invocation");
    let second = second
        .expect("second worker")
        .expect("second bounded invocation");
    success(&first);
    assert_eq!(second.exit, Exit::Code(1), "{second:?}");
    let errors = String::from_utf8(second.stderr.clone()).expect("UTF-8 stderr");
    let mut expected_errors = String::new();
    for (repo, target, location, branch, remaining) in [
        (
            "api",
            "projects/",
            "projects/api",
            "--branch main ",
            "identity, excludes, cmd",
        ),
        (
            "tools",
            "standalone/",
            "tools",
            "",
            "identity, excludes, cmd, pin",
        ),
    ] {
        let root = tree.workspace_dir();
        let destination = root.join(location);
        expected_errors.push_str(&format!(
            "[{repo}] ERROR: clone failed for {repo}\n  $ git clone {branch}-- https://fixture.invalid/{repo}.git {destination}\n  cwd: {root}\n  exit 128\n  stderr: fatal: destination path '{destination}' already exists and is not an empty directory. (failed at location; not attempted: {remaining})\n✗ {target} failed\n",
            root = root.display(),
            destination = destination.display(),
        ));
        for participant in ["first", "second"] {
            assert!(
                tree.root()
                    .join(format!("calls/{repo}.{participant}.ready"))
                    .is_file()
            );
        }
    }
    assert_eq!(errors, expected_errors, "only the permitted clone races");
    unique_state(&tree);

    let third = invoke(invocation(&tree, "rerun")).expect("bounded recovery invocation");
    success(&third);
    assert!(
        !String::from_utf8_lossy(&third.stdout).contains("cloned to"),
        "{third:?}"
    );
    unique_state(&tree);
}

#[test]
fn two_environments_initialized_at_once_record_different_indexes() {
    let tree = TempTree::new().expect("isolated tree");
    // Nothing here writes the source's shared git configuration, so the two runs contend on the allocation.
    // No aliases and a band of two slots, in which both names start at the same one: whichever allocates second
    // has to see the entry of the first.
    let wanted = |name: &str| allocate_index(name, &[], 4, &[]).expect("a free band");
    assert_eq!(wanted("alpha"), wanted("beta"), "one slot, wanted by both");
    WorkspaceBuilder::new(&tree)
        .config(
            r#"
env_aliases = []
envs_per_workspace = 4
[[project_repository]]
name = "api"
url = "https://fixture.invalid/api.git"
"#,
        )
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
        .expect("workspace and seeded remote");
    let environment = |name: &str| {
        let mut invocation = invocation(&tree, name);
        invocation.args = ["env", "create", name].map(Into::into).into();
        invocation
    };

    let (alpha, beta) = thread::scope(|scope| {
        let alpha = scope.spawn(|| invoke(environment("alpha")));
        let beta = scope.spawn(|| invoke(environment("beta")));
        (alpha.join(), beta.join())
    });

    success(&alpha.expect("alpha worker").expect("alpha invocation"));
    success(&beta.expect("beta worker").expect("beta invocation"));
    let state = fs::read_to_string(tree.workspace_dir().join(".winter/state.toml"))
        .expect("the state file");
    let index = |name: &str| {
        let prefix = format!("{name} = ");
        state
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no index for {name}: {state}"))
    };
    assert_ne!(index("alpha"), index("beta"), "{state}");
    let exclude = fs::read_to_string(tree.workspace_dir().join(".git/info/exclude"))
        .expect("workspace exclude");
    for name in ["alpha", "beta"] {
        for line in [
            format!("# >>> winter-dir/{name} (managed by winter)"),
            format!("/{name}/"),
            format!("# <<< winter-dir/{name}"),
        ] {
            assert_eq!(
                exclude.lines().filter(|found| *found == line).count(),
                1,
                "{line}: {exclude}"
            );
        }
        assert!(tree.workspace_dir().join(name).join("api/README").is_file());
    }
}

#[test]
fn a_space_kind_under_the_home_directory_of_the_process_gives_the_rule_of_that_directory() {
    let tree = TempTree::new().expect("isolated tree");
    WorkspaceBuilder::new(&tree)
        .config(
            "[space.kinds]\nart = '~/art'\n\
             [[standalone_repository]]\nname = 'kit'\nurl = 'https://fixture.invalid/kit.git'\n",
        )
        .remote(
            "kit",
            vec![CommitSpec {
                message: "seed".into(),
                files: vec![(
                    "winter-ext.toml".into(),
                    b"prefix = \"kit\"\n[excludes]\nspace_kinds = [\"art\"]\n".to_vec(),
                )],
                ..CommitSpec::default()
            }],
        )
        .root_repository("")
        .build()
        .expect("workspace and seeded remote");
    let home = tree.workspace_dir().join("home");
    let mut invocation = invocation(&tree, "home");
    invocation
        .env
        .set("HOME", home.to_str().expect("a UTF-8 path"));

    success(&invoke(invocation).expect("invocation"));

    let exclude = fs::read_to_string(tree.workspace_dir().join(".git/info/exclude"))
        .expect("workspace exclude");
    assert!(
        exclude.contains(".opencode/agent/kit-*\n/home/art/\n# <<< kit\n"),
        "{exclude}"
    );
    assert!(!home.exists());
}

#[test]
fn the_workspace_hook_reads_the_binary_stdin_and_sees_no_git_prompt_the_invocation_lacks() {
    let tree = TempTree::new().expect("isolated tree");
    WorkspaceBuilder::new(&tree)
        .config("[[standalone_repository]]\nname = 'kit'\n")
        .root_repository("")
        .build()
        .expect("workspace");
    let source = tree.workspace_dir().join("kit");
    let git = Git::new(&tree).expect("git");
    git.init(&source, "main").expect("extension repository");
    git.commit(
        &source,
        &CommitSpec {
            message: "seed".into(),
            files: vec![(
                "winter-ext.toml".into(),
                b"[hooks]\non_workspace_reconcile = 'hook'\n".to_vec(),
            )],
            ..CommitSpec::default()
        },
    )
    .expect("manifest");
    let log = tree.root().join("hook.log");
    tree.executable(
        &source.join("hook"),
        &format!(
            "#!/bin/sh\nread line\nprintf '%s|%s\\n' \"$line\" \"${{GIT_TERMINAL_PROMPT-unset}}\" >>'{}'\n",
            log.display()
        ),
    )
    .expect("executable hook");
    let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
    invocation.args = ["setup"].map(Into::into).into();
    invocation.stdin = b"answer\n".to_vec();
    invocation.env.remove("GIT_TERMINAL_PROMPT");

    let observed = invoke(invocation).expect("bounded invocation");

    success(&observed);
    assert_eq!(
        fs::read_to_string(&log).expect("hook log"),
        "answer|unset\n"
    );
}

/// The three copies of the agent `rev` of `kit` whose body is `line` 2048 times, by their paths in the workspace.
fn rev_copies(line: &str) -> [(&'static str, String); 3] {
    let body = line.repeat(2048);
    [
        (
            ".claude/agents/kit-rev.md",
            format!("---\nname: rev\ndescription: rev\nmodel: sonnet\n---\n\n{body}"),
        ),
        (
            ".codex/agents/kit-rev.toml",
            format!(
                "name = \"rev\"\ndescription = \"rev\"\nmodel = \"gpt-6.1-terra\"\ndeveloper_instructions = \"\"\"\n{body}\"\"\"\n"
            ),
        ),
        (
            ".opencode/agent/kit-rev.md",
            format!(
                "---\ndescription: rev\nmodel: anthropic/claude-sonnet-5-5\nmode: subagent\n---\n\n{body}"
            ),
        ),
    ]
}

#[test]
fn overlapping_initializations_never_show_a_reader_part_of_an_agent_copy() {
    let tree = TempTree::new().expect("isolated tree");
    WorkspaceBuilder::new(&tree)
        .config("[[standalone_repository]]\nname = 'kit'\n")
        .root_repository("")
        .build()
        .expect("workspace");
    let root = tree.workspace_dir();
    let source = root.join("kit");
    let git = Git::new(&tree).expect("git");
    git.init(&source, "main").expect("extension repository");
    git.commit(
        &source,
        &CommitSpec {
            message: "seed".into(),
            files: vec![("winter-ext.toml".into(), b"prefix = \"kit\"\n".to_vec())],
            ..CommitSpec::default()
        },
    )
    .expect("manifest");
    fs::create_dir(source.join("agents")).expect("agent directory");

    // A participant leaves a mark at its first call of git, so a mark is that of a run under way, and the
    // worker that started the run has not finished before the run has ended. A pass of reads between the two
    // is one taken while that run was under way; a pass before the mark or after the worker tells nothing.
    let marks = tree.root().join("calls");
    tree.executable(
        &tree.root().join("bin/git"),
        &format!(
            "#!/bin/sh\nPATH=${{PATH#*:}}\nexport PATH\n: > '{}'/\"$WINTER_TEST_PARTICIPANT\"\nexec git \"$@\"\n",
            marks.display()
        ),
    )
    .expect("marking git");

    let lines = ["the first body\n", "the second body\n"];
    let mut earlier: Option<[(&str, String); 3]> = None;
    for round in 0..6 {
        for participant in ["first", "second"] {
            match fs::remove_file(marks.join(participant)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    panic!("round {round}: the mark of {participant}: {error}")
                }
                _ => {}
            }
        }
        let line = lines[round % 2];
        fs::write(
            source.join("agents/rev.md"),
            format!("---\ndescription: rev\n---\n{}", line.repeat(2048)),
        )
        .expect("canonical agent");
        let current = rev_copies(line);

        let (first, second) = thread::scope(|scope| {
            let first = scope.spawn(|| invoke(invocation(&tree, "first")));
            let second = scope.spawn(|| invoke(invocation(&tree, "second")));
            let mut done = false;
            let mut during = 0_usize;
            // One more pass after both have ended reads what they left.
            while !done {
                done = first.is_finished() && second.is_finished();
                let under_way = [marks.join("first").exists(), marks.join("second").exists()];
                for (index, (copy, expected)) in current.iter().enumerate() {
                    match fs::read(root.join(copy)) {
                        Ok(found) => {
                            let whole = found == expected.as_bytes()
                                || earlier
                                    .as_ref()
                                    .is_some_and(|earlier| found == earlier[index].1.as_bytes());
                            assert!(
                                whole,
                                "round {round}: {copy} holds {} bytes that are neither copy",
                                found.len()
                            );
                        }
                        Err(error) => assert!(
                            earlier.is_none() && error.kind() == std::io::ErrorKind::NotFound,
                            "round {round}: {copy}: {error}"
                        ),
                    }
                }
                let still = [!first.is_finished(), !second.is_finished()];
                if (under_way[0] && still[0]) || (under_way[1] && still[1]) {
                    during += 1;
                }
            }
            assert!(
                during > 0,
                "round {round}: no pass of reads was taken while a run was under way"
            );
            (first.join(), second.join())
        });
        success(
            &first
                .expect("first worker")
                .expect("first bounded invocation"),
        );
        success(
            &second
                .expect("second worker")
                .expect("second bounded invocation"),
        );
        earlier = Some(current);
    }

    success(&invoke(invocation(&tree, "rerun")).expect("bounded third invocation"));
    for (copy, expected) in rev_copies("the second body\n") {
        assert_eq!(
            fs::read_to_string(root.join(copy)).expect("a copy"),
            expected,
            "{copy}"
        );
    }
}
