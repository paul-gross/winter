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
use crate::diagnostics::{self, Diagnostics};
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
    let registry: envs::Registry = state_registry::read_in_order(ports.files, &workspace.root);
    let dirs = envs::env_dirs(ports.files, &workspace.root);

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
    pass(workspace::core(ports, &workspace, &registry))?;
    pass(envs::port(ports.files, &workspace, &registry, &dirs))?;
    pass(envs::env_bands(&workspace, &registry, &dirs))?;
    pass(checks::run_workspace_probe(ports, &workspace))?;
    pass(checks::run_extension_probes(ports, &workspace, &set))?;
    pass(borrowed::providers(&dispatch, diagnostics))?;
    pass(provision::provision(
        &workspace.config.provision,
        &workspace.config.project_repositories,
    ))?;
    pass(borrowed::skills(ports.files, &workspace, &set))?;
    pass(borrowed::agents(ports.files, &workspace, &set, diagnostics))?;
    Ok(summary)
}

/// The human report of `results`: a group per source in first-seen order, each opened by an empty line and
/// `[<source>]`, then one line per result and the remediation of a failure. The glyph alone is styled, and
/// only when `terminal`. A run with no failure ends with the stdout footer; one with a failure has none, for
/// [`report_failed`] writes it to stderr.
pub(crate) fn text(results: &[ProbeResult], summary: &Summary, terminal: bool) -> String {
    let mut sources: Vec<&str> = Vec::new();
    for result in results {
        if !sources.contains(&result.source.as_str()) {
            sources.push(&result.source);
        }
    }
    let mut out = String::new();
    for source in sources {
        out.push_str(&format!("\n[{source}]\n"));
        for result in results.iter().filter(|r| r.source == source) {
            out.push_str(&format!(
                "  {} {}",
                glyph(result.status, terminal),
                result.name
            ));
            if !result.message.is_empty() {
                out.push_str(&format!(" — {}", result.message));
            }
            out.push('\n');
            if result.status == CheckStatus::Fail
                && let Some(remediation) = result.remediation.as_deref().filter(|r| !r.is_empty())
            {
                out.push_str(&format!("      → {remediation}\n"));
            }
        }
    }
    if summary.fails == 0 {
        out.push('\n');
        if summary.warns > 0 {
            let line = format!("! {} warn / {} total", summary.warns, summary.total);
            out.push_str(&format!("{}\n", styled(&line, 33, terminal)));
        } else {
            let line = format!("✓ {} pass", summary.total);
            out.push_str(&format!("{}\n", styled(&line, 32, terminal)));
        }
    }
    out
}

/// Writes the stderr footer of a run with failures: an empty line, then the counts, red when `terminal`.
pub(crate) fn report_failed(summary: &Summary, terminal: bool, diagnostics: &mut Diagnostics<'_>) {
    diagnostics::notice(diagnostics.err, "");
    let line = format!(
        "✗ {} fail / {} warn / {} total",
        summary.fails, summary.warns, summary.total
    );
    diagnostics::notice(diagnostics.err, &styled(&line, 31, terminal));
}

/// The glyph of `status`, in its colour when `terminal`.
fn glyph(status: CheckStatus, terminal: bool) -> String {
    let (code, glyph) = match status {
        CheckStatus::Pass => (32, "✓"),
        CheckStatus::Warn => (33, "!"),
        CheckStatus::Fail => (31, "✗"),
    };
    styled(glyph, code, terminal)
}

/// `text` in SGR colour `code` when `terminal`, and as it is otherwise.
fn styled(text: &str, code: u8, terminal: bool) -> String {
    if terminal {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{DoctorEnd, DoctorEvent, Summary, report_failed, run, text};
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
        /// The results of the steps before the agent step, which a workspace of no agents answers four rows of.
        fn results_before_agents(&self) -> Vec<(&str, &str, CheckStatus)> {
            let mut results = self.results();
            results.retain(|(source, _, _)| *source != "agents");
            results
        }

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

    /// Runs the doctor over `files`, with the `git --version` answer of the core step ahead of `programs`.
    fn run_with(files: &MemoryFiles, programs: Scripted, stop_after: Option<usize>) -> Outcome {
        programs
            .answers
            .lock()
            .expect("the answers")
            .push_front(ended(0, "git version 2.43.0\n", ""));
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
        files
            .with("/ws/tools/.git", b"gitdir: x")
            .with("/ws/tools/winter-ext.toml", b"hooks = 1\n")
    }

    const GIT: (&str, &str, CheckStatus) = ("core", "git binary", CheckStatus::Pass);
    const CONFIG: (&str, &str, CheckStatus) = ("core", ".winter/config.toml", CheckStatus::Pass);
    const TOOLS: (&str, &str, CheckStatus) = ("core", "standalone repo: tools", CheckStatus::Pass);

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
            outcome.results_before_agents(),
            [
                GIT,
                CONFIG,
                TOOLS,
                ("port", "port config invariant", CheckStatus::Pass),
                ("port", "registry drift", CheckStatus::Pass),
                ("tools", "manifest", CheckStatus::Fail),
                ("services", "providers", CheckStatus::Warn),
                (
                    "skills",
                    "workspace skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: codex",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: opencode",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                ("skills", "skill discoverability: codex", CheckStatus::Pass),
                (
                    "skills",
                    "skill discoverability: opencode",
                    CheckStatus::Pass
                ),
            ]
        );
        assert_eq!(
            outcome.events[7].as_ref().unwrap().message,
            "no service provider is active"
        );
        assert_eq!(
            outcome.answer.unwrap(),
            Summary {
                total: 17,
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
            outcome.results_before_agents(),
            [
                GIT,
                CONFIG,
                TOOLS,
                ("port", "port config invariant", CheckStatus::Pass),
                ("port", "registry drift", CheckStatus::Pass),
                ("project", "doctor", CheckStatus::Fail),
                ("tools", "manifest", CheckStatus::Fail),
                ("services", "providers", CheckStatus::Warn),
                (
                    "skills",
                    "workspace skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: codex",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: opencode",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                ("skills", "skill discoverability: codex", CheckStatus::Pass),
                (
                    "skills",
                    "skill discoverability: opencode",
                    CheckStatus::Pass
                ),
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
            outcome.results_before_agents(),
            [
                GIT,
                CONFIG,
                ("port", "port config invariant", CheckStatus::Pass),
                ("port", "registry drift", CheckStatus::Pass),
                ("project", "alpha", CheckStatus::Pass),
                ("project", "beta", CheckStatus::Warn),
                ("services", "providers", CheckStatus::Warn),
                (
                    "skills",
                    "workspace skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: codex",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: opencode",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                ("skills", "skill discoverability: codex", CheckStatus::Pass),
                (
                    "skills",
                    "skill discoverability: opencode",
                    CheckStatus::Pass
                ),
            ]
        );
        let made = outcome.programs.made();
        assert_eq!(made.len(), 2);
        assert_eq!(made[1].timeout, None);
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
                GIT,
                CONFIG,
                TOOLS,
                ("port", "port config invariant", CheckStatus::Pass),
                ("port", "registry drift", CheckStatus::Pass),
                ("project", "alpha", CheckStatus::Pass),
                ("project", "beta", CheckStatus::Warn),
                ("services", "providers", CheckStatus::Warn),
                (
                    "skills",
                    "workspace skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: codex",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: opencode",
                    CheckStatus::Pass
                ),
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
            outcome.results_before_agents(),
            [
                GIT,
                CONFIG,
                TOOLS,
                ("port", "port config invariant", CheckStatus::Pass),
                ("port", "registry drift", CheckStatus::Pass),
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
                (
                    "skills",
                    "workspace skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: codex",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: opencode",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                ("skills", "skill discoverability: codex", CheckStatus::Pass),
                (
                    "skills",
                    "skill discoverability: opencode",
                    CheckStatus::Pass
                ),
            ]
        );
        assert_eq!(outcome.answer.unwrap().fails, 3);
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn the_core_rows_come_first_and_a_failing_link_listing_leaves_the_later_steps_running() {
        let files = workspace("doctor = \"probe.sh\"\n")
            .with_mode("/ws/probe.sh", b"#!/bin/sh\n", 0o755)
            .failing_dir("/ws/.claude/skills", std::io::ErrorKind::PermissionDenied)
            .with("/ws/AGENTS.md", b"x");
        let programs = Scripted::answering([ended(0, WORKSPACE_PROBE, "")]);

        let outcome = run_with(&files, programs, None);

        assert_eq!(
            outcome.results_before_agents()[..9],
            [
                GIT,
                CONFIG,
                ("core", "extension symlinks", CheckStatus::Fail),
                ("core", "AGENTS.md shim", CheckStatus::Fail),
                ("port", "port config invariant", CheckStatus::Pass),
                ("port", "registry drift", CheckStatus::Pass),
                ("project", "alpha", CheckStatus::Pass),
                ("project", "beta", CheckStatus::Warn),
                ("services", "providers", CheckStatus::Warn),
            ]
        );
        assert_eq!(outcome.writes, 0);
    }

    #[test]
    fn an_unparsable_state_file_fails_the_port_and_band_rows_and_the_later_steps_still_follow() {
        let files = workspace(&format!("{STANDALONE}[env.dormant.vars]\nA = \"1\"\n"))
            .with("/ws/tools/.git", b"gitdir: x")
            .with("/ws/.winter/state.toml", b"not [valid");

        let outcome = run_with(&files, Scripted::default(), None);

        assert_eq!(
            outcome.results_before_agents(),
            [
                GIT,
                CONFIG,
                TOOLS,
                ("core", "envs", CheckStatus::Fail),
                ("port", "port config invariant", CheckStatus::Pass),
                ("port", "registry drift", CheckStatus::Fail),
                ("env-vars", "env bands", CheckStatus::Fail),
                ("services", "providers", CheckStatus::Warn),
                (
                    "skills",
                    "workspace skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: codex",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "workspace skill discoverability: opencode",
                    CheckStatus::Pass
                ),
                (
                    "skills",
                    "skill discoverability: claude-code",
                    CheckStatus::Pass
                ),
                ("skills", "skill discoverability: codex", CheckStatus::Pass),
                (
                    "skills",
                    "skill discoverability: opencode",
                    CheckStatus::Pass
                ),
            ]
        );
        assert!(outcome.results().iter().any(|r| r.0 == "agents"));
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

    fn result(
        source: &str,
        name: &str,
        status: CheckStatus,
        message: &str,
        remediation: Option<&str>,
    ) -> ProbeResult {
        ProbeResult {
            source: source.to_owned(),
            name: name.to_owned(),
            status,
            message: message.to_owned(),
            remediation: remediation.map(str::to_owned),
        }
    }

    fn counted(results: &[ProbeResult]) -> Summary {
        let count = |status| results.iter().filter(|r| r.status == status).count();
        Summary {
            total: results.len(),
            fails: count(CheckStatus::Fail),
            warns: count(CheckStatus::Warn),
        }
    }

    fn rendered(results: &[ProbeResult], terminal: bool) -> String {
        text(results, &counted(results), terminal)
    }

    #[test]
    fn sources_group_in_first_seen_order_and_a_result_reads_glyph_name_message() {
        let results = [
            result("b", "one", CheckStatus::Pass, "fine", None),
            result("a", "two", CheckStatus::Pass, "", None),
            result("b", "three", CheckStatus::Pass, "ok", None),
        ];

        assert_eq!(
            rendered(&results, false),
            "\n[b]\n  ✓ one — fine\n  ✓ three — ok\n\n[a]\n  ✓ two\n\n✓ 3 pass\n"
        );
    }

    #[test]
    fn remediation_follows_a_fail_with_one_and_never_a_pass_or_warn() {
        let results = [
            result("s", "p", CheckStatus::Pass, "", Some("no")),
            result("s", "w", CheckStatus::Warn, "", Some("no")),
            result("s", "f", CheckStatus::Fail, "bad", Some("do this")),
            result("s", "g", CheckStatus::Fail, "bad", Some("")),
            result("s", "h", CheckStatus::Fail, "bad", None),
        ];

        assert_eq!(
            rendered(&results, false),
            "\n[s]\n  ✓ p\n  ! w\n  ✗ f — bad\n      → do this\n  ✗ g — bad\n  ✗ h — bad\n"
        );
    }

    #[test]
    fn only_the_glyph_carries_sgr_and_only_on_a_terminal() {
        let results = [
            result("s", "p", CheckStatus::Pass, "m", None),
            result("s", "w", CheckStatus::Warn, "m", None),
            result("s", "f", CheckStatus::Fail, "m", None),
        ];

        let styled = rendered(&results, true);

        assert!(styled.contains("\x1b[32m✓\x1b[0m p — m"), "{styled:?}");
        assert!(styled.contains("\x1b[33m!\x1b[0m w — m"), "{styled:?}");
        assert!(styled.contains("\x1b[31m✗\x1b[0m f — m"), "{styled:?}");
        assert!(!rendered(&results, false).contains('\x1b'));
    }

    #[test]
    fn the_stdout_footer_is_a_warn_count_an_all_pass_count_or_nothing_after_a_fail() {
        let pass = result("s", "p", CheckStatus::Pass, "", None);
        let warn = result("s", "w", CheckStatus::Warn, "", None);
        let fail = result("s", "f", CheckStatus::Fail, "", None);

        assert!(rendered(&[pass.clone(), warn.clone()], false).ends_with("\n! 1 warn / 2 total\n"));
        assert!(rendered(std::slice::from_ref(&pass), false).ends_with("\n✓ 1 pass\n"));
        let failed = rendered(&[pass, warn, fail], false);
        assert!(failed.ends_with("  ✗ f\n"), "{failed:?}");
    }

    fn footer(terminal: bool) -> String {
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let summary = Summary {
            total: 5,
            fails: 2,
            warns: 1,
        };
        report_failed(&summary, terminal, &mut diagnostics);
        String::from_utf8(err).expect("UTF-8")
    }

    #[test]
    fn the_stderr_footer_is_an_empty_line_then_the_counts_red_on_a_terminal_only() {
        assert_eq!(footer(false), "\n✗ 2 fail / 1 warn / 5 total\n");
        assert_eq!(
            footer(true),
            "\n\x1b[31m✗ 2 fail / 1 warn / 5 total\x1b[0m\n"
        );
    }

    #[test]
    fn an_agents_dir_that_is_no_string_fails_while_the_other_agent_rows_still_come() {
        let files = MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                b"adopt_extensions = \"all\"\n[[standalone_repository]]\nname = \"tools\"\n",
            )
            .with(
                "/ws/tools/winter-ext.toml",
                b"prefix = \"tools\"\nagents_dir = 1\n",
            );

        let outcome = run_with(&files, Scripted::default(), None);

        let results = outcome.results();
        let total = results.len();
        assert!(results.contains(&("agents", "agent names: uniqueness", CheckStatus::Pass)));
        assert_eq!(
            results.last(),
            Some(&("agents", "agent source: tools", CheckStatus::Fail))
        );
        let summary = outcome.answer.expect("a summary");
        assert!(summary.fails >= 1);
        assert_eq!(summary.total, total);
    }

    #[test]
    fn an_unreadable_skill_gives_its_skill_source_warn_after_the_drift_rows_and_the_providers() {
        let files = workspace("")
            .with("/ws/skills/a/SKILL.md", &[0xff, 0xfe])
            .with("/ws/.opencode/skill/ws-a/SKILL.md", b"x");

        let outcome = run_with(&files, Scripted::default(), None);

        let results = outcome.results_before_agents();
        let providers = results
            .iter()
            .position(|r| *r == ("services", "providers", CheckStatus::Warn))
            .expect("the providers row");
        assert_eq!(results.len(), providers + 8);
        assert_eq!(results[providers + 6].1, "skill discoverability: opencode");
        assert_eq!(results[providers + 7].0, "skills");
        assert!(
            results[providers + 7].1.starts_with("skill source: "),
            "{results:?}"
        );
    }
}
