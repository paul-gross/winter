//! Bare reconciliation through its public command, with isolated repositories and pinned children.
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;

use serde_json::{Value, json};
use winter_workspace_core::Termination;
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const CONFIG: &str = ".winter/config.toml";
const EXCLUDE: &str = ".git/info/exclude";
const SAFETY: &str = "<!-- >>> winter-workspace/safety (managed by winter) -->\nold\n<!-- <<< winter-workspace/safety -->\n";
const BOTH: &str = "\
prefix = 'custom'
[[project_repository]]
name = 'api'
url = 'https://fixture.invalid/api.git'
cmd = [\"printf 'setup\\n'; printf 'setup\\n' >> runs\"]
[[standalone_repository]]
name = 'tools'
url = 'https://fixture.invalid/tools.git'
";

fn fixture(config: &str, git_root: bool, extension: bool) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(config);
    for name in ["api", "tools", "healthy"] {
        let mut files = vec![("README".into(), b"fixture\n".to_vec())];
        if extension && name == "api" {
            files.push(("winter-ext.toml".into(), Vec::new()));
        }
        builder = builder.remote(
            name,
            vec![CommitSpec {
                message: "seed".into(),
                files,
                tag: Some("v1".into()),
                ..CommitSpec::default()
            }],
        );
    }
    if git_root {
        builder = builder.root_repository("");
    }
    builder.build().expect("workspace");
    tree
}

fn invocation(tree: &TempTree, args: &[&str]) -> InProcess {
    InProcess::new(args)
        .cwd(&tree.workspace_dir())
        .pinned(&tree.env())
}

fn run(tree: &TempTree, json: bool) -> Ended {
    invocation(
        tree,
        if json {
            &["ws", "init", "--json"]
        } else {
            &["ws", "init"]
        },
    )
    .run()
}

fn read(tree: &TempTree, path: &str) -> String {
    fs::read_to_string(tree.workspace_dir().join(path)).expect("fixture file")
}

fn write(tree: &TempTree, path: &str, content: &str) {
    fs::write(tree.workspace_dir().join(path), content).expect("fixture file");
}

fn action(events: &[Value], repo: &str, action: &str) -> bool {
    events.iter().any(|event| {
        event["type"] == "repo_action" && event["repo"] == repo && event["action"] == action
    })
}

fn git(tree: &TempTree, path: &str, args: &[&str]) -> String {
    Git::new(tree)
        .expect("git")
        .run(&tree.workspace_dir().join(path), args)
        .expect("fixture git")
}

#[test]
fn first_json_run_and_text_repeat_preserve_excludes_and_rerun_commands() {
    let tree = fixture(BOTH, true, false);
    let first = run(&tree, true);
    let rows = first.events(0, "ws init");
    assert_eq!(first.announced, Some(vec!["ws".into(), "init".into()]));
    let targets: Vec<_> = rows
        .iter()
        .filter(|e| e["type"] == "target_started" || e["type"] == "target_completed")
        .cloned()
        .collect();
    assert_eq!(
        targets,
        [
            json!({"type":"target_started","target":"projects/"}),
            json!({"type":"target_completed","target":"projects/","success":true}),
            json!({"type":"target_started","target":"standalone/"}),
            json!({"type":"target_completed","target":"standalone/","success":true}),
        ]
    );
    for (name, path) in [("api", "projects/api"), ("tools", "tools")] {
        assert!(rows.contains(&json!({
            "type":"repo_action", "repo":name,
            "location":tree.workspace_dir().join(path),
            "action":"cloned", "detail":""
        })));
        assert!(!git(&tree, path, &["rev-parse", "--verify", "HEAD"]).is_empty());
    }
    assert!(rows.contains(&json!({"type":"cmd_output_line","repo":"api","line":"setup"})));
    assert!(
        rows.iter()
            .any(|e| e["type"] == "cmd_completed" && e["returncode"] == 0)
    );
    let before = read(&tree, EXCLUDE);
    for block in [
        "winter-dir/projects",
        "winter-workspace/artifacts",
        "winter-workspace/workspace-skills",
        "winter-config",
        "tools",
    ] {
        assert!(
            before.contains(&format!("# >>> {block} (managed by winter)")),
            "{before}"
        );
    }
    for line in [
        "/projects/",
        "/.winter/logs/",
        ".claude/skills/custom-*",
        ".codex/skills/custom",
        ".opencode/skill/custom-*",
        ".winter/config/**/*.local.*",
        "/tools/",
    ] {
        assert!(
            before.lines().any(|candidate| candidate == line),
            "{before}"
        );
    }
    let metadata = fs::metadata(tree.workspace_dir().join(EXCLUDE)).expect("exclude metadata");
    let second = run(&tree, false);
    assert!(matches!(second.termination, Termination::Success));
    assert_eq!(second.stderr, "");
    for line in [
        "→ projects/",
        "✓ projects/ done",
        "→ standalone/",
        "✓ standalone/ done",
        "[api] setup",
    ] {
        assert!(
            second.stdout.lines().any(|candidate| candidate == line),
            "{}",
            second.stdout
        );
    }
    assert!(second.stdout.contains("[api] exists at "));
    assert!(second.stdout.contains("[tools] exists at "));
    assert!(!second.stdout.contains("cloned"));
    assert!(!second.stdout.contains("excludes updated"));
    assert!(!second.stdout.contains("(exit 0)"));
    assert_eq!(read(&tree, "projects/api/runs"), "setup\nsetup\n");
    assert_eq!(read(&tree, EXCLUDE), before);
    let after = fs::metadata(tree.workspace_dir().join(EXCLUDE)).expect("exclude metadata");
    assert_eq!(
        (after.ino(), after.mtime(), after.mtime_nsec()),
        (metadata.ino(), metadata.mtime(), metadata.mtime_nsec())
    );
    let repeat = run(&tree, true).events(0, "ws init");
    assert!(
        !repeat
            .iter()
            .any(|e| e["action"] == "cloned" || e["action"] == "workspace_excludes_updated")
    );
    assert!(action(&repeat, "api", "exists"));
}

#[test]
fn failed_commands_continue_healthy_projects_standalones_finalization_and_refresh() {
    for json in [false, true] {
        let config = format!(
            "{}\n[[project_repository]]\nname='healthy'\nurl='https://fixture.invalid/healthy.git'\n",
            BOTH.replace("printf 'setup\\n'; printf 'setup\\n' >> runs", "exit 7")
        );
        let tree = fixture(&config, true, false);
        write(&tree, "AGENTS.md", SAFETY);
        let ended = run(&tree, json);
        assert_eq!(ended.termination.exit_code(), 1);
        if json {
            let rows = ended.events(1, "ws init");
            assert!(rows.iter().any(|e| {
                e["type"] == "repo_error"
                    && e["repo"] == "api"
                    && e["error"]
                        .as_str()
                        .expect("error")
                        .contains("failed at cmd")
            }));
            assert!(rows.contains(
                &json!({"type":"cmd_completed","repo":"api","command":"exit 7","returncode":7})
            ));
            assert!(rows.contains(
                &json!({"type":"target_completed","target":"projects/","success":false})
            ));
            assert!(action(&rows, "healthy", "cloned"));
            assert!(action(&rows, "tools", "cloned"));
            assert!(action(
                &rows,
                "winter-extensions",
                "workspace_excludes_updated"
            ));
            assert!(action(&rows, "workspace", "agents_md_updated"));
        } else {
            for line in ["[api] ✗ exit 7 (exit 7)", "✗ projects/ failed"] {
                assert!(
                    ended.stderr.lines().any(|candidate| candidate == line),
                    "{}",
                    ended.stderr
                );
                assert!(!ended.stdout.contains(line));
            }
            assert!(ended.stderr.contains("[api] ERROR: "));
            assert!(ended.stdout.contains("✓ standalone/ done"));
            assert!(ended.stdout.contains("AGENTS.md safety rules updated"));
        }
        assert!(!read(&tree, "AGENTS.md").contains("\nold\n"));
        assert!(read(&tree, EXCLUDE).contains("/tools/"));
    }
}

/// The `winter-extensions` actions of a run, in order, as `(action, detail)`.
fn extension_actions(rows: &[Value]) -> Vec<(String, String)> {
    rows.iter()
        .filter(|e| e["type"] == "repo_action" && e["repo"] == "winter-extensions")
        .map(|e| {
            (
                e["action"].as_str().expect("action").to_owned(),
                e["detail"].as_str().expect("detail").to_owned(),
            )
        })
        .collect()
}

#[test]
fn each_exclude_block_created_or_removed_is_reported_after_the_summary_and_a_repeat_reports_none() {
    let tree = fixture(BOTH, true, false);
    let first = run(&tree, true).events(0, "ws init");
    assert_eq!(
        extension_actions(&first),
        [
            ("workspace_excludes_updated", "tools"),
            ("exclude_block_created", "tools"),
        ]
        .map(|(a, d)| (a.to_owned(), d.to_owned()))
    );
    let file = first
        .iter()
        .find(|e| e["action"] == "exclude_block_created")
        .expect("the block event")["location"]
        .clone();
    assert!(file.as_str().expect("location").ends_with(EXCLUDE));
    assert!(extension_actions(&run(&tree, true).events(0, "ws init")).is_empty());
    let text = run(&tree, false);
    assert!(!text.stdout.contains("exclude block"));

    let projects = BOTH
        .split("[[standalone_repository]]")
        .next()
        .expect("projects");
    write(&tree, CONFIG, projects);
    let rows = run(&tree, true).events(0, "ws init");
    assert_eq!(
        extension_actions(&rows),
        [
            ("workspace_excludes_updated", "cleared"),
            ("exclude_block_removed", "tools"),
        ]
        .map(|(a, d)| (a.to_owned(), d.to_owned()))
    );
    assert!(
        !rows
            .iter()
            .any(|e| e["type"] == "target_completed" && e["target"] == "standalone/")
    );
}

#[test]
fn removing_standalones_retracts_only_owned_blocks_not_checkouts() {
    let tree = fixture(BOTH, true, true);
    run(&tree, true).events(0, "ws init");
    let projects = BOTH
        .split("[[standalone_repository]]")
        .next()
        .expect("projects");
    write(&tree, CONFIG, projects);
    let rows = run(&tree, true).events(0, "ws init");
    assert!(
        rows.iter()
            .any(|e| e["repo"] == "winter-extensions" && e["detail"] == "api")
    );
    let content = read(&tree, EXCLUDE);
    assert!(!content.contains("# >>> tools "));
    assert!(content.contains("# >>> api (managed by winter)\n/projects/api/\n"));
    assert!(!git(&tree, "tools", &["rev-parse", "HEAD"]).is_empty());
    write(&tree, CONFIG, "");
    let rows = run(&tree, true).events(0, "ws init");
    assert!(
        rows.iter()
            .any(|e| e["repo"] == "winter-extensions" && e["detail"] == "cleared")
    );
    assert!(!read(&tree, EXCLUDE).contains("# >>> api "));
    assert!(read(&tree, EXCLUDE).contains("winter-config"));
    assert!(tree.workspace_dir().join("projects/api/.git").exists());
}

#[test]
fn safety_conflicts_fail_without_replacing_content_and_unowned_files_are_untouched() {
    for (content, exit) in [
        ("user owned\n", 0),
        (
            "<!-- >>> winter-workspace/safety (managed by winter) -->\nmissing end",
            1,
        ),
    ] {
        let tree = fixture("", true, false);
        write(&tree, "AGENTS.md", content);
        let rows = run(&tree, true).events(exit, "ws init");
        assert_eq!(read(&tree, "AGENTS.md"), content);
        assert!(!action(&rows, "workspace", "agents_md_updated"));
        assert_eq!(
            rows.iter().any(|e| e["type"] == "repo_error"
                && e["repo"] == "workspace"
                && e["error"].as_str().expect("error").contains("AGENTS.md")),
            exit == 1
        );
    }
}

#[test]
fn finalize_failure_is_reported_even_without_a_standalone_target() {
    let tree = fixture("", true, false);
    fs::create_dir_all(tree.workspace_dir().join(".git/info")).expect("info directory");
    fs::write(tree.workspace_dir().join(EXCLUDE), [0xff]).expect("invalid exclude");
    write(&tree, "AGENTS.md", SAFETY);
    let rows = run(&tree, true).events(1, "ws init");
    assert!(
        rows.iter()
            .any(|e| e["type"] == "repo_error" && e["repo"] == "winter-extensions")
    );
    assert!(action(&rows, "workspace", "agents_md_updated"));
    assert!(
        !rows
            .iter()
            .any(|e| e["type"] == "target_started" && e["target"] == "standalone/")
    );
}

#[test]
fn finalization_alone_fails_after_successful_projects_and_safety_refresh() {
    struct FailAfterProjects<'a> {
        tree: &'a TempTree,
        output: Vec<u8>,
        pending: Vec<u8>,
        injected: bool,
    }

    impl Write for FailAfterProjects<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            for byte in bytes {
                self.pending.push(*byte);
                if *byte == b'\n' {
                    let event: Value =
                        serde_json::from_slice(&self.pending).expect("complete JSON event");
                    self.pending.clear();
                    if event
                        == json!({"type":"target_completed","target":"projects/","success":true})
                    {
                        // Earlier exclude writes must succeed; corrupt only the finalizer's input.
                        fs::write(self.tree.workspace_dir().join(EXCLUDE), [0xff])?;
                        self.injected = true;
                    }
                }
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let projects = BOTH
        .split("[[standalone_repository]]")
        .next()
        .expect("projects");
    let tree = fixture(projects, true, false);
    write(&tree, "AGENTS.md", SAFETY);
    let mut output = FailAfterProjects {
        tree: &tree,
        output: Vec::new(),
        pending: Vec::new(),
        injected: false,
    };
    let mut ended = invocation(&tree, &["ws", "init", "--json"]).run_with_stdout(&mut output);
    assert!(
        output.injected,
        "projects must succeed before fault injection"
    );
    ended.stdout = String::from_utf8(output.output).expect("UTF-8 events");
    let rows = ended.events(1, "ws init");
    assert!(action(&rows, "api", "cloned"));
    assert_eq!(read(&tree, "projects/api/runs"), "setup\n");
    let errors: Vec<_> = rows.iter().filter(|e| e["type"] == "repo_error").collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["repo"], "winter-extensions");
    assert!(
        errors[0]["error"]
            .as_str()
            .expect("error")
            .contains("not UTF-8")
    );
    assert!(
        !rows
            .iter()
            .any(|e| e["type"] == "target_started" && e["target"] == "standalone/")
    );
    assert!(action(&rows, "workspace", "agents_md_updated"));
    assert_ne!(read(&tree, "AGENTS.md"), SAFETY);
    assert!(!read(&tree, "AGENTS.md").contains("\nold\n"));
}

#[test]
fn non_git_root_reconciles_both_kinds_without_creating_root_excludes() {
    let tree = fixture(BOTH, false, false);
    let rows = run(&tree, true).events(0, "ws init");
    assert!(action(&rows, "api", "cloned"));
    assert!(action(&rows, "tools", "cloned"));
    assert!(!tree.workspace_dir().join(".git").exists());
    assert!(
        !rows
            .iter()
            .any(|e| e["action"] == "workspace_excludes_updated")
    );
}

#[test]
fn unpinned_clones_leave_a_clean_root_clean() {
    let tree = fixture(BOTH, true, false);
    assert_eq!(git(&tree, "", &["status", "--porcelain"]), "");
    run(&tree, true).events(0, "ws init");
    assert_eq!(git(&tree, "", &["status", "--porcelain"]), "");
    assert!(!tree.workspace_dir().join(".winter/config.lock").exists());
}

#[test]
fn pinned_standalone_records_a_lock_and_repeats_without_rewriting_it() {
    let tree = fixture(&format!("{BOTH}ref = 'v1'\n"), true, false);
    let rows = run(&tree, true).events(0, "ws init");
    assert!(action(&rows, "tools", "pinned"));
    assert_eq!(
        git(&tree, "tools", &["rev-parse", "HEAD"]),
        git(&tree, "tools", &["rev-parse", "v1^{commit}"])
    );
    let before = read(&tree, ".winter/config.lock");
    let metadata = fs::metadata(tree.workspace_dir().join(".winter/config.lock")).expect("lock");
    assert!(action(
        &run(&tree, true).events(0, "ws init"),
        "tools",
        "pinned"
    ));
    assert_eq!(read(&tree, ".winter/config.lock"), before);
    assert_eq!(
        fs::metadata(tree.workspace_dir().join(".winter/config.lock"))
            .expect("lock")
            .ino(),
        metadata.ino()
    );
}

#[test]
fn projects_only_and_adoption_disabled_keep_config_without_extension_actions() {
    for config in [
        "",
        "adopt_extensions = 'none'\n",
        &format!("adopt_extensions = 'none'\n{BOTH}"),
    ] {
        let tree = fixture(config, true, false);
        let rows = run(&tree, true).events(0, "ws init");
        assert!(read(&tree, EXCLUDE).contains("# >>> winter-config "));
        assert!(!action(
            &rows,
            "winter-extensions",
            "workspace_excludes_updated"
        ));
    }
}

#[test]
fn unsupported_arguments_have_no_reconciliation_effects() {
    let tree = fixture(BOTH, true, false);
    let before = snapshot(&tree.workspace_dir());
    let ended = invocation(&tree, &["ws", "init", "alpha", "--all"]).run();
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    let diagnostic = ended.termination.diagnostic().expect("a diagnostic");
    assert!(
        diagnostic.contains("TARGET") && diagnostic.contains("--all"),
        "{diagnostic}"
    );
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

struct BrokenOutput {
    flush_only: bool,
}

impl Write for BrokenOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.flush_only {
            Ok(bytes.len())
        } else {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::BrokenPipe.into())
    }
}

#[test]
fn broken_output_preserves_termination_and_stops_before_first_target_effects() {
    for json in [false, true] {
        for flush_only in [false, true] {
            if flush_only && !json {
                continue;
            }
            let tree = fixture(BOTH, true, false);
            let before = snapshot(&tree.workspace_dir());
            let args = if json {
                &["ws", "init", "--json"][..]
            } else {
                &["ws", "init"][..]
            };
            let ended = invocation(&tree, args).run_with_stdout(&mut BrokenOutput { flush_only });
            assert!(
                matches!(ended.termination, Termination::BrokenPipe),
                "{:?}",
                ended.termination
            );
            assert_eq!(ended.stderr, "");
            assert_eq!(snapshot(&tree.workspace_dir()), before);
        }
    }
}

#[test]
fn invalid_configuration_fails_before_any_event_or_mutation() {
    let tree = fixture("invalid = [", true, false);
    let before = snapshot(&tree.workspace_dir());
    let ended = run(&tree, true);
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

#[test]
fn a_nested_project_command_sees_no_spelling_of_the_virtual_environment_on_its_path() {
    let shown = "printf 'path=%s venv=%s\\\\n' \\\"$PATH\\\" \\\"${VIRTUAL_ENV-unset}\\\"";
    let config = format!(
        "[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n\
         nested = true\ncmd = [\"{shown}\"]\n\
         [[project_repository]]\nname = 'healthy'\nurl = 'https://fixture.invalid/healthy.git'\n\
         cmd = [\"{shown}\"]\n"
    );
    let tree = fixture(&config, true, false);
    let pinned = tree
        .env()
        .variables()
        .find_map(|(name, value)| (name == "PATH").then(|| value.to_str().expect("UTF-8")))
        .expect("a pinned PATH")
        .to_owned();
    let venv = tree.root().join("venv");
    let venv = venv.to_str().expect("a UTF-8 tree path");
    let path = format!("{venv}/./bin:{venv}/bin/:{pinned}");

    let rows = invocation(&tree, &["ws", "init", "--json"])
        .env("VIRTUAL_ENV", venv)
        .env("PATH", &path)
        .run()
        .events(0, "ws init");

    for (repo, line) in [
        ("api", format!("path={pinned} venv=unset")),
        ("healthy", format!("path={path} venv={venv}")),
    ] {
        assert!(
            rows.contains(&json!({"type":"cmd_output_line","repo":repo,"line":line})),
            "{rows:?}"
        );
    }
}

const CONTEXT: &str = "\
[[standalone_repository]]
name = 'tools'
url = 'https://fixture.invalid/tools.git'
load = 'eager'
[[standalone_repository]]
name = 'healthy'
url = 'https://fixture.invalid/healthy.git'
load = 'eager'
";

fn context_fixture(config: &str) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(config);
    for name in ["api", "tools", "healthy"] {
        builder = builder.remote(
            name,
            vec![CommitSpec {
                message: "seed".into(),
                files: vec![("index.md".into(), b"context\n".to_vec())],
                ..CommitSpec::default()
            }],
        );
    }
    builder.root_repository("").build().expect("workspace");
    tree
}

fn updated(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .filter(|e| e["type"] == "repo_action" && e["action"] == "agents_winter_updated")
        .map(|e| e["detail"].as_str().expect("detail").to_owned())
        .collect()
}

#[test]
fn the_context_file_lists_sorted_names_follows_opt_outs_and_leaves_authored_files() {
    let tree = context_fixture(CONTEXT);
    let authored = [
        ("AGENTS.md", "user rules\n"),
        ("CLAUDE.md", "@AGENTS.md\n"),
        ("AGENTS.local.md", "local\n"),
        ("CLAUDE.winter.md", "legacy\n"),
    ];
    for (path, content) in authored {
        write(&tree, path, content);
    }
    let rows = run(&tree, true).events(0, "ws init");
    assert_eq!(updated(&rows), ["healthy, tools"]);
    assert!(rows.iter().any(|e| {
        e["type"] == "repo_action"
            && e["repo"] == "winter-extensions"
            && e["location"]
                == tree
                    .workspace_dir()
                    .join("AGENTS.winter.md")
                    .to_str()
                    .unwrap()
    }));
    assert_eq!(
        read(&tree, "AGENTS.winter.md"),
        "# Path notation resolution\n\n- **healthy**: @healthy/index.md\n- **tools**: @tools/index.md\n"
    );
    for (path, content) in authored {
        assert_eq!(read(&tree, path), content, "{path}");
    }

    let repeat = run(&tree, false);
    repeat.assert_success("repeat");
    assert!(!repeat.stdout.contains("AGENTS.winter.md updated"));

    write(
        &tree,
        CONFIG,
        &CONTEXT.replace("name = 'healthy'", "name = 'healthy'\nextension = false"),
    );
    let text = run(&tree, false);
    text.assert_succeeded("opt out");
    assert!(
        text.stdout
            .contains("[winter-extensions] AGENTS.winter.md updated: tools"),
        "{}",
        text.stdout
    );
    assert_eq!(
        read(&tree, "AGENTS.winter.md"),
        "# Path notation resolution\n\n- **tools**: @tools/index.md\n"
    );
}

#[test]
fn no_context_file_and_no_legacy_shim_appear_without_a_row() {
    let tree = context_fixture("");
    run(&tree, true).events(0, "ws init");
    assert!(!tree.workspace_dir().join("AGENTS.winter.md").exists());
    assert!(!tree.workspace_dir().join("CLAUDE.winter.md").exists());
}

#[test]
fn an_unwritable_context_file_exits_1_reports_the_cause_and_stays_as_it_was() {
    for directory in [false, true] {
        let tree = context_fixture(CONTEXT);
        let path = tree.workspace_dir().join("AGENTS.winter.md");
        if directory {
            fs::create_dir(&path).expect("directory");
        } else {
            fs::write(&path, [0xff, 0xfe]).expect("bytes");
        }
        let ended = run(&tree, false);
        ended.assert_reported("unwritable");
        assert!(
            ended
                .stderr
                .contains("[winter-extensions] ERROR: AGENTS.winter.md — "),
            "{}",
            ended.stderr
        );
        assert!(
            ended.stderr.contains("standalone/ failed"),
            "{}",
            ended.stderr
        );
        if directory {
            assert!(path.is_dir());
        } else {
            assert_eq!(fs::read(&path).expect("bytes"), [0xff, 0xfe]);
        }
    }
}

#[test]
fn eager_on_a_project_is_a_non_failing_error_and_the_row_stays_a_project_row() {
    let tree = context_fixture(
        "[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\nload = 'eager'\n",
    );
    let rows = run(&tree, true).events(0, "ws init");
    assert!(rows.iter().any(|e| {
        e["type"] == "repo_error"
            && e["repo"] == "api"
            && e["error"]
                .as_str()
                .expect("error")
                .contains("not available to a project-repo extension")
    }));
    assert!(read(&tree, "AGENTS.winter.md").contains("- **api**: `<env>/api/index.md`"));
}

#[test]
fn a_manifest_that_does_not_load_is_reported_and_its_row_renders_by_kind_defaults() {
    let tree = TempTree::new().expect("isolated tree");
    WorkspaceBuilder::new(&tree)
        .config(
            "[[standalone_repository]]\nname = 'tools'\nurl = 'https://fixture.invalid/tools.git'\nload = 'eager'\n",
        )
        .remote(
            "tools",
            vec![CommitSpec {
                message: "seed".into(),
                files: vec![
                    ("index.md".into(), b"context\n".to_vec()),
                    ("winter-ext.toml".into(), b"invalid [".to_vec()),
                ],
                ..CommitSpec::default()
            }],
        )
        .root_repository("")
        .build()
        .expect("workspace");
    let ended = run(&tree, true);
    let rows: Vec<Value> = ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("event"))
        .collect();
    assert!(
        rows.iter()
            .any(|e| e["type"] == "repo_error" && e["repo"] == "tools"),
        "{}",
        ended.stdout
    );
    assert_eq!(
        read(&tree, "AGENTS.winter.md"),
        "# Path notation resolution\n\n- **tools**: @tools/index.md\n"
    );
}

const KIT_MANIFEST: &str = "prefix = \"kit\"\n[excludes]\npaths = [\"/cache/\"]\n";

/// The configuration of the standalones `kit`, whose entry also holds `entry`, and `aux`, under the top-level
/// keys and tables of `head`.
fn kit_config(head: &str, entry: &str) -> String {
    format!(
        "{head}[[standalone_repository]]\nname = 'kit'\nurl = 'https://fixture.invalid/kit.git'\n{entry}\
         [[standalone_repository]]\nname = 'aux'\nurl = 'https://fixture.invalid/aux.git'\n"
    )
}

/// A git root that declares the standalones `kit`, whose manifest is `manifest`, and `aux`, of the prefix `aux`.
fn kit_fixture(config: &str, manifest: &str) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(config);
    for (name, manifest) in [("kit", manifest), ("aux", "prefix = \"aux\"\n")] {
        builder = builder.remote(
            name,
            vec![CommitSpec {
                message: "seed".into(),
                files: vec![("winter-ext.toml".into(), manifest.as_bytes().to_vec())],
                ..CommitSpec::default()
            }],
        );
    }
    builder.root_repository("").build().expect("workspace");
    tree
}

/// The exclude block of the standalone `name`: its path line, the nine globs of `prefix` when it has one, and
/// its `declared` lines.
fn block(name: &str, prefix: Option<&str>, declared: &[&str]) -> String {
    let mut text = format!("# >>> {name} (managed by winter)\n/{name}/\n");
    if let Some(p) = prefix {
        text.push_str(&format!(
            ".claude/skills/{p}-*\n.claude/skills/{p}\n.codex/skills/{p}-*\n.codex/skills/{p}\n\
             .opencode/skill/{p}-*\n.opencode/skill/{p}\n.claude/agents/{p}-*\n.codex/agents/{p}-*\n\
             .opencode/agent/{p}-*\n"
        ));
    }
    for line in declared {
        text.push_str(&format!("{line}\n"));
    }
    text.push_str(&format!("# <<< {name}\n"));
    text
}

#[track_caller]
fn assert_block(tree: &TempTree, expected: &str) {
    let content = read(tree, EXCLUDE);
    assert!(content.contains(expected), "{expected}: {content}");
}

fn repo_error(rows: &[Value], repo: &str) -> bool {
    rows.iter()
        .any(|e| e["type"] == "repo_error" && e["repo"] == repo)
}

#[test]
fn a_declared_exclude_path_follows_the_globs_and_dropping_it_removes_that_line_alone() {
    let tree = kit_fixture(&kit_config("", ""), KIT_MANIFEST);
    run(&tree, true).events(0, "ws init");
    assert_block(&tree, &block("kit", Some("kit"), &["/cache/"]));
    assert_block(&tree, &block("aux", Some("aux"), &[]));

    let before = format!("{}user-line\n", read(&tree, EXCLUDE));
    write(&tree, EXCLUDE, &before);
    write(&tree, "kit/winter-ext.toml", "prefix = \"kit\"\n");
    run(&tree, true).events(0, "ws init");

    assert_eq!(read(&tree, EXCLUDE), before.replace("/cache/\n", ""));
}

#[test]
fn load_none_keeps_the_globs_and_declared_lines_and_extension_false_leaves_the_path_line_alone() {
    let tree = kit_fixture(&kit_config("", "load = 'none'\n"), KIT_MANIFEST);
    run(&tree, true).events(0, "ws init");
    assert_block(&tree, &block("kit", Some("kit"), &["/cache/"]));

    write(&tree, CONFIG, &kit_config("", "extension = false\n"));
    run(&tree, true).events(0, "ws init");

    assert_block(&tree, &block("kit", None, &[]));
    assert_block(&tree, &block("aux", Some("aux"), &[]));
    assert_eq!(read(&tree, "kit/winter-ext.toml"), KIT_MANIFEST);
    assert!(!git(&tree, "kit", &["rev-parse", "HEAD"]).is_empty());
}

#[test]
fn a_malformed_excludes_table_fails_the_run_names_its_repository_and_leaves_its_path_line_alone() {
    let tree = kit_fixture(
        &kit_config("", ""),
        "prefix = \"kit\"\n[excludes]\npaths = \"x\"\n",
    );

    let ended = run(&tree, true);

    ended.assert_reported("a malformed [excludes]");
    let rows = ended.events(1, "ws init");
    assert!(repo_error(&rows, "kit"), "{}", ended.stdout);
    assert!(!repo_error(&rows, "aux"), "{}", ended.stdout);
    assert!(
        rows.iter().any(|e| e["type"] == "target_completed"
            && e["target"] == "standalone/"
            && e["success"] == false),
        "{}",
        ended.stdout
    );
    assert_block(&tree, &block("kit", None, &[]));
    assert_block(&tree, &block("aux", Some("aux"), &[]));
    assert!(read(&tree, EXCLUDE).contains("# >>> winter-config "));
}

#[test]
fn a_manifest_that_is_not_toml_names_its_repository_and_leaves_its_path_line_alone() {
    let tree = kit_fixture(&kit_config("", ""), "invalid [");

    let ended = run(&tree, true);

    // The skill pass's error, the agent pass's, and the exclude step's precede the refresh of the extension blocks;
    // the workspace hook step reports the manifest again, after the standalone target.
    ended.assert_reported("a manifest that is not TOML");
    let rows = in_process::parsed(&ended.stdout);
    let refreshed = rows
        .iter()
        .position(|e| e["repo"] == "winter-extensions")
        .expect("the refresh of the extension blocks");
    let completed = rows
        .iter()
        .position(|e| e["type"] == "target_completed" && e["target"] == "standalone/")
        .expect("the standalone target");
    let errors: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i]["type"] == "repo_error" && rows[i]["repo"] == "kit")
        .collect();
    assert_eq!(errors.len(), 4, "{}", ended.stdout);
    assert!(errors[2] < refreshed, "{}", ended.stdout);
    assert!(completed < errors[3], "{}", ended.stdout);
    assert_eq!(rows[completed]["success"], false, "{}", ended.stdout);
    assert_block(&tree, &block("kit", None, &[]));
    assert_block(&tree, &block("aux", Some("aux"), &[]));
}

#[test]
fn adoption_disabled_after_an_adopting_run_keeps_every_block_as_it_was() {
    let tree = kit_fixture(&kit_config("", ""), KIT_MANIFEST);
    run(&tree, true).events(0, "ws init");
    let before = read(&tree, EXCLUDE);
    assert!(before.contains(&block("kit", Some("kit"), &["/cache/"])));

    write(
        &tree,
        CONFIG,
        &kit_config("adopt_extensions = 'none'\n", ""),
    );
    run(&tree, true).events(0, "ws init");

    assert_eq!(read(&tree, EXCLUDE), before);
}

#[test]
fn a_declared_space_kind_gives_the_rule_of_its_directory_and_creates_none() {
    let tree = kit_fixture(
        &kit_config("[space.kinds]\nnotes = 'notes'\n", ""),
        "prefix = \"kit\"\n[excludes]\nspace_kinds = [\"notes\"]\n",
    );

    run(&tree, true).events(0, "ws init");

    assert_block(&tree, &block("kit", Some("kit"), &["/.winter/notes/"]));
    assert!(!tree.workspace_dir().join(".winter/notes").exists());
    assert!(!tree.workspace_dir().join("notes").exists());
}

/// One named user, whose home lies outside every fixture workspace.
fn elsewhere(name: &str) -> Option<std::path::PathBuf> {
    (name == "elsewhere").then(|| std::path::PathBuf::from("/elsewhere-fixture-home"))
}

#[test]
fn space_kinds_under_a_leading_tilde_resolve_through_the_invocations_homes() {
    let tree = kit_fixture(
        &kit_config(
            "[space.kinds]\nmine = '~/art'\ntheirs = '~elsewhere/x'\nghost = '~nobody/y'\n",
            "",
        ),
        "prefix = \"kit\"\n[excludes]\nspace_kinds = [\"mine\", \"theirs\", \"ghost\"]\n",
    );
    let home = tree.workspace_dir().join("home");

    invocation(&tree, &["ws", "init", "--json"])
        .homes(Some(&home), elsewhere)
        .run()
        .events(0, "ws init");

    assert_block(
        &tree,
        &block("kit", Some("kit"), &["/home/art/", "/.winter/~nobody/y/"]),
    );
    assert!(!home.exists());
}

const AGENT: &[u8] = b"---\ndescription: d\n---\nbody\n";
const OVERRIDE_TIERS: &str = "[model_tiers.deep]\nclaude = 'opus'\n[agent_model_overrides]\n";

/// A workspace whose standalones each hold the agent files given for them, under `adopt` and with the
/// overrides `overrides`, each set to the tier `deep`; no overrides means no `[agent_model_overrides]`.
fn agents_fixture(adopt: &str, standalones: &[Standalone<'_>], overrides: &[&str]) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut config = format!("adopt_extensions = '{adopt}'\n");
    for (name, _) in standalones {
        config.push_str(&format!(
            "[[standalone_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n"
        ));
    }
    if !overrides.is_empty() {
        config.push_str(OVERRIDE_TIERS);
        for agent in overrides {
            config.push_str(&format!("{agent} = 'deep'\n"));
        }
    }
    let mut builder = WorkspaceBuilder::new(&tree).config(&config);
    for (name, files) in standalones {
        let mut files: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))
            .collect();
        files.push(("README".into(), b"fixture\n".to_vec()));
        builder = builder.remote(
            name,
            vec![CommitSpec {
                message: "seed".into(),
                files,
                ..CommitSpec::default()
            }],
        );
    }
    builder.root_repository("").build().expect("workspace");
    tree
}

/// A standalone's name and the agent files it holds, each a path and its bytes.
type Standalone<'a> = (&'a str, Vec<(&'a str, &'a [u8])>);

const WARNING: &str = "agent_override_warning";

fn override_warnings(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|e| e["type"] == "repo_action" && e["action"] == WARNING)
        .collect()
}

fn detail(names: &str) -> String {
    format!(
        "unknown agent name(s) in [agent_model_overrides]: {names} (no matching installed agent — check for a \
         typo or remove the entry)"
    )
}

fn json_rows(ended: &Ended) -> Vec<Value> {
    in_process::parsed(&ended.stdout)
}

/// The detail of the agent pass's warning of the agent `agent` when it is overridden to `deep`, a tier that maps
/// no Codex model, so that no harness gets a copy of it.
fn unmapped(agent: &str) -> String {
    format!("agent {agent}: override tier \"deep\" has no mapping for Codex")
}

/// The source file `file` of the standalone `repo`, as an event's location names it.
fn source(tree: &TempTree, repo: &str, file: &str) -> String {
    tree.workspace_dir()
        .join(repo)
        .join(file)
        .display()
        .to_string()
}

/// The warning record on stderr of the agent `agent` in `file` of `repo`, overridden to `deep`.
fn unmapped_record(tree: &TempTree, repo: &str, file: &str, agent: &str) -> String {
    format!(
        "{repo}: {}: {}\n",
        source(tree, repo, file),
        unmapped(agent)
    )
}

/// The action, repo, and location of each event of the agent pass, in order.
fn agent_pass_events(rows: &[Value]) -> Vec<(String, String, String)> {
    rows.iter()
        .filter(|e| {
            e["type"] == "repo_action"
                && e["action"]
                    .as_str()
                    .is_some_and(|a| a.starts_with("agent_") && a != WARNING)
        })
        .map(|e| {
            let text = |key: &str| e[key].as_str().unwrap_or_default().to_owned();
            (text("action"), text("repo"), text("location"))
        })
        .collect()
}

/// The render warning event of the agent in `file` of `repo`, overridden to `deep`.
fn unmapped_event(tree: &TempTree, repo: &str, file: &str) -> (String, String, String) {
    (
        "agent_render_warning".to_owned(),
        repo.to_owned(),
        source(tree, repo, file),
    )
}

/// The lines of `text`, sorted: the standalones are projected at once, so what two of them report comes in either
/// order.
fn sorted_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    lines
}

/// Whether any harness holds an agent copy.
fn agent_copies(tree: &TempTree) -> bool {
    [".claude/agents", ".codex/agents", ".opencode/agent"]
        .iter()
        .any(|dir| !snapshot(&tree.workspace_dir().join(dir)).is_empty())
}

#[test]
fn overrides_naming_no_agent_are_warned_of_once_after_finalization_and_the_target_succeeds() {
    let tree = agents_fixture(
        "all",
        &[(
            "tools",
            vec![("agents/alpha.md", AGENT), ("index.md", b"context\n")],
        )],
        &["alpha", "ghost", "Zed"],
    );
    // The agent pass renders alpha under its override, whose tier maps no Codex model: one warning record and
    // its event, and no copy on any harness.
    let alpha = unmapped_record(&tree, "tools", "agents/alpha.md", "alpha");
    let ended = run(&tree, true);
    ended.assert_succeeded("json");
    assert_eq!(ended.stderr, alpha);
    let rows = json_rows(&ended);
    assert_eq!(
        agent_pass_events(&rows),
        [unmapped_event(&tree, "tools", "agents/alpha.md")]
    );
    assert!(!agent_copies(&tree));
    assert_eq!(
        override_warnings(&rows),
        [&json!({
            "type": "repo_action", "repo": "agent_model_overrides", "location": "",
            "action": WARNING, "detail": detail("'Zed', 'ghost'"),
        })]
    );
    let position =
        |found: &dyn Fn(&Value) -> bool| rows.iter().position(found).expect("the event is present");
    let warning = position(&|e| e["action"] == WARNING);
    let finalized = rows
        .iter()
        .rposition(|e| {
            e["action"] == "workspace_excludes_updated" || e["action"] == "exclude_block_created"
        })
        .expect("finalization events");
    let completed = position(&|e| e["type"] == "target_completed" && e["target"] == "standalone/");
    assert!(finalized < warning && warning < completed, "{rows:?}");
    assert_eq!(rows[completed]["success"], true);
    assert!(
        rows[warning..completed]
            .iter()
            .any(|e| e["action"] == "agents_winter_updated"),
        "the context file renders after the check: {rows:?}"
    );

    let text = run(&tree, false);
    text.assert_succeeded("text");
    assert_eq!(text.stderr, alpha);
    assert!(
        text.stdout
            .lines()
            .any(|line| line == format!("[tools] agent_render_warning {}", unmapped("alpha"))),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout.lines().any(|line| line
            == format!(
                "[agent_model_overrides] {WARNING} {}",
                detail("'Zed', 'ghost'")
            )),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout.contains("✓ standalone/ done"),
        "{}",
        text.stdout
    );
}

#[test]
fn without_overrides_nothing_is_read_or_reported() {
    // Under `none` no projection step reads an agent, and the check reads those of every extension, so a record
    // of the file that is not UTF-8 can only be the check's.
    let standalones = [(
        "tools",
        vec![("agents/alpha.md", AGENT), ("agents/bad.md", &b"\xff"[..])],
    )];
    let tree = agents_fixture("none", &standalones, &[]);
    let rows = run(&tree, true).events(0, "no overrides");
    assert!(override_warnings(&rows).is_empty(), "{rows:?}");
    assert_eq!(agent_pass_events(&rows), []);

    let tree = agents_fixture("none", &standalones, &["alpha"]);
    let ended = run(&tree, true);
    ended.assert_succeeded("an override");
    assert_eq!(
        ended.stderr,
        format!(
            "{}: the file is not UTF-8\n",
            source(&tree, "tools", "agents/bad.md")
        )
    );
}

#[test]
fn none_and_all_read_every_extension_s_agents_and_winter_only_a_manifest_s() {
    for (adopt, warned) in [("none", None), ("all", None), ("winter", Some("'alpha'"))] {
        let tree = agents_fixture(
            adopt,
            &[("tools", vec![("agents/alpha.md", AGENT)])],
            &["alpha"],
        );
        // Only `all` projects a standalone that has no manifest, and its agent pass cannot render the override.
        let ended = run(&tree, true);
        ended.assert_succeeded(adopt);
        let rows = json_rows(&ended);
        if adopt == "all" {
            assert_eq!(
                ended.stderr,
                unmapped_record(&tree, "tools", "agents/alpha.md", "alpha")
            );
            assert_eq!(
                agent_pass_events(&rows),
                [unmapped_event(&tree, "tools", "agents/alpha.md")]
            );
        } else {
            assert_eq!(ended.stderr, "", "{adopt}");
            assert_eq!(agent_pass_events(&rows), [], "{adopt}");
        }
        assert!(!agent_copies(&tree), "{adopt}");
        let details: Vec<String> = override_warnings(&rows)
            .iter()
            .map(|e| e["detail"].as_str().expect("detail").to_owned())
            .collect();
        assert_eq!(
            details,
            warned.map(detail).into_iter().collect::<Vec<_>>(),
            "{adopt}"
        );
    }
}

#[test]
fn a_failed_standalone_checkout_leaves_the_check_running_and_warning() {
    let tree = agents_fixture(
        "all",
        &[("tools", vec![("agents/alpha.md", AGENT)])],
        &["alpha", "beta"],
    );
    write(
        &tree,
        CONFIG,
        &read(&tree, CONFIG).replace(
            "[model_tiers.deep]",
            "[[standalone_repository]]\nname = 'gone'\n[model_tiers.deep]",
        ),
    );
    let ended = run(&tree, true);
    ended.assert_reported("the missing source fails its checkout");
    let rows = json_rows(&ended);
    assert!(
        rows.iter()
            .any(|e| e["type"] == "repo_error" && e["repo"] == "gone"),
        "{rows:?}"
    );
    assert_eq!(override_warnings(&rows)[0]["detail"], detail("'beta'"));
}

#[test]
fn an_agent_file_that_does_not_parse_is_skipped_silently_and_its_override_warned_of() {
    let tree = agents_fixture(
        "all",
        &[(
            "tools",
            vec![
                ("agents/alpha.md", AGENT),
                ("agents/broken.md", b"no frontmatter\n"),
            ],
        )],
        &["alpha", "broken"],
    );
    // The check says nothing of the file; the agent pass warns of it, after the override it cannot render.
    let ended = run(&tree, true);
    ended.assert_succeeded("unparsable");
    let broken = source(&tree, "tools", "agents/broken.md");
    assert_eq!(
        ended.stderr,
        format!(
            "{}tools: {broken}: the file does not start with `---`\n",
            unmapped_record(&tree, "tools", "agents/alpha.md", "alpha")
        )
    );
    let rows = json_rows(&ended);
    assert_eq!(
        agent_pass_events(&rows),
        [
            unmapped_event(&tree, "tools", "agents/alpha.md"),
            ("agent_parse_warning".to_owned(), "tools".to_owned(), broken)
        ]
    );
    assert_eq!(override_warnings(&rows).len(), 1, "{rows:?}");
    assert_eq!(override_warnings(&rows)[0]["detail"], detail("'broken'"));
}

#[test]
fn a_non_utf8_agent_file_is_one_warning_record_naming_it() {
    let tree = agents_fixture(
        "all",
        &[(
            "tools",
            vec![("agents/alpha.md", AGENT), ("agents/bad.md", b"\xff")],
        )],
        &["alpha", "bad"],
    );
    let ended = run(&tree, true);
    // The agent pass fails the run on the file it cannot read as text, after the override it cannot render.
    ended.assert_reported("not UTF-8");
    let path = tree.workspace_dir().join("tools/agents/bad.md");
    assert_eq!(
        ended.stderr,
        format!(
            "{}{}: the file is not UTF-8\n",
            unmapped_record(&tree, "tools", "agents/alpha.md", "alpha"),
            path.display()
        )
    );
    let rows = json_rows(&ended);
    let errors: Vec<&Value> = rows.iter().filter(|e| e["type"] == "repo_error").collect();
    assert_eq!(
        errors,
        [&json!({
            "type": "repo_error", "repo": "tools",
            "error": format!("{} — the file is not UTF-8", path.display()),
        })]
    );
    assert_eq!(
        agent_pass_events(&rows),
        [unmapped_event(&tree, "tools", "agents/alpha.md")]
    );
    assert!(
        rows.iter().any(|e| e["type"] == "target_completed"
            && e["target"] == "standalone/"
            && e["success"] == false),
        "{rows:?}"
    );
    assert_eq!(override_warnings(&rows)[0]["detail"], detail("'bad'"));
}

#[test]
fn a_manifest_whose_hooks_is_no_table_is_one_warning_record_naming_the_extension() {
    let tree = agents_fixture(
        "all",
        &[
            (
                "tools",
                vec![
                    ("agents/alpha.md", AGENT),
                    ("winter-ext.toml", b"hooks = 1\n"),
                ],
            ),
            ("kit", vec![("agents/beta.md", AGENT)]),
        ],
        &["alpha", "beta"],
    );
    let ended = run(&tree, false);
    // The projection fails the run on the manifest it cannot load.
    ended.assert_reported("hooks not a table");
    // The skill pass and the agent pass report the manifest first; the agent pass of kit warns of the override it
    // cannot render; the exclude step reports the manifest; the check adds its one record; the workspace hook step
    // reports the manifest again after the standalone target.
    let projected = format!(
        "[tools] ERROR: hooks must be a table, found integer\n\
         [tools] ERROR: hooks must be a table, found integer\n\
         {}",
        unmapped_record(&tree, "kit", "agents/beta.md", "beta")
    );
    let (first, rest) = ended
        .stderr
        .split_at_checked(projected.len())
        .unwrap_or_else(|| panic!("{}", ended.stderr));
    assert_eq!(sorted_lines(first), sorted_lines(&projected));
    assert_eq!(
        rest,
        "[tools] ERROR: hooks must be a table, found integer\n\
         tools: the manifest's `hooks` is not a table\n\
         ✗ standalone/ failed\n\
         [tools] ERROR: hooks must be a table, found integer\n"
    );
    assert!(
        ended
            .stdout
            .lines()
            .any(|line| line == format!("[kit] agent_render_warning {}", unmapped("beta"))),
        "{}",
        ended.stdout
    );
    assert!(
        ended.stdout.contains(&detail("'alpha'")),
        "{}",
        ended.stdout
    );
}

#[test]
fn a_name_declared_twice_satisfies_its_override_without_a_message() {
    let named = b"---\nname: alpha\ndescription: d\n---\nbody\n" as &[u8];
    for standalones in [
        vec![(
            "tools",
            vec![("agents/alpha.md", AGENT), ("agents/other.md", named)],
        )],
        vec![
            ("tools", vec![("agents/alpha.md", AGENT)]),
            ("kit", vec![("agents/other.md", named)]),
        ],
    ] {
        let tree = agents_fixture("all", &standalones, &["alpha"]);
        // The agent pass cannot render the override for either file that declares the name.
        let other = standalones.last().expect("a standalone").0;
        let ended = run(&tree, true);
        ended.assert_succeeded("a repeated name");
        let records = format!(
            "{}{}",
            unmapped_record(&tree, "tools", "agents/alpha.md", "alpha"),
            unmapped_record(&tree, other, "agents/other.md", "alpha")
        );
        let rows = json_rows(&ended);
        let mut events = agent_pass_events(&rows);
        let mut expected = [
            unmapped_event(&tree, "tools", "agents/alpha.md"),
            unmapped_event(&tree, other, "agents/other.md"),
        ];
        if other == "tools" {
            // One standalone reports its files in the order of their names.
            assert_eq!(ended.stderr, records);
        } else {
            assert_eq!(sorted_lines(&ended.stderr), sorted_lines(&records));
            events.sort();
            expected.sort();
        }
        assert_eq!(events, expected);
        assert!(override_warnings(&rows).is_empty(), "{rows:?}");
    }
}

#[test]
fn a_skipped_standalone_target_checks_no_override() {
    let tree = agents_fixture("all", &[], &["ghost"]);
    let rows = run(&tree, true).events(0, "skipped target");
    assert!(
        !rows
            .iter()
            .any(|e| e["type"] == "target_started" && e["target"] == "standalone/")
    );
    assert!(override_warnings(&rows).is_empty(), "{rows:?}");
}

#[test]
fn an_agents_dir_that_is_no_string_is_one_warning_record_naming_the_extension() {
    let tree = agents_fixture(
        "all",
        &[
            (
                "tools",
                vec![
                    ("agents/alpha.md", AGENT),
                    ("winter-ext.toml", b"agents_dir = 1\n"),
                ],
            ),
            ("kit", vec![("agents/beta.md", AGENT)]),
        ],
        &["alpha", "beta"],
    );
    let ended = run(&tree, false);
    // The agent pass of tools fails the run on it; that of kit warns of the override it cannot render; the check
    // adds its one record.
    ended.assert_reported("agents_dir not a string");
    let projected = format!(
        "[tools] ERROR: agents_dir of tools must be a string, found integer\n{}",
        unmapped_record(&tree, "kit", "agents/beta.md", "beta")
    );
    let (first, rest) = ended
        .stderr
        .split_at_checked(projected.len())
        .unwrap_or_else(|| panic!("{}", ended.stderr));
    assert_eq!(sorted_lines(first), sorted_lines(&projected));
    assert_eq!(
        rest,
        "agents_dir of tools must be a string, found integer\n\
         ✗ standalone/ failed\n"
    );
    assert!(
        ended
            .stdout
            .lines()
            .any(|line| line == format!("[kit] agent_render_warning {}", unmapped("beta"))),
        "{}",
        ended.stdout
    );
    assert!(
        ended.stdout.contains(&detail("'alpha'")),
        "{}",
        ended.stdout
    );
}
