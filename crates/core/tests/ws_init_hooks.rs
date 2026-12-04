//! The workspace hook of `ws init` through its public command, with real hook scripts inside an isolated tree.
use std::fs;
use std::path::PathBuf;

use serde_json::Value;
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const LOG: &str = "hooks.log";
/// A hook body that logs the extension's name and its working directory.
const LOGGING: &str = "printf '%s %s\\n' \"$(basename \"$WINTER_EXT_DIR\")\" \"$PWD\" >>'{log}'";
const SAFETY: &str = "<!-- >>> winter-workspace/safety (managed by winter) -->\nold\n<!-- <<< winter-workspace/safety -->\n";

/// A workspace whose root is a repository holding a stale safety block, with the seeded project `api` and the
/// standalone extensions `names`, each a local repository whose `on_workspace_reconcile` runs `body`, in which
/// `{log}` names the log outside the workspace.
struct Fixture {
    tree: TempTree,
}

impl Fixture {
    fn new(names: &[(&str, &str)]) -> Self {
        let tree = TempTree::new().expect("isolated tree");
        let mut config = String::from(
            "[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n",
        );
        for (name, _) in names {
            config.push_str(&format!("[[standalone_repository]]\nname = '{name}'\n"));
        }
        WorkspaceBuilder::new(&tree)
            .config(&config)
            .file("AGENTS.md", SAFETY.as_bytes())
            .seeded_project("api", &[])
            .root_repository("")
            .build()
            .expect("workspace");
        let git = Git::new(&tree).expect("git");
        for (name, body) in names {
            let source = tree.workspace_dir().join(name);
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
            let body = body.replace("{log}", &tree.root().join(LOG).display().to_string());
            tree.executable(&source.join("hook"), &format!("#!/bin/sh\n{body}\n"))
                .expect("executable hook");
        }
        Self { tree }
    }

    /// What the hooks logged; empty when none ran.
    fn logged(&self) -> String {
        fs::read_to_string(self.tree.root().join(LOG)).unwrap_or_default()
    }

    fn root(&self) -> PathBuf {
        self.tree.workspace_dir()
    }

    fn run(&self, args: &[&str]) -> Ended {
        InProcess::in_tree(&self.tree, args).run()
    }
}

fn position(events: &[Value], matches: impl Fn(&Value) -> bool, subject: &str) -> usize {
    events
        .iter()
        .position(matches)
        .unwrap_or_else(|| panic!("no {subject}: {events:#?}"))
}

fn hook_started(events: &[Value], repo: &str) -> usize {
    position(
        events,
        |event| {
            event["type"] == "cmd_started"
                && event["repo"] == repo
                && event["command"] == "hook on_workspace_reconcile"
        },
        &format!("hook start of {repo}"),
    )
}

fn hook_ran(events: &[Value], repo: &str) -> usize {
    position(
        events,
        |event| {
            event["type"] == "repo_action" && event["repo"] == repo && event["action"] == "hook_ran"
        },
        &format!("hook_ran of {repo}"),
    )
}

fn target(events: &[Value], kind: &str, name: &str) -> usize {
    position(
        events,
        |event| event["type"] == kind && event["target"] == name,
        &format!("{kind} {name}"),
    )
}

fn agents_md_updated(events: &[Value]) -> usize {
    position(
        events,
        |event| event["type"] == "repo_action" && event["action"] == "agents_md_updated",
        "agents_md_updated",
    )
}

fn hook_starts(events: &[Value]) -> usize {
    events
        .iter()
        .filter(|event| {
            event["type"] == "cmd_started" && event["command"] == "hook on_workspace_reconcile"
        })
        .count()
}

fn safety_refreshed(f: &Fixture) -> bool {
    let agents = fs::read_to_string(f.root().join("AGENTS.md")).expect("AGENTS.md");
    !agents.contains("\nold\n") && agents.contains("winter-workspace/safety")
}

#[test]
fn bare_init_runs_each_workspace_hook_once_after_the_standalones_and_before_the_safety_refresh() {
    let f = Fixture::new(&[("a", LOGGING), ("b", LOGGING)]);

    let events = f.run(&["ws", "init", "--json"]).events(0, "ws init");

    let root = f.root().display().to_string();
    assert_eq!(f.logged(), format!("a {root}\nb {root}\n"));
    assert_eq!(hook_starts(&events), 2, "{events:#?}");
    let standalones = target(&events, "target_completed", "standalone/");
    let safety = agents_md_updated(&events);
    let (a, b) = (hook_started(&events, "a"), hook_started(&events, "b"));
    assert!(standalones < a && a < hook_ran(&events, "a"), "{events:#?}");
    assert!(
        hook_ran(&events, "a") < b && b < hook_ran(&events, "b"),
        "{events:#?}"
    );
    assert!(hook_ran(&events, "b") < safety, "{events:#?}");
    for repo in ["a", "b"] {
        assert_eq!(events[hook_ran(&events, repo)]["location"], root.as_str());
        assert_eq!(
            events[hook_ran(&events, repo)]["detail"],
            "on_workspace_reconcile"
        );
    }
}

#[test]
fn all_runs_the_workspace_hook_once_before_the_first_environment_and_a_target_never() {
    let f = Fixture::new(&[("a", LOGGING), ("b", LOGGING)]);

    for env in ["feat", "alpha"] {
        let events = f
            .run(&["ws", "init", env, "--json"])
            .events(0, "ws init <env>");
        assert_eq!(hook_starts(&events), 0, "{env}: {events:#?}");
    }
    assert_eq!(f.logged(), "");

    let events = f
        .run(&["ws", "init", "--all", "--json"])
        .events(0, "ws init --all");

    let root = f.root().display().to_string();
    assert_eq!(f.logged(), format!("a {root}\nb {root}\n"));
    assert_eq!(hook_starts(&events), 2, "{events:#?}");
    let first = target(&events, "target_started", "alpha");
    assert!(first < target(&events, "target_started", "feat"));
    assert!(hook_ran(&events, "b") < first, "{events:#?}");
}

#[test]
fn a_failing_workspace_hook_fails_the_run_names_its_extension_and_the_safety_block_is_still_refreshed()
 {
    let f = Fixture::new(&[("bad", "echo broken; exit 3"), ("good", LOGGING)]);

    let ended = f.run(&["ws", "init", "--json"]);

    ended.assert_reported("a failing workspace hook");
    assert_eq!(ended.stderr, "");
    let events: Vec<Value> = ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect();
    let error = position(
        &events,
        |event| event["type"] == "repo_error" && event["repo"] == "bad",
        "repo_error of bad",
    );
    assert!(
        events[error]["error"]
            .as_str()
            .is_some_and(|text| text.contains("on_workspace_reconcile")),
        "{events:#?}"
    );
    assert!(error < hook_ran(&events, "good"), "{events:#?}");
    assert_eq!(f.logged(), format!("good {}\n", f.root().display()));
    let completed: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "target_completed")
        .map(|event| {
            (
                event["target"].as_str().expect("target"),
                event["success"].as_bool(),
            )
        })
        .collect();
    assert_eq!(
        completed,
        [("projects/", Some(true)), ("standalone/", Some(true))]
    );
    assert!(
        hook_ran(&events, "good") < agents_md_updated(&events),
        "{events:#?}"
    );
    assert!(safety_refreshed(&f));
}

#[test]
fn the_workspace_hook_sees_ambient_environment_variables_unchanged_beside_its_own() {
    let f = Fixture::new(&[(
        "a",
        "printf '%s|%s|%s|%s|%s\\n' \"$WINTER_ENV\" \"$WINTER_ENV_INDEX\" \"$WINTER_PORT_BASE\" \
         \"$WINTER_WORKSPACE_DIR\" \"$WINTER_WORKSPACE_PORT_BASE\" >>'{log}'",
    )]);

    InProcess::in_tree(&f.tree, &["ws", "init", "--json"])
        .env("WINTER_ENV", "other")
        .env("WINTER_ENV_INDEX", "9")
        .env("WINTER_PORT_BASE", "1")
        .run()
        .events(0, "ws init");

    assert_eq!(
        f.logged(),
        format!("other|9|1|{}|4000\n", f.root().display())
    );
}
