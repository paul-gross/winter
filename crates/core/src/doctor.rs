//! The doctor run: load the workspace, resolve once, read the registry and the env directories once, and run
//! the steps in order, handing each result to the sink and counting it by status.
//!
//! Every step answers results and none answers an error: a failure of what a step checks is a result.
//! The run reads only; it writes no file and takes no lock.

mod borrowed;
mod envs;
mod provision;
mod workspace;

use std::path::Path;

use crate::checks::{self, CheckStatus, ProbeResult};
use crate::config_load;
use crate::diagnostics::Diagnostics;
use crate::extensions;
use crate::ports::Ports;
use crate::process::{Interrupts, ProcessEnv};
use crate::services::dispatch::DispatchPorts;
use crate::services::host::ProviderHost;
use crate::services::{self};
use crate::state_registry;
use crate::termination::{ConfigError, Termination};

/// The results a run passed to its sink, counted by status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Summary {
    pub total: usize,
    pub fails: usize,
    pub warns: usize,
}

/// What the sink is called with: once `Started`, then once per result in run order.
pub(crate) enum DoctorEvent<'r> {
    Started,
    Result(&'r ProbeResult),
}

/// An `Err` stops the run: no later step starts, and `run` answers [`DoctorEnd::Ended`] with it.
pub(crate) type DoctorSink<'s> = dyn FnMut(DoctorEvent<'_>) -> Result<(), Termination> + 's;

/// How a run ended short of its summary.
#[derive(Debug)]
pub(crate) enum DoctorEnd {
    /// The workspace did not load; the sink was never called.
    Config(Box<ConfigError>),
    /// The sink answered an `Err`.
    Ended(Termination),
}

/// Runs the doctor steps for the workspace found from `start`, sending each result to `sink`.
pub(crate) fn run(
    ports: &Ports<'_>,
    host: &dyn ProviderHost,
    interrupts: &Interrupts,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    sink: &mut DoctorSink<'_>,
) -> Result<Summary, DoctorEnd> {
    let workspace =
        config_load::load(ports.files, start).map_err(|e| DoctorEnd::Config(Box::new(e)))?;
    sink(DoctorEvent::Started).map_err(DoctorEnd::Ended)?;
    let set = extensions::resolve(ports.files, &workspace);
    let _registry: envs::Registry = state_registry::read_in_order(ports.files, &workspace.root);
    let _dirs = envs::env_dirs(ports.files, &workspace.root);

    let providers = services::builtin();
    let dispatch = DispatchPorts {
        providers: &providers,
        workspace: &workspace,
        snapshot: env,
        files: ports.files,
        host,
        programs: ports.programs,
        interrupts,
    };

    let mut summary = Summary {
        total: 0,
        fails: 0,
        warns: 0,
    };
    let mut pass = |results: Vec<ProbeResult>| -> Result<(), DoctorEnd> {
        for result in &results {
            sink(DoctorEvent::Result(result)).map_err(DoctorEnd::Ended)?;
            summary.total += 1;
            match result.status {
                CheckStatus::Fail => summary.fails += 1,
                CheckStatus::Warn => summary.warns += 1,
                CheckStatus::Pass => {}
            }
        }
        Ok(())
    };
    pass(checks::run_workspace_probe(ports, &workspace))?;
    pass(checks::run_extension_probes(ports, &workspace, &set))?;
    pass(borrowed::providers(&dispatch, diagnostics))?;
    pass(provision::provision(
        &workspace.config.provision,
        &workspace.config.project_repositories,
    ))?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{DoctorEnd, DoctorEvent, Summary, run};
    use crate::checks::{CheckStatus, ProbeResult};
    use crate::diagnostics::Diagnostics;
    use crate::files::{Edit, MemoryFiles, WriteFiles};
    use crate::logging::Log;
    use crate::ports::Ports;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::services::host::MemoryHost;
    use crate::services::testing::{Scripted, ended};
    use crate::termination::{ConfigError, Termination};
    use crate::trace::NoTrace;

    /// A writer that counts every call and does nothing.
    #[derive(Default)]
    struct Writer(AtomicUsize);

    impl Writer {
        fn touch<T>(&self, answer: T) -> io::Result<T> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(answer)
        }
    }

    impl WriteFiles for Writer {
        fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
            self.touch(())
        }
        fn writable_mode(&self, _: &Path) -> io::Result<u32> {
            self.touch(0o644)
        }
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn remove(&self, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
            self.touch(())
        }
        fn update(&self, _: &Path, _: &mut Edit<'_>) -> io::Result<bool> {
            self.touch(false)
        }
    }

    /// What one run answered, and what its sink and ports saw.
    struct Outcome {
        answer: Result<Summary, DoctorEnd>,
        /// `None` for `Started`, the result otherwise.
        events: Vec<Option<ProbeResult>>,
        programs: Scripted,
        writes: usize,
    }

    impl Outcome {
        fn results(&self) -> Vec<(&str, &str, CheckStatus)> {
            self.events
                .iter()
                .flatten()
                .map(|r| (r.source.as_str(), r.name.as_str(), r.status))
                .collect()
        }
    }

    const WORKSPACE_PROBE: &str = r#"{"name":"alpha","status":"pass"}
{"name":"beta","status":"warn","message":"m"}
"#;

    fn run_with(files: &MemoryFiles, programs: Scripted, stop_after: Option<usize>) -> Outcome {
        let writer = Writer::default();
        let ports = Ports {
            files,
            writer: &writer,
            programs: &programs,
            tracer: &NoTrace,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut events = Vec::new();
        let mut sink = |event: DoctorEvent<'_>| {
            events.push(match event {
                DoctorEvent::Started => None,
                DoctorEvent::Result(result) => Some(result.clone()),
            });
            if stop_after == Some(events.len()) {
                Err(Termination::Reported)
            } else {
                Ok(())
            }
        };
        let answer = run(
            &ports,
            &MemoryHost::default(),
            &Interrupts::new(),
            &ProcessEnv::from_vars([]),
            &mut diagnostics,
            Path::new("/ws"),
            &mut sink,
        );
        Outcome {
            answer,
            events,
            programs,
            writes: writer.0.load(Ordering::SeqCst),
        }
    }

    fn workspace(extra: &str) -> MemoryFiles {
        MemoryFiles::default().with("/ws/.winter/config.toml", extra.as_bytes())
    }

    const STANDALONE: &str = "[[standalone_repository]]\nname = \"tools\"\nurl = \"https://fixture.invalid/tools.git\"\n";

    fn with_bad_extension(files: MemoryFiles) -> MemoryFiles {
        files.with("/ws/tools/winter-ext.toml", b"hooks = 1\n")
    }

    #[test]
    fn no_workspace_answers_config_and_never_calls_the_sink() {
        let outcome = run_with(&MemoryFiles::default(), Scripted::default(), None);

        assert!(matches!(
            outcome.answer,
            Err(DoctorEnd::Config(error)) if matches!(*error, ConfigError::RootNotFound { .. })
        ));
        assert!(outcome.events.is_empty());
    }

    #[test]
    fn an_unparsable_configuration_answers_config_and_never_calls_the_sink() {
        let outcome = run_with(&workspace("not [valid"), Scripted::default(), None);

        assert!(matches!(outcome.answer, Err(DoctorEnd::Config(_))));
        assert!(outcome.events.is_empty());
    }

    #[test]
    fn the_sink_sees_started_then_the_extension_and_provider_results_and_the_summary_counts_them() {
        let files = with_bad_extension(workspace(STANDALONE));

        let outcome = run_with(&files, Scripted::default(), None);

        assert!(outcome.events[0].is_none());
        assert_eq!(
            outcome.results(),
            [
                ("tools", "manifest", CheckStatus::Fail),
                ("services", "providers", CheckStatus::Warn),
            ]
        );
        assert_eq!(
            outcome.events[2].as_ref().unwrap().message,
            "no service provider is active"
        );
        assert_eq!(
            outcome.answer.unwrap(),
            Summary {
                total: 2,
                fails: 1,
                warns: 1
            }
        );
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn a_missing_workspace_probe_is_a_fail_and_the_later_steps_still_follow() {
        let files =
            with_bad_extension(workspace(&format!("doctor = \"missing.sh\"\n{STANDALONE}")));

        let outcome = run_with(&files, Scripted::default(), None);

        assert_eq!(
            outcome.results(),
            [
                ("project", "doctor", CheckStatus::Fail),
                ("tools", "manifest", CheckStatus::Fail),
                ("services", "providers", CheckStatus::Warn),
            ]
        );
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn a_workspace_probe_is_started_with_no_timeout_and_its_lines_come_under_project() {
        let files =
            workspace("doctor = \"probe.sh\"\n").with_mode("/ws/probe.sh", b"#!/bin/sh\n", 0o755);
        let programs = Scripted::answering([ended(0, WORKSPACE_PROBE, "")]);

        let outcome = run_with(&files, programs, None);

        assert_eq!(
            outcome.results(),
            [
                ("project", "alpha", CheckStatus::Pass),
                ("project", "beta", CheckStatus::Warn),
                ("services", "providers", CheckStatus::Warn),
            ]
        );
        let made = outcome.programs.made();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].timeout, None);
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn no_adoption_silences_extensions_alone() {
        let files = with_bad_extension(workspace(&format!(
            "adopt_extensions = \"none\"\ndoctor = \"probe.sh\"\n{STANDALONE}"
        )))
        .with_mode("/ws/probe.sh", b"#!/bin/sh\n", 0o755);
        let programs = Scripted::answering([ended(0, WORKSPACE_PROBE, "")]);

        let outcome = run_with(&files, programs, None);

        assert_eq!(
            outcome.results(),
            [
                ("project", "alpha", CheckStatus::Pass),
                ("project", "beta", CheckStatus::Warn),
                ("services", "providers", CheckStatus::Warn),
            ]
        );
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn provision_faults_follow_the_services_row_and_the_run_goes_on() {
        let files = with_bad_extension(workspace(&format!(
            "{STANDALONE}[provision]\nseeds = []\ndata = \"x\"\n"
        )))
        .with(
            "/ws/tools/winter-ext.toml",
            b"[provision]\ndata = [{ scope = \"workspace\", apply = \"a\" }]\n",
        );

        let outcome = run_with(&files, Scripted::default(), None);

        assert_eq!(
            outcome.results(),
            [
                ("tools", "manifest", CheckStatus::Fail),
                ("services", "providers", CheckStatus::Warn),
                (
                    "provision",
                    "provision manifest: project",
                    CheckStatus::Fail
                ),
                (
                    "provision",
                    "provision manifest: project",
                    CheckStatus::Fail
                ),
            ]
        );
        assert_eq!(outcome.answer.unwrap().fails, 3);
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn a_sink_error_ends_the_run_at_once_with_that_error() {
        let files = with_bad_extension(workspace(STANDALONE));

        let outcome = run_with(&files, Scripted::default(), Some(2));

        assert!(matches!(
            outcome.answer,
            Err(DoctorEnd::Ended(Termination::Reported))
        ));
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn a_sink_error_on_started_ends_the_run_before_any_result() {
        let outcome = run_with(&workspace(""), Scripted::default(), Some(1));

        assert!(matches!(outcome.answer, Err(DoctorEnd::Ended(_))));
        assert_eq!(outcome.events.len(), 1);
    }
}
