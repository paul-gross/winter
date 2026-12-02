//! The preview of a provision run: what it reports without running anything.

use std::collections::BTreeMap;

use crate::config_model::Workspace;
use crate::diagnostics::Diagnostics;
use crate::ports::Ports;
use crate::provision::events::{PlannedLeg, ProvisionEvent, ProvisionSink, WarnKind};
use crate::provision::execute::{
    Executed, NotAttempted, PhaseOutcome, Progress, Stop, absent_project, commands, env_missing,
    holds_back, scope_name, started, unstarted, working_directories,
};
use crate::provision::plan::{Phase, PhaseScope, Plan, StagePlan, Step};
use crate::provision::services::{CheckFailure, CheckOutcome, catalogued};
use crate::provision::{Action, CheckMode, Handler, HandlerScope};
use crate::scope_env::{identity, index_refusal};
use crate::services::dispatch::DispatchPorts;
use crate::services::{ReadDeclared, active, declared_index};
use crate::termination::{EnvError, Termination};

/// What a preview cannot establish without running something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unverified {
    /// Bands and lookups are not resolved; the scope's identity alone is checked.
    ScopeEnvironment,
    /// Required services are not observed, started, or waited for.
    ServiceState,
}

/// Reports what [`run`](crate::provision::execute::run) would do with `plan`: its phases in order, then each missing
/// environment, with one [`ProvisionEvent::PlanHandler`] for each leg a run would make.
///
/// A preview starts no program, runs no lookup, and writes no file. It checks what needs none of those: the
/// directory of each environment and of each `project` a handler names; the [`identity`] of a phase's scope, at
/// its first acting leg; and, for a stage that requires services under [`CheckMode::Run`], that an active
/// provider declares each, which calls no provider action but `declared`. Where a run would fail on one of
/// these, the phases end as a run's would, with the same steps not attempted. Under clean, a `project` that is
/// no directory fails its handler, and the preview goes on.
///
/// The interrupt of `dispatch` is neither deferred nor read, so the answer is never
/// [`Executed::Interrupted`]. The first event the sink refuses ends the preview as [`Executed::Stopped`], with
/// nothing more sent. `dispatch` is looked at only for a stage whose services are checked.
///
/// Precondition: `plan` was built over the handlers and the environments of `workspace`, and `registry` is the
/// one its state file holds.
pub fn run(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    registry: &BTreeMap<String, i64>,
    plan: &Plan,
    dispatch: &DispatchPorts<'_>,
    sink: &mut ProvisionSink<'_>,
) -> Executed {
    let mut preview = Preview {
        ports,
        diagnostics,
        workspace,
        registry,
        plan,
        dispatch,
        sink,
    };
    match preview.phases() {
        Ok(outcomes) => Executed::Completed(outcomes),
        Err(termination) => Executed::Stopped(termination),
    }
}

/// The inputs of one [`run`]. A method that can fail fails only on an event the sink refused.
struct Preview<'r, 'p, 'd, 's> {
    ports: &'r Ports<'p>,
    diagnostics: &'r mut Diagnostics<'d>,
    workspace: &'r Workspace,
    registry: &'r BTreeMap<String, i64>,
    plan: &'r Plan,
    dispatch: &'r DispatchPorts<'p>,
    sink: &'r mut ProvisionSink<'s>,
}

/// What has happened in the phase being previewed.
#[derive(Default)]
struct Previewed {
    progress: Progress,
    /// The identity of the phase's scope has been checked.
    identified: bool,
}

impl Preview<'_, '_, '_, '_> {
    fn send(&mut self, event: &ProvisionEvent) -> Result<(), Termination> {
        (self.sink)(event, self.diagnostics)
    }

    fn phases(&mut self) -> Result<Vec<PhaseOutcome>, Termination> {
        let plan = self.plan;
        let mut outcomes = Vec::new();
        // Why every phase still to come is not attempted.
        let mut held: Option<NotAttempted> = None;
        for phase in &plan.phases {
            self.send(&started(plan, phase))?;
            let outcome = match &held {
                Some(cause) => unstarted(plan, phase, Stop::NotAttempted(cause.clone())),
                None => {
                    let outcome = self.phase(phase)?;
                    held = holds_back(&outcome);
                    outcome
                }
            };
            self.send(&ProvisionEvent::Finished(outcome.clone()))?;
            outcomes.push(outcome);
        }
        for phase in &plan.missing {
            // A missing environment is never the workspace.
            let PhaseScope::Env(env) = &phase.scope else {
                continue;
            };
            self.send(&started(plan, phase))?;
            let outcome = unstarted(plan, phase, env_missing(self.workspace, env));
            self.send(&ProvisionEvent::Finished(outcome))?;
        }
        Ok(outcomes)
    }

    /// Previews `phase`, between its opening and closing events.
    fn phase(&mut self, phase: &Phase) -> Result<PhaseOutcome, Termination> {
        if let PhaseScope::Env(env) = &phase.scope
            && !self.ports.files.is_dir(&self.workspace.root.join(env))
        {
            let stop = env_missing(self.workspace, env);
            return Ok(unstarted(self.plan, phase, stop));
        }
        let mut previewed = Previewed::default();
        self.stages(phase, &mut previewed)?;
        Ok(previewed.progress.outcome(self.plan, phase))
    }

    /// Previews the stages of `phase`, returning where a run would end the phase.
    fn stages(&mut self, phase: &Phase, previewed: &mut Previewed) -> Result<(), Termination> {
        for (stage_at, stage) in phase.stages.iter().enumerate() {
            self.send(&ProvisionEvent::SubtargetStarted { stage: stage.stage })?;
            if stage.steps.is_empty() {
                self.send(&ProvisionEvent::NoHandlers { stage: stage.stage })?;
                continue;
            }
            if let Some(failure) = self.check(stage) {
                previewed.progress.fail(self.plan.action, stage.stage);
                self.send(&ProvisionEvent::ServiceCheck {
                    stage: stage.stage,
                    required: stage.required.clone(),
                    outcome: Some(CheckOutcome {
                        satisfied: Vec::new(),
                        started: Vec::new(),
                        failure: Some(failure),
                    }),
                })?;
                if previewed.progress.ended(self.plan.action) {
                    return Ok(());
                }
                continue;
            }
            for (step_at, step) in stage.steps.iter().enumerate() {
                self.step(phase, (stage_at, step_at), step, previewed)?;
                if previewed.progress.ended(self.plan.action) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Why the check of the services `stage` requires would fail before anything is observed, when it would.
    fn check(&mut self, stage: &StagePlan) -> Option<CheckFailure> {
        if stage.required.is_empty() || self.plan.service_check != CheckMode::Run {
            return None;
        }
        let providers = match active(self.dispatch) {
            Ok(providers) if providers.is_empty() => return Some(CheckFailure::NoProvider),
            Ok(providers) => providers,
            Err(refusal) => return Some(CheckFailure::Dispatch(refusal)),
        };
        let index = declared_index(
            self.dispatch,
            self.diagnostics,
            &providers,
            ReadDeclared::Always,
        );
        catalogued(&index, &stage.required).err()
    }

    /// Warns of the notice of `step`, then reports its legs until a run would not make the next.
    fn step(
        &mut self,
        phase: &Phase,
        at: (usize, usize),
        step: &Step,
        previewed: &mut Previewed,
    ) -> Result<(), Termination> {
        let plan = self.plan;
        let handler = &plan.handlers[step.handler];
        if let Some(notice) = &step.notice {
            self.warn(handler, WarnKind::Notice(notice.clone()))?;
        }
        for &leg in &step.legs {
            if !previewed.identified {
                let scope = scope_name(&phase.scope);
                if let Err(error) = self.identify(scope) {
                    previewed.progress.unscoped(scope, error);
                    return Ok(());
                }
                previewed.identified = true;
            }
            let planned = self.planned(&phase.scope, handler, leg);
            self.send(&ProvisionEvent::PlanHandler(planned))?;
            let Some((project, path)) =
                absent_project(self.ports, self.workspace, &phase.scope, handler)
            else {
                previewed.progress.start(at);
                continue;
            };
            self.warn(
                handler,
                WarnKind::ProjectMissing {
                    project: project.clone(),
                    path: path.clone(),
                },
            )?;
            if previewed
                .progress
                .absent_worktree(leg, handler, project, path)
                .is_some()
            {
                previewed.progress.fail(leg, handler.stage);
            }
            return Ok(());
        }
        Ok(())
    }

    /// The refusal a launch under the scope named `scope` would meet before any band entry.
    fn identify(&self, scope: &str) -> Result<(), EnvError> {
        let identity = identity(self.workspace, self.registry, scope)?;
        index_refusal(scope, &identity).map_or(Ok(()), Err)
    }

    fn warn(&mut self, handler: &Handler, notice: WarnKind) -> Result<(), Termination> {
        self.send(&ProvisionEvent::HandlerWarn {
            stage: handler.stage,
            scope: handler.scope,
            label: handler.label(),
            name: handler.name.clone(),
            notice,
        })
    }

    /// What the leg `action` of `handler` would do under `scope`.
    fn planned(&self, scope: &PhaseScope, handler: &Handler, action: Action) -> PlannedLeg {
        let cwds: Vec<_> = working_directories(self.workspace, scope, handler)
            .into_iter()
            .map(|directory| directory.path)
            .collect();
        let required = &handler.required_services;
        let service_check_preview = match self.plan.service_check {
            _ if required.is_empty() => None,
            CheckMode::Off => None,
            CheckMode::Bypass => Some("skipped".to_owned()),
            CheckMode::Run => Some(required.join(",")),
        };
        let mut unverified = vec![Unverified::ScopeEnvironment];
        if !required.is_empty() {
            unverified.push(Unverified::ServiceState);
        }
        PlannedLeg {
            stage: handler.stage,
            scope: handler.scope,
            label: handler.label(),
            name: handler.name.clone(),
            action,
            commands: commands(handler, action).unwrap_or_default().to_vec(),
            required_services: required.clone(),
            service_check_preview,
            cwd: self.described_cwd(scope, handler),
            cwds,
            shared: handler.scope == HandlerScope::Workspace,
            project: handler.project.clone(),
            unverified,
        }
    }

    /// The working directory of `handler` under `scope`, described for a reader.
    fn described_cwd(&self, scope: &PhaseScope, handler: &Handler) -> String {
        let root = &self.workspace.root;
        match (handler.scope, scope) {
            (HandlerScope::Workspace, _) => format!(
                "{} (workspace root, shared by: {})",
                root.display(),
                self.plan.envs.join(", ")
            ),
            (HandlerScope::Worktree, PhaseScope::Env(env)) => format!(
                "{}/<project-repo> (once per project repo)",
                root.join(env).display()
            ),
            _ => working_directories(self.workspace, scope, handler)
                .first()
                .map(|directory| directory.path.display().to_string())
                .unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json as expected};

    use super::*;
    use crate::config_load;
    use crate::files::{Edit, MemoryFiles, WriteFiles};
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Exit, Finished, RunPrograms, StreamError};
    use crate::provision::events::json;
    use crate::provision::execute::{self, Precondition, Scopes, Status};
    use crate::provision::plan::{self, Shared};
    use crate::provision::{Request, parse_handlers};
    use crate::services::host::MemoryHost;
    use crate::services::provider::{Backend, Declared, ServiceProvider};
    use crate::services::testing::{Recorded, RecordingProvider, Script, declaring, env_service};
    use crate::trace::NoTrace;

    /// Two projects, and the layout in which `alpha` and `beta` are slots 1 and 2.
    const CONFIG: &str = "base_port = 5000\nports_per_env = 10\n\
        env_aliases = [\"alpha\", \"beta\"]\nenvs_per_workspace = 8\n\
        [[project_repository]]\nname = \"web\"\nurl = \"https://fixture.invalid/web.git\"\n\
        [[project_repository]]\nname = \"api\"\nurl = \"https://fixture.invalid/api.git\"\n";

    /// A program port that records each call, each of which succeeds and says nothing.
    #[derive(Default)]
    struct Programs(Mutex<usize>);

    impl RunPrograms for Programs {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            *self.0.lock().expect("the calls") += 1;
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }

        fn stream(&self, _: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
            *self.0.lock().expect("the calls") += 1;
            Ok(Exit::Code(0))
        }
    }

    /// A file port that records the path of each write, and makes none.
    #[derive(Default)]
    struct Writes(Mutex<Vec<PathBuf>>);

    impl Writes {
        fn refuse(&self, path: &Path) -> io::Error {
            self.0.lock().expect("the writes").push(path.to_owned());
            io::Error::other("a preview writes nothing")
        }
    }

    impl WriteFiles for Writes {
        fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
            unreachable!()
        }
        fn writable_mode(&self, _: &Path) -> io::Result<u32> {
            unreachable!()
        }
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            Err(self.refuse(path))
        }

        fn remove(&self, path: &Path) -> io::Result<()> {
            Err(self.refuse(path))
        }

        fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
            Err(self.refuse(path))
        }

        fn update(&self, path: &Path, _: &mut Edit<'_>) -> io::Result<bool> {
            Err(self.refuse(path))
        }
    }

    /// The `[[provision.<stage>]]` entry named `name` of `scope`, holding `lines`.
    fn entry(stage: &str, scope: &str, name: &str, lines: &str) -> String {
        format!("[[provision.{stage}]]\nname = \"{name}\"\nscope = \"{scope}\"\n{lines}\n")
    }

    /// A feature-environment entry that applies `<name>`, holding `lines` too.
    fn applying(stage: &str, name: &str, lines: &str) -> String {
        let lines = format!("apply = \"{name}\"\n{lines}");
        entry(stage, "feature-environment", name, &lines)
    }

    /// What to preview: the entries, the request, the environments, and the workspace around them.
    struct Setup {
        entries: String,
        action: Action,
        check: CheckMode,
        envs: &'static [&'static str],
        missing: &'static [&'static str],
        /// The directories of the workspace, below its root.
        dirs: &'static [&'static str],
        /// The recorded index of each environment.
        registry: &'static [(&'static str, i64)],
        /// What the one active provider declares, once for each call; `None` for no active provider.
        declared: Option<Vec<Vec<Declared>>>,
        /// The type of the first event the sink refuses.
        refuse: Option<&'static str>,
        /// A deferred interrupt is pending from the start.
        interrupted: bool,
        /// The active provider's configuration lies under the old directory name alone.
        removed_layout: bool,
        /// What a second active provider, docker, declares.
        docker: Option<Vec<Declared>>,
    }

    impl Default for Setup {
        fn default() -> Self {
            Self {
                entries: String::new(),
                action: Action::Apply,
                check: CheckMode::Run,
                envs: &["alpha"],
                missing: &[],
                dirs: &["alpha/web", "alpha/api", "beta/web", "beta/api"],
                registry: &[("alpha", 1), ("beta", 2)],
                declared: None,
                refuse: None,
                interrupted: false,
                removed_layout: false,
                docker: None,
            }
        }
    }

    /// What a preview or a run did.
    struct Ran {
        executed: Executed,
        events: Vec<Value>,
        programs: usize,
        writes: Vec<PathBuf>,
        provider: Vec<Recorded>,
    }

    impl Ran {
        fn of(&self, kind: &str) -> Vec<&Value> {
            self.events
                .iter()
                .filter(|event| event["type"] == kind)
                .collect()
        }

        fn outcomes(&self) -> &[PhaseOutcome] {
            match &self.executed {
                Executed::Completed(outcomes) => outcomes,
                executed => panic!("not completed: {executed:?}"),
            }
        }
    }

    /// Previews `setup`, or runs it when `run_it` is set.
    fn invoked(setup: Setup, run_it: bool) -> Ran {
        let text = format!("{CONFIG}{}", setup.entries);
        let mut files = MemoryFiles::default().with("/ws/.winter/config.toml", text.as_bytes());
        for dir in setup.dirs {
            files = files.dir(&format!("/ws/{dir}"));
        }
        let mut providers: Vec<Box<dyn ServiceProvider>> = Vec::new();
        let mut script = None;
        if let Some(declared) = &setup.declared {
            let prefix = if setup.removed_layout {
                "winter-service"
            } else {
                "service"
            };
            files = files.with(
                &format!("/ws/.winter/config/{prefix}-tmux/config.toml"),
                b"",
            );
            let provider = RecordingProvider::new(
                Backend::Tmux,
                Script {
                    declared: declared.iter().cloned().map(Ok).collect(),
                    ..declaring(Ok(Vec::new()))
                },
            );
            script = Some(Arc::clone(&provider.script));
            providers.push(Box::new(provider));
        }
        if let Some(declared) = &setup.docker {
            files = files.with("/ws/.winter/config/service-docker/config.toml", b"");
            providers.push(Box::new(RecordingProvider::new(
                Backend::Docker,
                declaring(Ok(declared.clone())),
            )));
        }
        let workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
        let handlers = parse_handlers(
            &workspace.config.provision,
            &workspace.config.project_repositories,
        )
        .expect("handlers");
        let owned = |names: &[&str]| {
            names
                .iter()
                .map(|&name| name.to_owned())
                .collect::<Vec<_>>()
        };
        let request = Request {
            patterns: Vec::new(),
            stage: None,
            action: setup.action,
            seed: false,
            name: None,
            service_check: setup.check,
            dry_run: !run_it,
        };
        let plan = plan::build(
            &handlers,
            &request,
            Shared::Run,
            None,
            &owned(setup.envs),
            &owned(setup.missing),
        )
        .expect("a plan");
        let registry: BTreeMap<String, i64> = setup
            .registry
            .iter()
            .map(|&(env, index)| (env.to_owned(), index))
            .collect();
        let programs = Programs::default();
        let writes = Writes::default();
        let ports = Ports {
            files: &files,
            writer: &writes,
            programs: &programs,
            tracer: &NoTrace,
        };
        let snapshot = ProcessEnv::from_vars([]);
        let host = MemoryHost::default();
        let interrupts = Interrupts::new();
        if setup.interrupted {
            interrupts.defer();
            interrupts.note();
        }
        let dispatch = DispatchPorts {
            providers: &providers,
            workspace: &workspace,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs: &programs,
            interrupts: &interrupts,
        };
        let mut events = Vec::new();
        let mut refuse = setup.refuse;
        let mut sink = |event: &ProvisionEvent, _: &mut Diagnostics<'_>| {
            let line = json(event);
            let refused = refuse.take_if(|kind| line["type"] == *kind).is_some();
            events.push(line);
            if refused {
                Err(Termination::BrokenPipe)
            } else {
                Ok(())
            }
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let executed = if run_it {
            let mut scopes = Scopes::new(registry.clone());
            execute::run(
                &ports,
                &mut diagnostics,
                &workspace,
                &plan,
                &dispatch,
                &mut scopes,
                &mut sink,
            )
        } else {
            run(
                &ports,
                &mut diagnostics,
                &workspace,
                &registry,
                &plan,
                &dispatch,
                &mut sink,
            )
        };
        let calls = *programs.0.lock().expect("the calls");
        let written = writes.0.lock().expect("the writes").clone();
        Ran {
            executed,
            events,
            programs: calls,
            writes: written,
            provider: script.map_or_else(Vec::new, |script| {
                std::mem::take(&mut script.lock().expect("the script").calls)
            }),
        }
    }

    fn previewed(setup: Setup) -> Ran {
        invoked(setup, false)
    }

    /// Each event as its type and what tells it from others of that type.
    fn brief(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
                let kind = text("type");
                let detail = match kind.as_str() {
                    "started" => text("env"),
                    "subtarget_started" | "no_handlers" => text("subtarget"),
                    "handler_warn" => text("notice"),
                    "plan_handler" => format!("{} {}", text("name"), text("action")),
                    "service_check" => text("status"),
                    "finished" => match event["stop"]["kind"].as_str() {
                        Some(stop) => format!("{} {stop}", text("status")),
                        None => text("status"),
                    },
                    _ => String::new(),
                };
                format!("{kind} {detail}")
            })
            .collect()
    }

    /// The events of `ran` but those of its stages.
    fn without_stages(ran: &Ran) -> Vec<String> {
        brief(&ran.events)
            .into_iter()
            .filter(|line| {
                !line.starts_with("subtarget_started") && !line.starts_with("no_handlers")
            })
            .collect()
    }

    fn unstarted_names(outcome: &PhaseOutcome) -> Vec<&str> {
        outcome
            .not_attempted
            .iter()
            .map(|step| step.name.as_deref().expect("a name"))
            .collect()
    }

    #[test]
    fn a_full_chain_starts_and_writes_nothing_and_marks_what_the_envs_share() {
        let entries = [
            entry("dependency", "workspace", "tools", "apply = \"install\""),
            applying("resource", "db", ""),
            applying("data", "load", ""),
        ]
        .concat();

        let ran = previewed(Setup {
            entries,
            envs: &["alpha", "beta"],
            ..Setup::default()
        });

        assert_eq!(ran.programs, 0);
        assert_eq!(ran.writes, Vec::<PathBuf>::new());
        assert_eq!(
            without_stages(&ran),
            [
                "started workspace",
                "plan_handler tools apply",
                "finished ok",
                "started alpha",
                "plan_handler db apply",
                "plan_handler load apply",
                "finished ok",
                "started beta",
                "plan_handler db apply",
                "plan_handler load apply",
                "finished ok",
            ]
        );
        assert_eq!(
            *ran.of("plan_handler")[0],
            expected!({
                "type": "plan_handler", "would_run": true, "subtarget": "dependency",
                "scope": "workspace", "source": "project", "name": "tools",
                "commands": ["install"], "action": "apply", "required_services": [],
                "service_check_preview": null,
                "cwd": "/ws (workspace root, shared by: alpha, beta)", "cwds": ["/ws"],
                "shared": true, "project": null, "unverified": ["scope_environment"],
            })
        );
        assert_eq!(ran.of("plan_handler")[1]["shared"], false);
        assert_eq!(ran.of("plan_handler")[1]["cwd"], "/ws/alpha");
        assert!(ran.outcomes().iter().all(|o| o.not_attempted.is_empty()));
    }

    #[test]
    fn each_leg_lists_every_directory_it_would_run_in() {
        let entries = [
            entry("resource", "feature-worktree", "each", "apply = \"a\""),
            applying("data", "one", "project = \"api\""),
        ]
        .concat();

        let ran = previewed(Setup {
            entries,
            ..Setup::default()
        });

        let planned = ran.of("plan_handler");
        // Feature-environment handlers come before feature-worktree ones within a stage.
        assert_eq!(
            planned[0]["cwd"],
            "/ws/alpha/<project-repo> (once per project repo)"
        );
        assert_eq!(
            planned[0]["cwds"],
            expected!(["/ws/alpha/web", "/ws/alpha/api"])
        );
        assert_eq!(planned[1]["cwd"], "/ws/alpha/api");
        assert_eq!(planned[1]["cwds"], expected!(["/ws/alpha/api"]));
        assert_eq!(planned[1]["project"], "api");
    }

    #[test]
    fn a_reset_of_a_handler_with_destroy_alone_is_two_legs() {
        let ran = previewed(Setup {
            entries: applying("resource", "db", "destroy = \"drop\""),
            action: Action::Reset,
            ..Setup::default()
        });

        let legs: Vec<(&Value, &Value)> = ran
            .of("plan_handler")
            .iter()
            .map(|event| (&event["action"], &event["commands"]))
            .collect();
        assert_eq!(
            legs,
            [
                (&expected!("destroy"), &expected!(["drop"])),
                (&expected!("apply"), &expected!(["db"])),
            ]
        );
    }

    #[test]
    fn a_required_service_is_previewed_as_the_check_mode_has_it() {
        for (check, preview) in [
            (CheckMode::Run, expected!("alpha/db")),
            (CheckMode::Bypass, expected!("skipped")),
            (CheckMode::Off, expected!(null)),
        ] {
            let ran = previewed(Setup {
                entries: applying("resource", "seed", "required_services = [\"alpha/db\"]"),
                check,
                declared: Some(vec![vec![env_service("db")]]),
                ..Setup::default()
            });

            let planned = ran.of("plan_handler");
            assert_eq!(planned[0]["service_check_preview"], preview, "{check:?}");
            assert_eq!(planned[0]["required_services"], expected!(["alpha/db"]));
            assert_eq!(
                planned[0]["unverified"],
                expected!(["scope_environment", "service_state"])
            );
            assert!(ran.of("service_check").is_empty(), "{check:?}");
            // Only a checked run asks the providers anything.
            assert_eq!(
                ran.provider.is_empty(),
                check != CheckMode::Run,
                "{check:?}"
            );
            assert_eq!(ran.outcomes()[0].status, Status::Ok);
        }
    }

    #[test]
    fn a_checked_preview_calls_no_provider_action_but_declared() {
        let required = "required_services = [\"alpha/db\"]";
        let entries = [
            applying("resource", "create", required),
            applying("data", "load", required),
        ]
        .concat();

        let ran = previewed(Setup {
            entries,
            declared: Some(vec![vec![env_service("db")]; 2]),
            ..Setup::default()
        });

        let actions: Vec<&Recorded> = ran
            .provider
            .iter()
            .filter(|call| **call != Recorded::Backend)
            .collect();
        assert!(
            matches!(actions[..], [Recorded::Declared(_), Recorded::Declared(_)]),
            "{actions:?}"
        );
        assert_eq!(ran.programs, 0);
    }

    #[test]
    fn a_handler_that_does_less_than_asked_is_warned_about() {
        for (action, notice) in [
            (Action::Destroy, "no_destroy"),
            (Action::Reset, "reset_degraded"),
        ] {
            let ran = previewed(Setup {
                entries: applying("resource", "db", ""),
                action,
                ..Setup::default()
            });

            assert_eq!(ran.of("handler_warn")[0]["notice"], notice);
            assert_eq!(ran.outcomes()[0].status, Status::Ok);
        }
    }

    #[test]
    fn an_unrecorded_env_is_a_precondition_at_its_first_acting_leg() {
        let ran = previewed(Setup {
            entries: applying("resource", "db", ""),
            registry: &[],
            ..Setup::default()
        });

        assert_eq!(
            without_stages(&ran),
            ["started alpha", "finished error precondition"]
        );
        assert_eq!(unstarted_names(&ran.outcomes()[0]), ["db"]);
    }

    #[test]
    fn a_phase_with_no_acting_leg_checks_no_scope() {
        let ran = previewed(Setup {
            entries: applying("resource", "db", ""),
            action: Action::Destroy,
            registry: &[],
            ..Setup::default()
        });

        assert_eq!(ran.outcomes()[0].status, Status::Ok);
    }

    #[test]
    fn a_recorded_index_outside_the_layout_is_the_refusal_of_the_scope() {
        let ran = previewed(Setup {
            entries: applying("resource", "db", ""),
            registry: &[("alpha", 40)],
            ..Setup::default()
        });

        assert!(matches!(
            &ran.outcomes()[0].stop,
            Some(Stop::Precondition(Precondition::Scope { scope, error }))
                if scope == "alpha"
                    && matches!(**error, EnvError::RecordedIndex { index: 40, .. })
        ));
        assert!(ran.of("plan_handler").is_empty());
    }

    #[test]
    fn a_check_that_cannot_pass_fails_its_stage_as_the_action_would() {
        let required = "required_services = [\"alpha/db\"]\ndestroy = \"d\"\nclean = \"c\"";
        let entries = [
            applying("resource", "create", required),
            applying("data", "load", "destroy = \"d\"\nclean = \"c\""),
        ]
        .concat();
        for (action, declared, status, kind) in [
            (Action::Apply, true, "aborted", "unknown"),
            (Action::Apply, false, "aborted", "no_provider"),
            (Action::Destroy, true, "error", "unknown"),
            (Action::Clean, true, "error", "unknown"),
        ] {
            let ran = previewed(Setup {
                entries: entries.clone(),
                action,
                declared: declared.then(|| vec![vec![env_service("other")]]),
                ..Setup::default()
            });

            let check = ran.of("service_check");
            assert_eq!(check[0]["status"], "failed");
            assert_eq!(check[0]["failure"]["kind"], kind);
            assert_eq!(ran.of("finished")[0]["status"], status, "{action:?}");
            assert!(
                ran.provider
                    .iter()
                    .all(|call| matches!(call, Recorded::Backend | Recorded::Declared(_)))
            );
            // Under clean the later stage is still previewed.
            let later = usize::from(action == Action::Clean);
            assert_eq!(ran.of("plan_handler").len(), later, "{action:?}");
        }
    }

    #[test]
    fn a_missing_project_worktree_stops_the_phase_or_fails_its_handler_under_clean() {
        let entries = [
            applying("resource", "db", "project = \"api\"\nclean = \"c\""),
            applying("data", "load", "clean = \"c\""),
        ]
        .concat();
        let setup = |action| Setup {
            entries: entries.clone(),
            action,
            dirs: &["alpha/web"],
            ..Setup::default()
        };

        let applied = previewed(setup(Action::Apply));
        assert_eq!(
            without_stages(&applied),
            [
                "started alpha",
                "plan_handler db apply",
                "handler_warn project_missing",
                "finished error precondition",
            ]
        );
        assert_eq!(unstarted_names(&applied.outcomes()[0]), ["db", "load"]);

        for (action, leg) in [(Action::Destroy, "destroy"), (Action::Reset, "reset")] {
            let entries = applying(
                "resource",
                "db",
                "project = \"api\"\ndestroy = \"d\"\nreset = \"r\"",
            );
            let ran = previewed(Setup {
                entries,
                ..setup(action)
            });

            assert_eq!(
                without_stages(&ran),
                [
                    "started alpha".to_owned(),
                    format!("plan_handler db {leg}"),
                    "handler_warn project_missing".to_owned(),
                    "finished error precondition".to_owned(),
                ]
            );
            assert_eq!(unstarted_names(&ran.outcomes()[0]), ["db"]);
        }

        let cleaned = previewed(setup(Action::Clean));
        assert_eq!(
            without_stages(&cleaned),
            [
                "started alpha",
                "plan_handler db clean",
                "handler_warn project_missing",
                "plan_handler load clean",
                "finished error",
            ]
        );
        assert_eq!(unstarted_names(&cleaned.outcomes()[0]), ["db"]);
    }

    #[test]
    fn an_env_with_no_directory_holds_back_no_later_phase() {
        let ran = previewed(Setup {
            entries: applying("resource", "db", ""),
            envs: &["alpha", "beta"],
            dirs: &["beta"],
            ..Setup::default()
        });

        assert_eq!(
            without_stages(&ran),
            [
                "started alpha",
                "finished error precondition",
                "started beta",
                "plan_handler db apply",
                "finished ok",
            ]
        );
    }

    #[test]
    fn later_phases_are_held_back_as_a_run_holds_them_back() {
        let workspace = entry("dependency", "workspace", "tools", "apply = \"install\"");
        let shared = entry(
            "resource",
            "workspace",
            "cache",
            "apply = \"c\"\nrequired_services = [\"workspace/cache\"]",
        );
        let setups: [fn(String) -> Setup; 2] = [
            // A failed Workspace phase.
            |entries| Setup {
                entries,
                envs: &["alpha", "beta"],
                declared: Some(vec![Vec::new()]),
                ..Setup::default()
            },
            // An Env phase stopped by a precondition.
            |entries| Setup {
                entries,
                envs: &["alpha", "beta"],
                dirs: &["alpha", "beta"],
                ..Setup::default()
            },
        ];
        let entries = [
            [workspace, shared, applying("data", "load", "")].concat(),
            applying("resource", "db", "project = \"api\""),
        ];

        for (setup, entries) in setups.into_iter().zip(entries) {
            let preview = previewed(setup(entries.clone()));
            let ran = invoked(setup(entries), true);

            assert_eq!(preview.of("finished"), ran.of("finished"));
            assert_eq!(
                preview.of("finished").last().expect("a phase")["stop"]["kind"],
                "not_attempted"
            );
        }
    }

    #[test]
    fn each_missing_env_is_reported_after_the_last_phase() {
        let ran = previewed(Setup {
            entries: applying("resource", "db", ""),
            missing: &["gamma"],
            ..Setup::default()
        });

        let last = without_stages(&ran).split_off(3);
        assert_eq!(last, ["started gamma", "finished error precondition"]);
        assert_eq!(ran.outcomes().len(), 1);
    }

    #[test]
    fn each_stage_is_said_and_one_with_no_handler_says_so() {
        let entries = [
            applying("dependency", "fetch", ""),
            applying("data", "load", ""),
        ]
        .concat();

        let ran = previewed(Setup {
            entries,
            ..Setup::default()
        });

        assert_eq!(
            brief(&ran.events),
            [
                "started alpha",
                "subtarget_started dependency",
                "plan_handler fetch apply",
                "subtarget_started resource",
                "no_handlers resource",
                "subtarget_started data",
                "plan_handler load apply",
                "finished ok",
            ]
        );
    }

    #[test]
    fn a_refusal_before_any_provider_acts_fails_the_check() {
        let entries = applying("resource", "seed", "required_services = [\"alpha/db\"]");
        let setups = [
            Setup {
                entries: entries.clone(),
                declared: Some(vec![vec![env_service("db")]]),
                docker: Some(vec![env_service("db")]),
                ..Setup::default()
            },
            Setup {
                entries,
                declared: Some(Vec::new()),
                removed_layout: true,
                ..Setup::default()
            },
        ];

        for setup in setups {
            let ran = previewed(setup);

            let check = ran.of("service_check");
            assert_eq!(check[0]["status"], "failed");
            assert_eq!(check[0]["failure"]["kind"], "dispatch");
            assert_eq!(ran.of("finished")[0]["status"], "aborted");
            assert!(ran.of("plan_handler").is_empty());
        }
    }

    #[test]
    fn a_pending_interrupt_is_not_read() {
        let entries = [
            applying("resource", "seed", "required_services = [\"alpha/db\"]"),
            applying("data", "load", ""),
        ]
        .concat();

        let ran = previewed(Setup {
            entries,
            declared: Some(vec![vec![env_service("db")]]),
            interrupted: true,
            ..Setup::default()
        });

        assert_eq!(ran.of("plan_handler").len(), 2);
        assert_eq!(ran.outcomes()[0].status, Status::Ok);
    }

    #[test]
    fn a_refused_event_ends_the_preview_with_nothing_after_it() {
        let ran = previewed(Setup {
            entries: applying("resource", "db", ""),
            envs: &["alpha", "beta"],
            missing: &["gamma"],
            refuse: Some("plan_handler"),
            ..Setup::default()
        });

        assert!(matches!(
            ran.executed,
            Executed::Stopped(Termination::BrokenPipe)
        ));
        assert_eq!(ran.events.last().expect("an event")["type"], "plan_handler");
        assert_eq!(ran.of("plan_handler").len(), 1);
    }
}
