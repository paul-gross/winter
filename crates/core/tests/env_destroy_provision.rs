//! The provision teardown of `destroy`, with real handler commands in an isolated tree and a stand-in service
//! provider: what runs and in which order, what each failure does with and without `strict`, and what a dry run
//! reports.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use winter_workspace_core::{
    Action, Backend, Diagnostics, DispatchPorts, InitEvent, Interrupts, Log, Options, OsFiles,
    PinPorts, ProcessEnv, ReadDeclared, RunEnd, ServiceProvider, active, declared_index, destroy,
    load_workspace,
};
use winter_workspace_test_support::{CommitSpec, TempTree, WorkspaceBuilder};

#[path = "support/spans.rs"]
mod spans;
use spans::Spans;

#[path = "support/programs.rs"]
mod programs;

#[path = "support/hosts.rs"]
mod hosts;
use hosts::ScriptedHost;

#[path = "support/stand_in_provider.rs"]
mod stand_in_provider;
use stand_in_provider::{Calls, StandIn};

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    calls: Calls,
}

struct Ran {
    events: Vec<InitEvent>,
    end: RunEnd,
    stderr: String,
}

impl Ran {
    fn success(&self) -> bool {
        matches!(self.end, RunEnd::Completed { success: true })
    }

    /// The `(repo, text)` of every error event.
    fn errors(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|event| match event {
                InitEvent::RepoError { error, .. } => Some(error.clone()),
                _ => None,
            })
            .collect()
    }

    /// The `(action, location, detail)` of every action event of `kinds`, in order.
    fn actions(&self, kinds: &[Action]) -> Vec<(Action, String, String)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                InitEvent::RepoAction {
                    action,
                    location,
                    detail,
                    ..
                } if kinds.contains(action) => Some((*action, location.clone(), detail.clone())),
                _ => None,
            })
            .collect()
    }

    fn position(&self, action: Action) -> Option<usize> {
        self.events.iter().position(
            |event| matches!(event, InitEvent::RepoAction { action: found, .. } if *found == action),
        )
    }

    fn handler_done(&self) -> Vec<String> {
        self.actions(&[Action::ProvisionHandlerDone])
            .into_iter()
            .map(|(_, location, detail)| format!("{location} {detail}"))
            .collect()
    }

    fn provision_actions(&self) -> Vec<Action> {
        self.events
            .iter()
            .filter_map(|event| match event {
                InitEvent::RepoAction { action, .. } => Some(*action),
                _ => None,
            })
            .filter(|action| {
                matches!(
                    action,
                    Action::ProvisionTeardownStarted
                        | Action::ProvisionSubtargetStarted
                        | Action::ProvisionNoHandlers
                        | Action::ProvisionHandlerDone
                        | Action::ProvisionHandlerWarn
                        | Action::WouldProvisionTeardown
                        | Action::ProvisionTeardownFinished
                )
            })
            .collect()
    }
}

/// The `[[provision.*]]` entries every fixture shares: a data handler that fails while `fail-data` exists, a
/// resource handler, and a handler of the workspace scope. Each appends to `provision.log`.
fn handlers(tree: &TempTree) -> String {
    let log = tree.root().join("provision.log");
    let fail = tree.root().join("fail-data");
    format!(
        "[[provision.data]]\nname = 'db'\nscope = 'feature-environment'\napply = 'true'\n\
         destroy = 'test ! -e {fail} && echo \"data $WINTER_ENV\" >> {log}'\n\
         [[provision.resource]]\nname = 'bucket'\nscope = 'feature-environment'\napply = 'true'\n\
         destroy = 'echo \"resource $WINTER_ENV\" >> {log}'\n\
         [[provision.resource]]\nname = 'shared'\nscope = 'workspace'\napply = 'true'\n\
         destroy = 'echo shared >> {log}'\n",
        fail = fail.display(),
        log = log.display(),
    )
}

fn fixture() -> Fixture {
    fixture_with(handlers, "[env_index]\nalpha = 1\n")
}

fn fixture_with(provision: impl Fn(&TempTree) -> String, state: &str) -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let seed = CommitSpec {
        message: "seed".to_owned(),
        files: vec![("README".to_owned(), b"fixture\n".to_vec())],
        ..CommitSpec::default()
    };
    let config = format!(
        "[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n{}",
        provision(&tree)
    );
    let root = WorkspaceBuilder::new(&tree)
        .config(&config)
        .state(state)
        .root_repository("")
        .remote("api", vec![seed])
        .project("api")
        .env_worktree("alpha", "api")
        .file(".winter/config/service-tmux/config.toml", b"")
        .file("alpha/.winter/tmux/log", b"tmux\n")
        .build()
        .expect("a workspace")
        .root;
    Fixture {
        tree,
        root,
        calls: Calls::default(),
    }
}

impl Fixture {
    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.tree.root().join("provision.log")).unwrap_or_default()
    }

    fn fail_data(&self) {
        fs::write(self.tree.root().join("fail-data"), "").expect("the marker");
    }

    fn downs(&self) -> Vec<String> {
        let calls = self.calls.lock().expect("the calls").clone();
        calls
            .into_iter()
            .filter(|call| call.starts_with("down "))
            .collect()
    }

    fn state(&self) -> String {
        fs::read_to_string(self.path(".winter/state.toml")).expect("the state")
    }

    fn options(&self) -> Options {
        Options {
            force: true,
            dry_run: false,
            strict: false,
            provision_teardown: true,
        }
    }

    fn run(&self, options: Options, down: StandIn) -> Ran {
        let env = ProcessEnv::from_vars(
            self.tree
                .env()
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        let programs = programs::pinned(&self.tree);
        let providers: Vec<Box<dyn ServiceProvider>> = vec![Box::new(down)];
        let workspace = load_workspace(&OsFiles, &self.root).expect("a configuration");
        let spans = Spans::default();
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &programs,
            tracer: &spans,
        };
        let interrupts = Interrupts::new();
        let dispatch = DispatchPorts {
            providers: &providers,
            workspace: &workspace,
            snapshot: &env,
            files: &OsFiles,
            host: &ScriptedHost::default(),
            programs: &programs,
            interrupts: &interrupts,
        };
        let mut stderr = Vec::new();
        let mut events = Vec::new();
        let end = {
            let mut diagnostics = Diagnostics {
                err: &mut stderr,
                log: Log::DEFAULT,
            };
            let index = active(&dispatch).map(|active| {
                declared_index(
                    &dispatch,
                    &mut diagnostics,
                    &active,
                    ReadDeclared::WhenSeveral,
                )
            });
            destroy(
                &ports,
                &env,
                &mut diagnostics,
                &workspace,
                "alpha",
                1,
                options,
                &dispatch,
                &index,
                &mut |event, _| {
                    events.push(event.clone());
                    Ok(())
                },
            )
        };
        Ran {
            events,
            end,
            stderr: String::from_utf8(stderr).expect("text"),
        }
    }

    fn destroy(&self, options: Options) -> Ran {
        let down = StandIn::new(Backend::Tmux, "web", &Arc::clone(&self.calls));
        self.run(options, down)
    }
}

#[test]
fn data_then_resource_run_before_the_services_stop_and_the_worktrees_go() {
    let f = fixture();

    let ran = f.destroy(f.options());

    assert!(ran.success(), "{:?}", ran.events);
    assert_eq!(f.log(), "data alpha\nresource alpha\n");
    assert_eq!(
        ran.handler_done(),
        [
            "project/data[feature-environment] destroy",
            "project/resource[feature-environment] destroy",
        ]
    );
    let at = |action| ran.position(action).expect("the action");
    assert!(
        at(Action::ProvisionHandlerDone) < at(Action::ProvisionTeardownFinished)
            && at(Action::ProvisionTeardownFinished) < at(Action::ServicesStopped)
            && at(Action::ServicesStopped) < at(Action::WorktreeRemoved)
            && at(Action::WorktreeRemoved) < at(Action::EnvRemoved),
        "{:?}",
        ran.events
    );
    assert_eq!(
        ran.actions(&[
            Action::ProvisionTeardownStarted,
            Action::ProvisionTeardownFinished
        ])
        .into_iter()
        .map(|(action, _, detail)| (action, detail))
        .collect::<Vec<_>>(),
        [
            (
                Action::ProvisionTeardownStarted,
                "data → resource".to_owned()
            ),
            (Action::ProvisionTeardownFinished, "ok".to_owned()),
        ]
    );
    assert_eq!(f.downs(), ["down tmux alpha/*"]);
    assert!(!f.path("alpha").exists());
}

#[test]
fn a_workspace_scope_handler_is_warned_of_and_never_run() {
    let f = fixture();

    let ran = f.destroy(f.options());

    assert!(!f.log().contains("shared"), "{}", f.log());
    let warned = ran.actions(&[Action::ProvisionHandlerWarn]);
    assert_eq!(warned.len(), 1, "{:?}", ran.events);
    assert_eq!(warned[0].1, "project/resource[workspace]");
}

#[test]
fn a_failed_stage_without_strict_is_reported_and_the_teardown_goes_on() {
    let f = fixture();
    f.fail_data();

    let ran = f.destroy(f.options());

    assert!(!ran.success(), "{:?}", ran.events);
    let errors = ran.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("provision teardown of data: failed with status 'error'"),
        "{errors:?}"
    );
    assert_eq!(f.log(), "resource alpha\n");
    let finished = ran.actions(&[Action::ProvisionTeardownFinished]);
    assert_eq!(finished[0].2, "error");
    assert!(ran.position(Action::EnvRemoved).is_some());
    assert_eq!(f.downs(), ["down tmux alpha/*"]);
    assert!(!f.path("alpha").exists());
}

#[test]
fn a_failed_stage_under_strict_keeps_the_environment_and_stops_the_destroy() {
    let f = fixture();
    f.fail_data();
    fs::create_dir_all(f.path(".git/info")).expect("info/");
    fs::write(
        f.path(".git/info/exclude"),
        "# >>> winter-dir/alpha (managed by winter)\n/alpha/\n# <<< winter-dir/alpha\n",
    )
    .expect("the exclude file");
    let before = (
        fs::read_to_string(f.path(".git/info/exclude")).expect("the exclude file"),
        f.state(),
    );

    let ran = f.destroy(Options {
        strict: true,
        ..f.options()
    });

    assert!(!ran.success());
    let errors = ran.errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors[0].starts_with("provision teardown of data:"),
        "{errors:?}"
    );
    assert_eq!(
        errors[1],
        "aborting destroy — provision teardown failed and --strict was set"
    );
    assert_eq!(
        ran.actions(&[Action::ProvisionTeardownFinished])[0].2,
        "error"
    );
    assert_eq!(f.log(), "resource alpha\n");
    assert_eq!(f.downs(), [""; 0]);
    assert_eq!(ran.position(Action::ServicesStopped), None);
    assert_eq!(ran.position(Action::WorktreeRemoved), None);
    assert!(f.path("alpha/api").is_dir());
    assert_eq!(
        (
            fs::read_to_string(f.path(".git/info/exclude")).expect("the exclude file"),
            f.state()
        ),
        before
    );
}

#[test]
fn a_service_that_fails_to_stop_does_not_fail_a_strict_destroy() {
    let f = fixture();
    let down = StandIn::new(Backend::Tmux, "web", &f.calls).failing("stuck");

    let ran = f.run(
        Options {
            strict: true,
            ..f.options()
        },
        down,
    );

    assert!(ran.success(), "{:?}", ran.events);
    assert_eq!(f.log(), "data alpha\nresource alpha\n");
    assert_eq!(f.downs(), ["down tmux alpha/*"]);
    assert!(!f.path("alpha/api").exists());
}

#[test]
fn no_provision_teardown_runs_no_handler_and_reports_nothing_of_one() {
    let f = fixture();

    let ran = f.destroy(Options {
        provision_teardown: false,
        ..f.options()
    });

    assert!(ran.success(), "{:?}", ran.events);
    assert_eq!(f.log(), "");
    assert_eq!(ran.provision_actions(), [] as [Action; 0]);
    assert_eq!(f.downs(), ["down tmux alpha/*"]);
    assert!(!f.path("alpha").exists());
}

#[test]
fn a_dry_run_lists_each_handler_and_runs_none() {
    let f = fixture();

    let ran = f.destroy(Options {
        dry_run: true,
        ..f.options()
    });

    assert!(ran.success(), "{:?}", ran.events);
    assert_eq!(f.log(), "");
    let would: Vec<_> = ran
        .actions(&[Action::WouldProvisionTeardown])
        .into_iter()
        .map(|(_, location, detail)| (location, detail))
        .collect();
    assert_eq!(would.len(), 2, "{would:?}");
    assert_eq!(would[0].0, "project/data[feature-environment]");
    assert!(would[0].1.starts_with("destroy: "), "{would:?}");
    assert_eq!(ran.actions(&[Action::ProvisionTeardownFinished])[0].2, "ok");
    let at = |action| ran.position(action).expect("the action");
    assert!(at(Action::ProvisionTeardownFinished) < at(Action::WouldRemoveWorktree));
    assert!(f.path("alpha/api").is_dir());
}

#[test]
fn a_dry_run_that_skips_the_provision_teardown_lists_none() {
    let f = fixture();

    let ran = f.destroy(Options {
        dry_run: true,
        provision_teardown: false,
        ..f.options()
    });

    assert!(ran.success(), "{:?}", ran.events);
    assert_eq!(ran.provision_actions(), [] as [Action; 0]);
}

fn unreadable_registry() -> Fixture {
    fixture_with(handlers, "[env_index\n")
}

#[test]
fn an_unreadable_registry_fails_each_stage_and_runs_no_handler() {
    let f = unreadable_registry();

    let ran = f.destroy(f.options());

    assert!(!ran.success());
    assert_eq!(f.log(), "");
    let errors = ran.errors();
    assert!(
        errors[0].starts_with("provision teardown of data: config error:")
            && errors[1].starts_with("provision teardown of resource: config error:"),
        "{errors:?}"
    );
    assert_eq!(ran.provision_actions(), [] as [Action; 0]);
    assert!(!f.path("alpha/api").exists(), "the teardown goes on");
}

#[test]
fn an_unreadable_registry_under_strict_keeps_the_environment() {
    let f = unreadable_registry();

    let ran = f.destroy(Options {
        strict: true,
        ..f.options()
    });

    assert!(!ran.success());
    let errors = ran.errors();
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert_eq!(
        errors[2],
        "aborting destroy — provision teardown failed and --strict was set"
    );
    assert_eq!(f.downs(), [""; 0]);
    assert!(f.path("alpha/api").is_dir());
}

#[test]
fn an_unreadable_registry_in_a_dry_run_is_one_warning_and_no_plan() {
    let f = unreadable_registry();

    let ran = f.destroy(Options {
        dry_run: true,
        ..f.options()
    });

    assert!(ran.success(), "{:?}", ran.events);
    assert_eq!(ran.provision_actions(), [] as [Action; 0]);
    assert_eq!(
        ran.stderr.matches("provision teardown — ").count(),
        1,
        "{}",
        ran.stderr
    );
}

#[test]
fn a_malformed_provision_table_fails_both_stages_before_anything_runs() {
    let f = fixture_with(
        |_| "[[provision.data]]\nscope = 'nowhere'\napply = 'true'\n".to_owned(),
        "[env_index]\nalpha = 1\n",
    );

    let ran = f.destroy(f.options());

    assert!(!ran.success());
    assert_eq!(f.log(), "");
    let errors = ran.errors();
    assert!(
        errors[0].starts_with("provision teardown of data: config error:")
            && errors[1].starts_with("provision teardown of resource: config error:"),
        "{errors:?}"
    );
    assert_eq!(
        ran.actions(&[Action::ProvisionTeardownFinished])[0].2,
        "error"
    );
    assert!(!f.path("alpha/api").exists());
}
