//! The provision run that the destruction of an environment starts.

use std::collections::BTreeMap;

use crate::config_model::Workspace;
use crate::diagnostics::Diagnostics;
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::provision::events::{ProvisionSink, stop_row};
use crate::provision::execute::{self, Executed, Scopes, Status};
use crate::provision::plan::{self, Shared};
use crate::provision::preview;
use crate::provision::{Action, CheckMode, Handler, Request, Stage, parse_handlers};
use crate::services::dispatch::DispatchPorts;
use crate::termination::Termination;

/// The stages torn down, in order. Dependency is never destroyed.
pub(crate) const STAGES: [Stage; 2] = [Stage::Data, Stage::Resource];

/// What [`teardown`] hands back.
#[derive(Debug)]
pub struct Teardown {
    /// Data, then resource, each with how it ended; both are present unless the run stopped.
    pub stages: Vec<(Stage, StageEnd)>,
    /// The sink could not write. The stages that had not ended are absent.
    pub stopped: Option<Termination>,
}

/// How one stage of a [`teardown`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageEnd {
    Ok,
    /// The stage's phase did not end [`Status::Ok`].
    Status {
        status: Status,
        /// Why the phase ended before its plan did, as `<kind>: <message>`.
        stop: Option<String>,
    },
    /// `[provision]` could not be parsed.
    Config(String),
}

/// Destroys what the data and then the resource handlers of `workspace` made for the environment `name`, each
/// stage as a plan of its own run by [`run_provision`](crate::run_provision), or under `dry_run` by
/// [`preview_provision`](crate::preview_provision). The events of both go to `sink`.
///
/// Only the environment is torn down: each workspace-scope handler of a stage is warned of as skipped and never
/// runs. No service is checked or started. A stage that fails does not stop the next. The two stages share one
/// [`Scopes`], so the lookups of the environment run at most once. A malformed `[provision]` ends both stages as
/// [`StageEnd::Config`] before anything runs. The first event the sink refuses ends the run.
///
/// The caller does not defer the interrupt of `dispatch`, so an interrupt ends the process, except during a
/// lookup: the program port defers around that child, and the interrupt is only noted. The stage then ends with
/// an `interrupted` stop and no later handler starts, but the later stage is still run and reported, and ends
/// [`StageEnd::Ok`] when no handler of it acts. The caller reads
/// [`Interrupts::pending`](crate::Interrupts::pending) after this returns and ends the invocation when it is
/// true.
///
/// Precondition: `registry` is the one the state file of `workspace` holds.
#[allow(
    clippy::too_many_arguments,
    reason = "the ports, the run's inputs, and the sink, each owned by its caller"
)]
pub fn teardown(
    ports: &Ports<'_>,
    _env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    registry: &BTreeMap<String, i64>,
    name: &str,
    dry_run: bool,
    dispatch: &DispatchPorts<'_>,
    sink: &mut ProvisionSink<'_>,
) -> Teardown {
    let handlers = match parse_handlers(
        &workspace.config.provision,
        &workspace.config.project_repositories,
    ) {
        Ok(handlers) => handlers,
        Err(error) => {
            let end = StageEnd::Config(error.to_string());
            return Teardown {
                stages: STAGES.map(|stage| (stage, end.clone())).to_vec(),
                stopped: None,
            };
        }
    };
    let envs = [name.to_owned()];
    let mut scopes = Scopes::new(registry.clone());
    let mut stages = Vec::new();
    for stage in STAGES {
        let planned = planned(&handlers, stage, &envs, dry_run);
        let executed = if dry_run {
            preview::run(
                ports,
                diagnostics,
                workspace,
                registry,
                &planned,
                dispatch,
                sink,
            )
        } else {
            execute::run(
                ports,
                diagnostics,
                workspace,
                &planned,
                dispatch,
                &mut scopes,
                sink,
            )
        };
        match executed {
            Executed::Completed(outcomes) | Executed::Interrupted(outcomes) => {
                // The plan holds one phase, that of the environment.
                let end = outcomes
                    .into_iter()
                    .find(|outcome| outcome.status != Status::Ok)
                    .map_or(StageEnd::Ok, |outcome| StageEnd::Status {
                        status: outcome.status,
                        stop: outcome.stop.as_ref().map(stop_row),
                    });
                stages.push((stage, end));
            }
            Executed::Stopped(termination) => {
                return Teardown {
                    stages,
                    stopped: Some(termination),
                };
            }
        }
    }
    Teardown {
        stages,
        stopped: None,
    }
}

/// The plan that destroys `stage` for `envs` alone.
fn planned(handlers: &[Handler], stage: Stage, envs: &[String], dry_run: bool) -> plan::Plan {
    let request = Request {
        patterns: envs.to_vec(),
        stage: Some(stage),
        action: Action::Destroy,
        seed: false,
        name: None,
        service_check: CheckMode::Off,
        dry_run,
    };
    // A plan is refused only for its selector, or for a required-service token under `CheckMode::Run`.
    plan::build(handlers, &request, Shared::Omit, None, envs, &[])
        .expect("a plan with no selector and no service check is never refused")
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use super::*;
    use crate::files::OsFiles;
    use crate::logging::Log;
    use crate::programs::{Call, Exit, Finished, RunPrograms, StreamError};
    use crate::provision::events;
    use crate::services::provider::Backend;
    use crate::services::testing::{Fixture, LOOKUP, RecordingProvider, STATE, Script, succeeding};
    use crate::trace::NoTrace;

    /// A program port that records each handler command and each lookup, and starts nothing.
    #[derive(Default)]
    struct Programs {
        commands: Mutex<Vec<String>>,
        lookups: Mutex<Vec<String>>,
        /// The handler command that exits 1.
        failing: Option<&'static str>,
    }

    impl Programs {
        fn commands(&self) -> Vec<String> {
            self.commands.lock().expect("the commands").clone()
        }

        fn lookups(&self) -> Vec<String> {
            self.lookups.lock().expect("the lookups").clone()
        }
    }

    impl RunPrograms for Programs {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.lookups
                .lock()
                .expect("the lookups")
                .push(call.args[0].to_string_lossy().into_owned());
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: b"found".to_vec(),
                stderr: Vec::new(),
            })
        }

        fn stream(&self, call: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
            self.commands
                .lock()
                .expect("the commands")
                .push(call.args[0].to_string_lossy().into_owned());
            let failed = self
                .failing
                .is_some_and(|failing| call.args[0] == OsStr::new(failing));
            Ok(Exit::Code(i32::from(failed)))
        }
    }

    /// A `[[provision.<stage>]]` entry of `scope` that applies `<command>-up` and destroys with `command`,
    /// holding `lines` too.
    fn entry(stage: &str, scope: &str, command: &str, lines: &str) -> String {
        format!(
            "[[provision.{stage}]]\nname = \"{command}\"\nscope = \"{scope}\"\n\
             apply = \"{command}-up\"\ndestroy = \"{command}\"\n{lines}\n"
        )
    }

    fn feature(stage: &str, command: &str) -> String {
        entry(stage, "feature-environment", command, "")
    }

    /// A data and a resource handler of the environment.
    fn both() -> String {
        feature("resource", "drop-resource") + &feature("data", "drop-data")
    }

    fn fixture(config: &str) -> Fixture {
        Fixture::new(&format!("{LOOKUP}{config}"), STATE, succeeding())
    }

    /// The teardown of `name`, with its events as their `--json` objects. The sink refuses the first event of
    /// the stage `refuse`.
    fn torn_down(
        fixture: &Fixture,
        programs: &Programs,
        name: &str,
        dry_run: bool,
        refuse: Option<&str>,
    ) -> (Teardown, Vec<Value>) {
        let ports = Ports {
            files: &fixture.files,
            writer: &OsFiles,
            programs,
            tracer: &NoTrace,
        };
        let mut sent = Vec::new();
        let mut err = Vec::new();
        let teardown = teardown(
            &ports,
            &fixture.snapshot,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &fixture.workspace,
            &BTreeMap::from([("alpha".to_owned(), 1), ("beta".to_owned(), 2)]),
            name,
            dry_run,
            &fixture.ports(programs),
            &mut |event, _| {
                let line = events::json(event);
                let refused = refuse.is_some_and(|stage| line["subtarget"] == *stage);
                sent.push(line);
                if refused {
                    Err(Termination::BrokenPipe)
                } else {
                    Ok(())
                }
            },
        );
        (teardown, sent)
    }

    fn of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
        events
            .iter()
            .filter(|event| event["type"] == kind)
            .collect()
    }

    fn both_ok() -> [(Stage, StageEnd); 2] {
        [(Stage::Data, StageEnd::Ok), (Stage::Resource, StageEnd::Ok)]
    }

    fn precondition(end: &StageEnd) {
        let StageEnd::Status { status, stop } = end else {
            panic!("not a status: {end:?}");
        };
        assert_eq!(*status, Status::Error);
        assert!(
            stop.as_deref()
                .is_some_and(|stop| stop.starts_with("precondition: scope gamma: ")),
            "{stop:?}"
        );
    }

    #[test]
    fn data_is_destroyed_before_resource_and_dependency_never() {
        let fixture = fixture(&(feature("dependency", "drop-dependency") + &both()));
        let programs = Programs::default();

        let (teardown, _) = torn_down(&fixture, &programs, "alpha", false, None);

        assert_eq!(programs.commands(), ["drop-data", "drop-resource"]);
        assert_eq!(teardown.stages, both_ok());
        assert!(teardown.stopped.is_none());
    }

    #[test]
    fn a_failed_data_stage_does_not_stop_the_resource_stage() {
        let fixture = fixture(&both());
        let programs = Programs {
            failing: Some("drop-data"),
            ..Programs::default()
        };

        let (teardown, _) = torn_down(&fixture, &programs, "alpha", false, None);

        assert_eq!(programs.commands(), ["drop-data", "drop-resource"]);
        assert_eq!(
            teardown.stages,
            [
                (
                    Stage::Data,
                    StageEnd::Status {
                        status: Status::Error,
                        stop: None
                    }
                ),
                (Stage::Resource, StageEnd::Ok),
            ]
        );
    }

    #[test]
    fn a_workspace_handler_is_warned_of_and_never_runs() {
        let fixture = fixture(&entry("resource", "workspace", "drop-shared", ""));
        let programs = Programs::default();

        let (teardown, events) = torn_down(&fixture, &programs, "alpha", false, None);

        assert_eq!(programs.commands(), Vec::<String>::new());
        let warnings = of(&events, "handler_warn");
        assert_eq!(warnings.len(), 1, "{events:?}");
        assert_eq!(
            warnings[0]["notice"],
            json!("shared_skipped"),
            "{warnings:?}"
        );
        assert_eq!(teardown.stages, both_ok());
    }

    #[test]
    fn a_required_service_is_neither_checked_nor_started() {
        let provider = RecordingProvider::new(Backend::Tmux, Script::default());
        let script = Arc::clone(&provider.script);
        let fixture = fixture(&entry(
            "resource",
            "feature-environment",
            "drop-resource",
            "required_services = [\"alpha/db\"]",
        ))
        .activating(provider);
        let programs = Programs::default();

        let (teardown, events) = torn_down(&fixture, &programs, "alpha", false, None);

        assert_eq!(programs.commands(), ["drop-resource"]);
        assert!(script.lock().expect("the script").calls.is_empty());
        assert_eq!(of(&events, "service_check"), Vec::<&Value>::new());
        assert_eq!(teardown.stages, both_ok());
    }

    #[test]
    fn a_malformed_provision_table_ends_both_stages_and_runs_nothing() {
        let fixture = fixture(&(both() + "[[provision.database]]\nscope = \"workspace\"\n"));
        let programs = Programs::default();

        let (teardown, events) = torn_down(&fixture, &programs, "alpha", false, None);

        let [(Stage::Data, data), (Stage::Resource, resource)] = &teardown.stages[..] else {
            panic!("not both stages: {teardown:?}");
        };
        assert!(
            matches!(data, StageEnd::Config(text) if text.contains("unknown sub-target")),
            "{data:?}"
        );
        assert_eq!(data, resource);
        assert_eq!(programs.commands(), Vec::<String>::new());
        assert_eq!(programs.lookups(), Vec::<String>::new());
        assert_eq!(events, Vec::<Value>::new());
    }

    #[test]
    fn an_env_with_no_recorded_index_stops_on_a_precondition() {
        let fixture = fixture(&both());
        let programs = Programs::default();

        let (teardown, _) = torn_down(&fixture, &programs, "gamma", false, None);

        assert_eq!(teardown.stages.len(), 2);
        for (_, end) in &teardown.stages {
            precondition(end);
        }
        assert_eq!(programs.commands(), Vec::<String>::new());
    }

    #[test]
    fn a_dry_run_plans_each_handler_and_starts_nothing() {
        let fixture = fixture(&both());
        let programs = Programs::default();

        let (teardown, events) = torn_down(&fixture, &programs, "alpha", true, None);

        let planned: Vec<&Value> = of(&events, "plan_handler")
            .into_iter()
            .map(|event| &event["subtarget"])
            .collect();
        assert_eq!(planned, [&json!("data"), &json!("resource")]);
        assert_eq!(of(&events, "execution_started"), Vec::<&Value>::new());
        assert_eq!(programs.commands(), Vec::<String>::new());
        assert_eq!(programs.lookups(), Vec::<String>::new());
        assert_eq!(teardown.stages, both_ok());

        let (teardown, _) = torn_down(&fixture, &programs, "gamma", true, None);

        assert_eq!(teardown.stages.len(), 2);
        for (_, end) in &teardown.stages {
            precondition(end);
        }
    }

    #[test]
    fn the_lookups_of_the_env_run_once_across_both_stages() {
        let fixture = fixture(&both());
        let programs = Programs::default();

        torn_down(&fixture, &programs, "alpha", false, None);

        assert_eq!(programs.commands().len(), 2);
        assert_eq!(programs.lookups(), ["read-shared"]);
    }

    #[test]
    fn a_refused_event_ends_the_run_without_the_stages_not_reached() {
        let fixture = fixture(&both());
        let programs = Programs::default();

        let (teardown, _) = torn_down(&fixture, &programs, "alpha", false, Some("resource"));

        assert_eq!(programs.commands(), ["drop-data"]);
        assert_eq!(teardown.stages, [(Stage::Data, StageEnd::Ok)]);
        assert!(matches!(teardown.stopped, Some(Termination::BrokenPipe)));
    }
}
