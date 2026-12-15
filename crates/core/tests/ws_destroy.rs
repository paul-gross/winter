//! `env destroy` through its command, against the host's git in fixture workspaces: what it selects and in
//! which order, what it refuses before doing anything, when it asks, and how a run over several environments
//! ends.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, EnvNameError, SelectionError, Termination};
use winter_workspace_test_support::{
    CommitSpec, TempTree, WorkspaceBuilder, snapshot, snapshot_outside_git,
};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const ENVS: [&str; 3] = ["alpha", "apple", "beta"];

const STATE: &str = ".winter/state.toml";

/// A workspace that declares `api`, with the environments `alpha`, `apple`, and `beta` holding a worktree of
/// it, and each of them and `gone`, which has no directory, recorded.
fn fixture() -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    let seed = CommitSpec {
        message: "seed".into(),
        files: vec![("README".into(), b"fixture\n".to_vec())],
        ..CommitSpec::default()
    };
    let mut builder = WorkspaceBuilder::new(&tree)
        .config("[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n")
        .state("[env_index]\nalpha = 1\napple = 2\nbeta = 3\ngone = 4\n")
        .root_repository("")
        .remote("api", vec![seed])
        .project("api");
    for env in ENVS {
        builder = builder.env_worktree(env, "api");
    }
    builder.build().expect("a workspace");
    tree
}

fn path(tree: &TempTree, relative: &str) -> PathBuf {
    tree.workspace_dir().join(relative)
}

fn state(tree: &TempTree) -> String {
    fs::read_to_string(path(tree, STATE)).expect("the state file")
}

fn destroy(tree: &TempTree, arguments: &[&str], stdin: &str) -> Ended {
    InProcess::new(&[&["env", "destroy"], arguments].concat())
        .cwd(&tree.workspace_dir())
        .pinned(&tree.env())
        .stdin(stdin.as_bytes())
        .run()
}

/// Puts a `git` before the host's on the pinned `PATH` that records each call and passes it on, and answers
/// where it records.
fn record_git(tree: &TempTree) -> PathBuf {
    let record = tree.root().join("calls/git");
    let stub = tree.root().join("bin/git");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >>'{}'\nPATH=${{PATH#*:}}\nexport PATH\nexec git \"$@\"\n",
        record.display()
    );
    fs::write(&stub, script).expect("the stand-in");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("an executable");
    record
}

/// The human stdout of the teardown of one clean environment of the fixture.
/// The rows of a provision teardown of `env` that finds no handler.
fn provisioned(env: &str) -> String {
    format!(
        "[{env}] provision_teardown_started data → resource\n\
         [{env}] provision_subtarget_started\n[{env}] provision_no_handlers\n\
         [{env}] provision_subtarget_started\n[{env}] provision_no_handlers\n\
         [{env}] provision_teardown_finished ok\n"
    )
}

fn destroyed(tree: &TempTree, env: &str) -> String {
    format!(
        "→ {env}\n{}[api] worktree removed at {}\n[{env}] env directory removed at {}\n✓ {env} done\n",
        provisioned(env),
        path(tree, &format!("{env}/api")).display(),
        path(tree, env).display(),
    )
}

fn provision(env: &str, location: impl std::fmt::Display, action: &str, detail: &str) -> Value {
    json!({
        "type": "repo_action", "repo": env, "location": location.to_string(),
        "action": action, "detail": detail,
    })
}

fn question(names: &str, count: usize) -> String {
    format!("This will destroy {count} environment(s): {names}\nContinue? [y/N]: ")
}

#[test]
fn a_dot_dot_dot_projects_or_slash_pattern_is_refused_before_prompt_git_or_write() {
    for pattern in [".", "..", "projects", "a/b"] {
        for others in [&[][..], &["alpha", "b*"][..]] {
            let tree = fixture();
            let record = record_git(&tree);
            let before = snapshot(&tree.workspace_dir());
            let subject = format!("{pattern} after {others:?}");

            let ended = destroy(&tree, &[others, &[pattern]].concat(), "y\n");

            let Termination::Command(error) = ended.wrote_nothing(1, &subject) else {
                panic!("{subject}: no command error");
            };
            match pattern {
                "a/b" => assert!(
                    matches!(
                        *error,
                        CommandError::Selection(SelectionError::NotBareName { .. })
                    ),
                    "{subject}: {error:?}"
                ),
                "projects" => assert!(
                    matches!(*error, CommandError::EnvName(EnvNameError::Reserved { .. })),
                    "{subject}: {error:?}"
                ),
                _ => assert!(
                    matches!(
                        *error,
                        CommandError::EnvName(EnvNameError::LeadingDot { .. })
                    ),
                    "{subject}: {error:?}"
                ),
            }
            assert!(!record.exists(), "{subject}: git ran");
            assert_eq!(snapshot(&tree.workspace_dir()), before, "{subject}");
        }
    }
}

#[test]
fn a_refused_pattern_is_reported_before_an_unreadable_registry() {
    let tree = fixture();
    fs::write(path(&tree, STATE), "[env_index\n").expect("a broken state file");

    let refused = destroy(&tree, &["a/b"], "").wrote_nothing(1, "a refused pattern");
    assert!(matches!(refused, Termination::Command(_)), "{refused:?}");

    let unread = destroy(&tree, &["alpha"], "").wrote_nothing(1, "a broken registry");
    assert!(matches!(unread, Termination::Config(_)), "{unread:?}");
    assert!(path(&tree, "alpha/api/README").is_file());
}

#[test]
fn a_glob_match_that_can_address_no_environment_is_refused_with_nothing_done() {
    let tree = fixture();
    fs::create_dir_all(path(&tree, "a..b/api")).expect("an environment present");
    let recorded = format!("{}\"a..b\" = 5\n", state(&tree));
    fs::write(path(&tree, STATE), recorded).expect("the state file");
    let before = snapshot(&tree.workspace_dir());

    let ended = destroy(&tree, &["a*"], "y\n").wrote_nothing(1, "a bad match");

    assert!(
        matches!(&ended, Termination::Command(error)
            if matches!(**error, CommandError::EnvName(EnvNameError::NotABranchName { .. }))),
        "{ended:?}"
    );
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

#[test]
fn a_literal_that_names_no_directory_and_no_record_is_unknown_and_nothing_is_done() {
    let tree = fixture();
    let record = record_git(&tree);
    let before = snapshot(&tree.workspace_dir());

    let ended = destroy(&tree, &["alpha", "nosuch"], "y\n").wrote_nothing(1, "unknown");

    assert!(
        matches!(&ended, Termination::Command(error) if matches!(
            &**error,
            CommandError::Selection(SelectionError::UnknownEnv { env, .. }) if env == "nosuch"
        )),
        "{ended:?}"
    );
    assert!(!record.exists(), "git ran");
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

#[test]
fn a_literal_whose_directory_is_gone_and_whose_record_remains_is_released() {
    let tree = fixture();

    let ended = destroy(&tree, &["gone"], "");

    ended.assert_success("a recovery");
    assert_eq!(
        ended.stdout,
        "→ gone\n[gone] env directory already gone: index 4 released\n✓ gone done\n"
    );
    assert!(!state(&tree).contains("gone"), "{}", state(&tree));
    assert!(state(&tree).contains("alpha = 1"), "{}", state(&tree));
}

#[test]
fn literals_are_destroyed_first_then_glob_matches_by_name_after_one_confirmation() {
    let tree = fixture();

    let ended = destroy(&tree, &["beta", "a*"], "y\n");

    ended.assert_success("a confirmed run");
    assert_eq!(
        ended.stdout,
        format!(
            "{}{}",
            question("beta, alpha, apple", 3),
            ["beta", "alpha", "apple"]
                .map(|env| destroyed(&tree, env))
                .concat()
        )
    );
    for env in ENVS {
        assert!(!path(&tree, env).exists(), "{env}");
        assert!(!state(&tree).contains(env), "{env}: {}", state(&tree));
    }
}

#[test]
fn a_no_or_the_end_of_input_exits_1_with_nothing_done() {
    for answer in ["n\n", "\n", ""] {
        let tree = fixture();
        let record = record_git(&tree);
        let before = snapshot(&tree.workspace_dir());

        let ended = destroy(&tree, &["beta", "a*"], answer);

        assert!(
            matches!(
                ended.termination,
                Termination::Aborted { interrupted: false }
            ),
            "{answer:?}: {:?}",
            ended.termination
        );
        assert_eq!(ended.termination.exit_code(), 1, "{answer:?}");
        assert_eq!(
            ended.stdout,
            question("beta, alpha, apple", 3),
            "{answer:?}"
        );
        assert!(!record.exists(), "{answer:?}: git ran");
        assert_eq!(snapshot(&tree.workspace_dir()), before, "{answer:?}");
    }
}

#[test]
fn one_glob_alone_and_two_literals_each_ask() {
    for (patterns, names, count) in [
        (&["b*"][..], "beta", 1),
        (&["beta", "alpha"][..], "alpha, beta", 2),
    ] {
        let tree = fixture();

        let ended = destroy(&tree, patterns, "");

        assert_eq!(ended.stdout, question(names, count), "{patterns:?}");
        assert!(path(&tree, "beta/api").is_dir(), "{patterns:?}");
    }
}

#[test]
fn a_glob_that_matches_nothing_says_so_on_stdout_under_json_too_and_exits_0() {
    for options in [&[][..], &["--json"][..]] {
        let tree = fixture();
        let before = snapshot(&tree.workspace_dir());

        let ended = destroy(&tree, &[&["zz*", "y?"], options].concat(), "");

        ended.assert_success("no match");
        assert_eq!(
            ended.stdout, "No environments matched: zz* y?\n",
            "{options:?}"
        );
        assert_eq!(snapshot(&tree.workspace_dir()), before, "{options:?}");
    }
}

#[test]
fn force_and_dry_run_skip_the_prompt_and_one_literal_never_prompts() {
    let tree = fixture();
    let before = snapshot_outside_git(&tree.workspace_dir());

    let previewed = destroy(&tree, &["beta", "a*", "--dry-run"], "");

    previewed.assert_success("a dry run");
    assert!(
        previewed.stdout.starts_with("→ beta\n"),
        "{}",
        previewed.stdout
    );
    assert_eq!(previewed.stdout.matches("would remove worktree").count(), 3);
    assert_eq!(snapshot_outside_git(&tree.workspace_dir()), before);

    let one = destroy(&tree, &["beta"], "");
    one.assert_success("one literal");
    assert_eq!(one.stdout, destroyed(&tree, "beta"));

    fs::write(path(&tree, "alpha/api/untracked"), "work\n").expect("an untracked file");
    let forced = destroy(&tree, &["a*", "--force"], "");
    forced.assert_success("a forced run");
    assert_eq!(
        forced.stdout,
        ["alpha", "apple"].map(|env| destroyed(&tree, env)).concat()
    );
    assert!(!path(&tree, "alpha").exists());
}

#[test]
fn a_failed_first_environment_leaves_the_second_attempted_and_the_run_exits_1() {
    let tree = fixture();
    fs::write(path(&tree, "alpha/api/untracked"), "work\n").expect("an untracked file");

    let ended = destroy(&tree, &["alpha", "beta", "--json"], "y\n");

    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stderr, "");
    // Under `--json` the question is still plain text, ahead of the first event.
    let events: Vec<Value> = ended
        .stdout
        .strip_prefix(&question("alpha, beta", 2))
        .expect("the question first")
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect();
    let bounds: Vec<&Value> = events
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("target_started" | "target_completed")
            )
        })
        .collect();
    assert_eq!(
        bounds,
        [
            &json!({"type": "target_started", "target": "alpha"}),
            &json!({"type": "target_completed", "target": "alpha", "success": false}),
            &json!({"type": "target_started", "target": "beta"}),
            &json!({"type": "target_completed", "target": "beta", "success": true}),
        ]
    );
    assert!(path(&tree, "alpha/api/untracked").is_file());
    assert!(!path(&tree, "beta").exists());
}

#[test]
fn json_writes_shape_c_events_alone_on_stdout() {
    let tree = fixture();

    let ended = destroy(&tree, &["beta", "--json"], "");

    assert_eq!(
        ended.events(0, "one literal"),
        [
            json!({"type": "target_started", "target": "beta"}),
            provision(
                "beta",
                path(&tree, "beta").display(),
                "provision_teardown_started",
                "data → resource"
            ),
            provision("beta", "data", "provision_subtarget_started", ""),
            provision("beta", "data", "provision_no_handlers", ""),
            provision("beta", "resource", "provision_subtarget_started", ""),
            provision("beta", "resource", "provision_no_handlers", ""),
            provision(
                "beta",
                path(&tree, "beta").display(),
                "provision_teardown_finished",
                "ok"
            ),
            json!({
                "type": "repo_action", "repo": "api", "location": path(&tree, "beta/api"),
                "action": "worktree_removed", "detail": "",
            }),
            json!({
                "type": "repo_action", "repo": "beta", "location": path(&tree, "beta"),
                "action": "env_removed", "detail": "",
            }),
            json!({"type": "target_completed", "target": "beta", "success": true}),
        ]
    );
}

#[test]
fn failure_and_warning_rows_of_a_run_go_to_stderr_and_the_others_to_stdout() {
    let tree = fixture();
    fs::write(path(&tree, "alpha/api/untracked"), "work\n").expect("an untracked file");
    fs::write(path(&tree, "beta/notes"), "kept\n").expect("a file beside the worktree");

    let ended = destroy(&tree, &["alpha", "beta"], "y\n");

    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}",
        ended.termination
    );
    assert_eq!(
        ended.stdout,
        format!(
            "{}→ alpha\n→ beta\n{}[api] worktree removed at {}\n✓ beta done\n",
            question("alpha, beta", 2),
            provisioned("beta"),
            path(&tree, "beta/api").display()
        )
    );
    assert_eq!(
        ended.stderr,
        format!(
            "[alpha] ERROR: refusing to destroy — dirty worktrees: api. Re-run with --force to bypass.\n\
             ✗ alpha failed\n\
             [beta] warning: kept {}, which still holds: notes\n",
            path(&tree, "beta").display()
        )
    );
}

/// A stdout that refuses its first write and accepts every later one.
#[derive(Default)]
struct RefusesOnce {
    refused: bool,
}

impl Write for RefusesOnce {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.refused {
            return Ok(bytes.len());
        }
        self.refused = true;
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_stdout_that_cannot_be_written_ends_the_run_with_the_later_environments_unattempted() {
    let tree = fixture();
    let before = snapshot_outside_git(&tree.workspace_dir());

    // `--force` asks nothing, so the first write is the first event of `alpha`. The handle would take every
    // later one, so only the ending of the run keeps `beta`.
    let ended = InProcess::new(&["env", "destroy", "alpha", "beta", "--force"])
        .cwd(&tree.workspace_dir())
        .pinned(&tree.env())
        .run_with_stdout(&mut RefusesOnce::default());

    assert!(
        matches!(ended.termination, Termination::BrokenPipe),
        "{:?}",
        ended.termination
    );
    assert_eq!(snapshot_outside_git(&tree.workspace_dir()), before);
}

#[test]
fn a_removed_provider_layout_warns_once_for_each_environment_and_both_are_destroyed() {
    let tree = fixture();
    let old = path(&tree, ".winter/config/winter-service-tmux/config.toml");
    fs::create_dir_all(old.parent().expect("a directory")).expect("the old directory");
    fs::write(&old, "").expect("the old configuration");
    for env in ["alpha", "beta"] {
        let state = path(&tree, &format!("{env}/.winter/logs"));
        fs::create_dir_all(state).expect("provider state");
    }

    let ended = destroy(&tree, &["--force", "alpha", "beta", "--json"], "");

    ended.assert_succeeded("a removed layout");
    let warnings: Vec<&str> = ended.stderr.lines().collect();
    assert_eq!(warnings.len(), 2, "{}", ended.stderr);
    for warning in warnings {
        assert!(
            warning.starts_with("stopping services — service-tmux: "),
            "{warning}"
        );
        assert!(
            warning.contains(&old.display().to_string())
                && warning.contains(".winter/config/service-tmux/config.toml"),
            "{warning}"
        );
    }
    for absent in ["services_stopped", "service_state_removed"] {
        assert!(!ended.stdout.contains(absent), "{}", ended.stdout);
    }
    for env in ["alpha", "beta"] {
        assert!(
            path(&tree, &format!("{env}/.winter/logs")).is_dir(),
            "{env}"
        );
        assert!(!path(&tree, &format!("{env}/api")).exists(), "{env}");
    }
}

#[test]
fn a_workspace_with_no_active_provider_stops_nothing_and_warns_of_nothing() {
    let tree = fixture();

    let ended = destroy(&tree, &["--force", "alpha"], "");

    ended.assert_success("no provider");
    assert_eq!(ended.stdout, destroyed(&tree, "alpha"));
}

#[test]
fn a_dry_run_reports_no_service_stop_and_no_warning_of_one() {
    let tree = fixture();
    let old = path(&tree, ".winter/config/winter-service-tmux/config.toml");
    fs::create_dir_all(old.parent().expect("a directory")).expect("the old directory");
    fs::write(&old, "").expect("the old configuration");

    let ended = destroy(&tree, &["alpha", "--dry-run", "--json"], "");

    ended.assert_success("a dry run");
    assert!(
        !ended.stdout.contains("services_stopped"),
        "{}",
        ended.stdout
    );
}

/// A workspace like [`fixture`] that also declares a data and a resource handler of the feature-environment scope,
/// each appending to `provision.log` beside the workspace, and a resource handler of the workspace scope.
fn with_handlers() -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    let log = tree.root().join("provision.log");
    let seed = CommitSpec {
        message: "seed".into(),
        files: vec![("README".into(), b"fixture\n".to_vec())],
        ..CommitSpec::default()
    };
    let config = format!(
        "[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n\
         [[provision.data]]\nname = 'db'\nscope = 'feature-environment'\napply = 'true'\n\
         destroy = 'echo data $WINTER_ENV >>{log}'\n\
         [[provision.resource]]\nname = 'bucket'\nscope = 'feature-environment'\napply = 'true'\n\
         destroy = 'echo resource $WINTER_ENV >>{log}'\n\
         [[provision.resource]]\nname = 'shared'\nscope = 'workspace'\napply = 'true'\n\
         destroy = 'echo shared >>{log}'\n",
        log = log.display()
    );
    WorkspaceBuilder::new(&tree)
        .config(&config)
        .state("[env_index]\nalpha = 1\n")
        .root_repository("")
        .remote("api", vec![seed])
        .project("api")
        .env_worktree("alpha", "api")
        .build()
        .expect("a workspace");
    tree
}

fn provision_log(tree: &TempTree) -> String {
    fs::read_to_string(tree.root().join("provision.log")).unwrap_or_default()
}

fn actions(ended: &Ended) -> Vec<String> {
    ended
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|event| event["action"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn a_forced_destroy_runs_the_data_and_then_the_resource_destroys_before_the_worktrees_go() {
    let tree = with_handlers();

    let ended = destroy(&tree, &["alpha", "--force", "--json"], "");

    ended.assert_success("a provision teardown");
    assert_eq!(provision_log(&tree), "data alpha\nresource alpha\n");
    let actions = actions(&ended);
    let removed = actions
        .iter()
        .position(|action| action == "worktree_removed")
        .expect("a removal");
    let finished = actions
        .iter()
        .position(|action| action == "provision_teardown_finished")
        .expect("a finish");
    assert!(finished < removed, "{actions:?}");
    assert!(!path(&tree, "alpha/api").exists());
}

#[test]
fn no_provision_teardown_runs_no_handler() {
    let tree = with_handlers();

    let ended = destroy(
        &tree,
        &["alpha", "--force", "--no-provision-teardown", "--json"],
        "",
    );

    ended.assert_success("a skipped provision teardown");
    assert_eq!(provision_log(&tree), "");
    assert!(
        actions(&ended)
            .iter()
            .all(|action| !action.contains("provision")),
        "{}",
        ended.stdout
    );
    assert!(!path(&tree, "alpha/api").exists());
}

#[test]
fn a_dry_run_lists_each_handler_that_would_run_runs_none_and_finishes_ok() {
    let tree = with_handlers();

    let ended = destroy(&tree, &["alpha", "--dry-run", "--json"], "");

    ended.assert_success("a dry run");
    assert_eq!(provision_log(&tree), "");
    let would: Vec<Value> = ended
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["action"] == "would_provision_teardown")
        .collect();
    assert_eq!(would.len(), 2, "{}", ended.stdout);
    for event in &would {
        let detail = event["detail"].as_str().expect("a detail");
        assert!(detail.starts_with("destroy: "), "{detail}");
    }
    assert!(
        ended
            .stdout
            .lines()
            .any(|line| line.contains("provision_teardown_finished") && line.contains("\"ok\"")),
        "{}",
        ended.stdout
    );
    assert!(path(&tree, "alpha/api").exists());

    let skipped = destroy(
        &tree,
        &["alpha", "--dry-run", "--no-provision-teardown", "--json"],
        "",
    );
    skipped.assert_success("a skipped dry run");
    assert!(
        actions(&skipped)
            .iter()
            .all(|action| !action.contains("provision")),
        "{}",
        skipped.stdout
    );
}

#[test]
fn both_flags_are_accepted_together() {
    let tree = with_handlers();

    let ended = destroy(
        &tree,
        &["alpha", "--force", "--strict", "--no-provision-teardown"],
        "",
    );

    ended.assert_success("both flags");
    assert_eq!(provision_log(&tree), "");
}
