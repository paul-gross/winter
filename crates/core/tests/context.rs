//! `context`: one topic of the compiled guidance, printed without a workspace.

use winter_workspace_core::{CommandError, ContextError, Termination, eager_text};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::InProcess;

fn printed(args: &[&str]) -> String {
    let ended = InProcess::new(&[&["context"], args].concat()).run();
    assert!(
        matches!(ended.termination, Termination::Success),
        "{args:?}"
    );
    assert_eq!(ended.stderr, "", "{args:?}");
    ended.stdout
}

#[test]
fn no_topic_prints_the_title_of_the_root_a_blank_line_and_the_served_text() {
    let stdout = printed(&[]);

    let body = stdout
        .strip_prefix("Workspace guidance\n\n")
        .expect("the title of root, then a blank line");
    assert!(body.starts_with(eager_text()), "{body}");
    assert!(body.ends_with('\n') && !body.ends_with("\n\n"));
}

#[test]
fn the_topics_topic_prints_the_generated_listing() {
    let stdout = printed(&["topics"]);

    assert!(stdout.starts_with("Workspace topics\n\n"), "{stdout}");
    assert!(
        stdout.contains("- `winter-workspace context context` — "),
        "{stdout}"
    );
    assert!(
        stdout.contains("- `winter-workspace context topics` — "),
        "{stdout}"
    );
}

#[test]
fn the_context_topic_prints_only_itself() {
    let stdout = printed(&["context"]);

    assert!(stdout.starts_with("The context command\n\n"), "{stdout}");
    assert!(stdout.contains("winter:/workspace/<id>"), "{stdout}");
    assert!(!stdout.contains("Workspace safety"), "{stdout}");
}

#[test]
fn a_text_that_ends_with_a_line_break_is_followed_by_no_second_one() {
    let stdout = printed(&["safety"]);

    assert_eq!(
        stdout,
        format!("Workspace safety rules\n\n{}", eager_text())
    );
    assert!(!stdout.ends_with("\n\n"));
}

#[test]
fn the_dashboard_topic_names_what_the_next_refresh_and_what_a_restart_reads() {
    let stdout = printed(&["dashboard"]);

    assert!(stdout.starts_with("The terminal dashboard\n\n"), "{stdout}");
    assert!(
        stdout.contains("`[keybindings]` can change those actions"),
        "{stdout}"
    );
    assert!(
        stdout.contains("binding is native only when its key occurs nowhere"),
        "{stdout}"
    );
    assert!(
        stdout.contains("takes precedence over a conflicting native binding"),
        "{stdout}"
    );
    assert!(
        stdout.contains("including a non-prefix position, the single-key action is instead dispatched before screen navigation"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Sequence prefixes are also matched before screen keys"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("applies no `[keybindings]` table"),
        "{stdout}"
    );
    let (_, workspace) = stdout.split_once("### Workspace").expect("the section");
    let (workspace, _) = workspace
        .split_once("### Environment")
        .expect("the next section");
    assert!(
        workspace.contains("In older versions `M` opened Agent Matrix. Use `3` now"),
        "{workspace}"
    );
    let (_, history) = stdout.split_once("### Diagnostics").expect("the section");
    let (history, _) = history.split_once("## Layouts").expect("the next section");
    assert!(
        history.contains("recorded in history without a notice"),
        "{history}"
    );
    let (_, freshness) = stdout.split_once("## Freshness").expect("the section");
    let (next, restart) = freshness
        .split_once("only when the dashboard is started again")
        .expect("the two lists");
    assert!(next.contains("take effect at the next refresh"), "{next}");
    for setting in [
        "[[project_repository]]",
        "[[standalone_repository]]",
        "main_branch",
        "pinned",
        "Environments created or destroyed",
        "Service status and repository badges refresh independently",
    ] {
        assert!(next.contains(setting), "{setting}: {next}");
    }
    for setting in [
        "[tui.dashboard] layout",
        "[keybindings]",
        "environment and repository drilldowns",
    ] {
        assert!(restart.contains(setting), "{setting}: {restart}");
    }
    assert!(
        restart.contains("the keymap is loaded at launch, not rebuilt by a refresh"),
        "{restart}"
    );
}

#[test]
fn the_dashboard_topic_serves_agent_view_navigation_refresh_and_init_guidance() {
    let stdout = printed(&["dashboard"]);
    let (_, agent) = stdout.split_once("### Agent view").expect("agent view");
    let (agent, _) = agent.split_once("### Diagnostics").expect("next section");
    for text in [
        "`winter-workspace inspect agents`",
        "`[stale]` or `[missing]`",
        "`r` reread",
        "`I` runs `winter-workspace setup` with no arguments",
        "non-interactive",
        "empty stdin and `GIT_TERMINAL_PROMPT=0`",
        "waits for the run to finish",
        "load error",
        "Switching tabs leaves the run active",
        "scroll the page vertically",
        "pan them horizontally",
        "`q` quits",
    ] {
        assert!(agent.contains(text), "{text}: {agent}");
    }
}

#[test]
fn json_is_one_document_whose_text_is_the_served_text_and_whose_next_is_the_references_in_order() {
    let document = InProcess::new(&["context", "safety", "--json"])
        .run()
        .document("safety");

    assert_eq!(document["id"], "safety");
    assert_eq!(document["title"], "Workspace safety rules");
    assert_eq!(document["text"], eager_text());
    assert_eq!(document["next"], serde_json::json!(["root", "topics"]));

    let root = InProcess::new(&["context", "--json"])
        .run()
        .document("root");
    assert_eq!(root["id"], "root");
    let next: Vec<&str> = root["next"]
        .as_array()
        .expect("an array")
        .iter()
        .map(|id| id.as_str().expect("a string"))
        .collect();
    assert_eq!(next[..2], ["topics", "context"]);
    let human = printed(&[]);
    assert_eq!(
        human,
        format!("Workspace guidance\n\n{}", root["text"].as_str().unwrap())
    );
}

#[test]
fn an_unknown_topic_ends_as_a_context_error_with_nothing_on_stdout() {
    for id in [
        "Context",
        "ROOT",
        "context/",
        "../x",
        "",
        "workspace/context",
        "ws",
        "ws/index",
        "agents",
        "graph",
        "space",
        "clean",
        "setup/walkthrough",
    ] {
        for json in [false, true] {
            let mut args = vec!["context", id];
            if json {
                args.push("--json");
            }
            let ended = InProcess::new(&args).run();

            assert_eq!(ended.stdout, "", "{args:?}");
            assert_eq!(ended.termination.exit_code(), 1, "{args:?}");
            let Termination::Command(error) = ended.termination else {
                panic!("{args:?}: not a command error");
            };
            let CommandError::Context(ContextError::UnknownTopic { id: named }) = *error else {
                panic!("{args:?}: not a context error");
            };
            assert_eq!(named, id);
            let message =
                CommandError::Context(ContextError::UnknownTopic { id: named }).to_string();
            assert!(message.contains(&format!("{id:?}")), "{message}");
            assert!(
                message.contains("`winter-workspace context topics`"),
                "{message}"
            );
        }
    }
}

#[test]
fn a_workspace_whose_configuration_does_not_parse_changes_nothing_and_prints_the_same_text() {
    let outside = printed(&["safety"]);
    let tree = TempTree::new().expect("a tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("this is = = not toml\n[")
        .build()
        .expect("a workspace")
        .root;
    let before = snapshot(&root);

    let ended = InProcess::new(&["context", "safety"]).cwd(&root).run();

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(ended.stdout, outside);
    assert_eq!(ended.stderr, "");
    assert_eq!(snapshot(&root), before);
}

#[test]
fn the_guide_topic_lists_exactly_its_five_leaves() {
    let document = InProcess::new(&["context", "guide", "--json"])
        .run()
        .document("guide");

    assert_eq!(
        document["next"],
        serde_json::json!([
            "guide/walkthrough",
            "guide/contributing",
            "guide/project-setup",
            "guide/service-discovery",
            "guide/service-orchestration"
        ])
    );
}

#[test]
fn the_walkthrough_names_init_then_repo_add_then_setup() {
    let stdout = printed(&["guide/walkthrough"]);

    let at = |command: &str| {
        stdout
            .find(&format!("`winter-workspace {command}"))
            .unwrap_or_else(|| panic!("no {command}"))
    };
    let (init, add, reconcile) = (at("init`"), at("repo add "), at("setup`"));
    assert!(init < add && add < reconcile, "{init} {add} {reconcile}");
}

#[test]
fn the_walkthrough_refers_to_service_discovery_where_it_records_the_services() {
    let stdout = printed(&["guide/walkthrough"]);

    let (_, step) = stdout
        .split_once("Record the application's services")
        .expect("the step that records the services");
    let step = step.split("\n## ").next().expect("the step's body");
    assert!(
        step.contains("`winter-workspace context guide/service-discovery`"),
        "{step}"
    );
}

/// The lines of `guide/service-orchestration` that are the entry of `backend`.
fn backend_lines(backend: &str) -> Vec<String> {
    let entry = format!("- `{backend}`:");
    printed(&["guide/service-orchestration"])
        .lines()
        .filter(|line| line.starts_with(&entry))
        .map(str::to_owned)
        .collect()
}

#[test]
fn service_orchestration_describes_the_docker_provider() {
    let stdout = printed(&["guide/service-orchestration"]);

    assert!(stdout.contains("## Docker"), "{stdout}");
    assert!(
        stdout.contains(".winter/config/service-docker/config.toml"),
        "{stdout}"
    );
    assert!(stdout.contains("WSD_PORT_<NAME>"), "{stdout}");
    assert!(stdout.contains("WSD_UP_POLL_INTERVAL"), "{stdout}");
    assert!(!stdout.contains("does not yet hold docker"), "{stdout}");
}

#[test]
fn service_orchestration_describes_the_process_compose_provider() {
    let stdout = printed(&["guide/service-orchestration"]);

    assert_eq!(
        backend_lines("process-compose"),
        ["- `process-compose`: this build holds this backend; see process-compose, below."]
    );
    assert!(stdout.contains("## process-compose"), "{stdout}");
    assert!(
        stdout.contains(".winter/config/service-process-compose/config.toml"),
        "{stdout}"
    );
    assert!(stdout.contains("1.122.0"), "{stdout}");
    assert!(
        !stdout
            .lines()
            .any(|line| line.contains("process-compose") && line.contains("does not yet hold")),
        "{stdout}"
    );
}

#[test]
fn service_orchestration_describes_the_tmux_provider() {
    let stdout = printed(&["guide/service-orchestration"]);

    assert_eq!(
        backend_lines("tmux"),
        [
            "- `tmux`: this build holds this backend; `.winter/config/service-tmux/config.toml` activates it; see tmux, below."
        ]
    );
    assert!(stdout.contains("## tmux"), "{stdout}");
    assert!(
        stdout.contains(".winter/config/service-tmux/config.toml"),
        "{stdout}"
    );
    assert!(
        stdout.contains("tmux -L winter attach -t '=<session>:'"),
        "{stdout}"
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line.contains("tmux") && line.contains("does not yet hold")),
        "{stdout}"
    );
}

#[test]
fn the_service_topics_say_docker_process_compose_and_tmux_are_built_in() {
    for topic in [
        "service/up",
        "service/down",
        "service/status",
        "service/restart",
        "service/logs",
    ] {
        let stdout = printed(&[topic]);
        let flat = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("Docker, process-compose, and tmux are the providers built in"),
            "{topic}: {stdout}"
        );
        assert!(
            flat.contains("`.winter/config/service-process-compose/config.toml`"),
            "{topic}: {stdout}"
        );
        assert!(!flat.contains("activates nothing"), "{topic}");
    }
}

#[test]
fn the_setup_topic_names_the_context_file_its_adoption_mode_and_the_legacy_file() {
    let stdout = printed(&["setup"]);

    for name in ["AGENTS.winter.md", "adopt_extensions", "CLAUDE.winter.md"] {
        assert!(stdout.contains(name), "{name}: {stdout}");
    }
}

#[test]
fn the_prune_topic_names_the_declared_excludes() {
    let stdout = printed(&["prune"]);

    assert!(stdout.contains("[excludes]"), "{stdout}");
}
