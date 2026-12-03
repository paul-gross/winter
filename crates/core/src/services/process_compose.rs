//! The process-compose service provider.

pub(crate) mod config;
pub(crate) mod declarations;
pub(crate) mod doctor;
pub(crate) mod instance;
pub(crate) mod lifecycle;
pub(crate) mod logs;
pub(crate) mod status;
#[cfg(test)]
mod status_tests;

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::declarations::DeclScope;
use super::provider::{
    Backend, Declared, DoctorCheck, Invocation, LogOptions, LogSink, ProviderFailure,
    ServiceProvider, StatusDocument, Target,
};
use crate::scope_env::LaunchEnvironment;

/// The provider that runs services under one process-compose daemon per scope.
///
/// Status reads the launch environment's port base and inspects the scope without locking or writing.
/// Declared services precede undeclared supervisor processes. An absent endpoint reports stopped services;
/// stale and malformed endpoints fail with exit 1 rather than appearing ready. Declaration failures name
/// the provider configuration file, and unreachable endpoints name the recovery commands.
#[derive(Default)]
pub struct ProcessCompose;

impl ServiceProvider for ProcessCompose {
    fn backend(&self) -> Backend {
        Backend::ProcessCompose
    }

    fn declared(&self, call: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure> {
        let declarations = declarations::load(call.files, call.root, call.diagnostics)
            .map_err(|error| error.failure(call.root))?;
        let of = |services: &[declarations::PcService], scope: DeclScope| {
            let declare = move |service: &declarations::PcService| Declared {
                name: service.name.clone(),
                scope: scope.into(),
            };
            services.iter().map(declare).collect::<Vec<_>>()
        };
        let mut declared = of(&declarations.workspace_services, DeclScope::Workspace);
        declared.extend(of(&declarations.services, DeclScope::Project));
        Ok(declared)
    }

    fn up(
        &self,
        _: &mut Invocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
        _: Duration,
    ) -> Result<(), ProviderFailure> {
        unbuilt("up")
    }

    fn down(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        lifecycle::down(call, target, env).map_err(ProviderFailure::from)
    }

    fn status(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        status::status(call, target, env).map_err(Into::into)
    }

    fn restart(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
    ) -> Result<(), ProviderFailure> {
        lifecycle::restart(call, patterns).map_err(ProviderFailure::from)
    }

    fn logs(
        &self,
        _: &mut Invocation<'_, '_>,
        _: &[String],
        _: &LogOptions,
        _: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        unbuilt("logs")
    }

    fn doctor(&self, call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
        doctor::doctor(call)
    }

    /// Never the fallback socket directory, which every scope of the user shares.
    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf> {
        vec![root.join(env).join(instance::STATE_DIR)]
    }
}

/// The failure of an action the provider does not perform yet.
fn unbuilt<T>(action: &str) -> Result<T, ProviderFailure> {
    Err(ProviderFailure {
        exit: 1,
        message: format!("the process-compose provider does not support `{action}` yet"),
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::ProcessCompose;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::Finished;
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::services::provider::*;
    use crate::services::testing::{Scripted, ended};
    use crate::services::testing::{
        Unread, assert_unbuilt, calling, calling_over, environment, target,
    };

    #[test]
    fn backend_is_process_compose() {
        let provider: &dyn ServiceProvider = &ProcessCompose;
        assert_eq!(provider.backend(), Backend::ProcessCompose);
    }

    #[test]
    fn env_state_is_the_provider_directory_of_the_environment_alone() {
        let provider: &dyn ServiceProvider = &ProcessCompose;
        assert_eq!(
            provider.env_state(Path::new("/ws"), "alpha"),
            [PathBuf::from("/ws/alpha/.winter/process-compose")]
        );
    }

    fn declaring(text: &str) -> Result<Vec<Declared>, ProviderFailure> {
        let files = MemoryFiles::default().with(
            "/ws/.winter/config/service-process-compose/config.toml",
            text.as_bytes(),
        );
        calling_over(&ProcessCompose, files, |provider, call| {
            provider.declared(call)
        })
    }

    #[test]
    fn declared_lists_workspace_services_and_then_project_services_in_declaration_order() {
        let service = |name: &str, scope: &str| {
            format!("[[service]]\nname = \"{name}\"\ncmd = \"run\"\nscope = \"{scope}\"\n")
        };
        let text = [
            service("a", "project"),
            service("w1", "workspace"),
            service("b", "project"),
            service("w2", "workspace"),
        ]
        .concat();
        let declared = |name: &str, scope| Declared {
            name: name.to_owned(),
            scope,
        };
        assert_eq!(
            declaring(&text).expect("declares"),
            [
                declared("w1", DeclaredScope::Workspace),
                declared("w2", DeclaredScope::Workspace),
                declared("a", DeclaredScope::Env),
                declared("b", DeclaredScope::Env),
            ]
        );
    }

    #[test]
    fn declared_fails_with_exit_1_for_a_file_with_only_a_violation() {
        let failure = declaring("[[service]]\nname = \"a\"\ncmd = \"run\"\nport = 0\n")
            .expect_err("a violation");
        assert_eq!(failure.exit, 1);
        assert!(failure.message.contains("'a'"), "{}", failure.message);
    }

    #[test]
    fn declared_fails_with_exit_1_for_a_missing_file() {
        let failure = calling(&ProcessCompose, |provider, call| provider.declared(call))
            .expect_err("no file");
        assert_eq!(failure.exit, 1);
    }

    #[test]
    fn up_fails_naming_the_action() {
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.up(call, &target(), &environment(), Duration::from_secs(1))
        });
        assert_unbuilt(answer, "up");
    }

    const CONFIG: &str = "/ws/.winter/config/service-process-compose/config.toml";
    const ALPHA_SOCKET: &str = "/ws/alpha/.winter/process-compose/pc.sock";
    const BETA_SOCKET: &str = "/ws/beta/.winter/process-compose/pc.sock";

    /// A workspace whose scopes `alpha` and `beta` hold sockets, with `process-compose` on `PATH`.
    fn workspace() -> MemoryHost {
        let host = MemoryHost::default();
        for socket in [ALPHA_SOCKET, BETA_SOCKET] {
            let state = Path::new(socket).parent().expect("state");
            host.create_dir_all(state, 0o700).expect("state");
            host.replace(Path::new(socket), b"").expect("socket");
        }
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/bin/process-compose".into());
        host
    }

    fn declaration() -> MemoryFiles {
        let service = |name: &str| format!("[[service]]\nname = \"{name}\"\ncmd = \"run\"\n");
        let text = ["api", "web", "worker"].map(service).concat();
        MemoryFiles::default().with(CONFIG, text.as_bytes())
    }

    /// Restarts `patterns` over `files`, `host`, and `programs`, with `vars` as the environment; answers it
    /// and what was warned.
    fn restarting(
        files: &MemoryFiles,
        host: &MemoryHost,
        programs: &Scripted,
        vars: &[(&str, &str)],
        patterns: &[&str],
    ) -> (Result<(), ProviderFailure>, String) {
        let snapshot = ProcessEnv::from_vars(
            vars.iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let answer = {
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            let mut call = Invocation {
                root: Path::new("/ws"),
                service_prefix: "acme",
                ports_per_env: 10,
                snapshot: &snapshot,
                files,
                host,
                programs,
                interrupts: &interrupts,
                diagnostics: &mut diagnostics,
            };
            let patterns: Vec<String> = patterns.iter().map(|&p| p.to_owned()).collect();
            ProcessCompose.restart(&mut call, &patterns)
        };
        (answer, String::from_utf8(err).expect("utf-8"))
    }

    const ON_PATH: &[(&str, &str)] = &[("PATH", "/bin")];

    fn list(names: &[&str]) -> std::io::Result<Finished> {
        let entries: Vec<String> = names
            .iter()
            .map(|n| format!("{{\"name\":\"{n}\"}}"))
            .collect();
        ended(0, &format!("[{}]", entries.join(",")), "")
    }

    fn calls(programs: &Scripted) -> Vec<String> {
        programs
            .made()
            .iter()
            .map(|made| {
                let words: Vec<&str> = made.args.iter().filter_map(|w| w.to_str()).collect();
                words[words.len().saturating_sub(2)..].join(" ")
            })
            .collect()
    }

    #[test]
    fn a_restart_operand_with_a_wildcard_or_empty_scope_is_refused_before_any_call() {
        for operand in ["*/api", "/api", "*", "", "al*/api"] {
            let programs = Scripted::default();
            let (answer, written) = restarting(
                &declaration(),
                &workspace(),
                &programs,
                ON_PATH,
                &["alpha/api", operand],
            );
            let failure = answer.expect_err("refused");
            assert_eq!(failure.exit, 1);
            assert!(failure.message.contains("restart"), "{}", failure.message);
            assert_eq!(programs.made().len(), 0, "{operand}");
            assert_eq!(written, "");
        }
    }

    #[test]
    fn a_scope_without_a_match_fails_the_whole_restart_before_any_lock_or_call() {
        let host = workspace();
        let programs = Scripted::default();
        let (answer, _) = restarting(
            &declaration(),
            &host,
            &programs,
            ON_PATH,
            &["beta/api", "alpha/nosuch"],
        );
        let failure = answer.expect_err("no match");
        assert!(failure.message.contains("alpha"), "{}", failure.message);
        assert!(failure.message.contains("nosuch"), "{}", failure.message);
        assert_eq!(programs.made().len(), 0);
        assert!(!host.exists(Path::new("/ws/alpha/.winter/process-compose/lock")));
        assert!(!host.exists(Path::new("/ws/beta/.winter/process-compose/lock")));
    }

    #[test]
    fn a_missing_program_fails_before_any_call() {
        let programs = Scripted::default();
        let (answer, _) = restarting(
            &declaration(),
            &workspace(),
            &programs,
            &[("PATH", "/nowhere")],
            &["alpha"],
        );
        assert!(answer.expect_err("absent").message.contains("not on PATH"));
    }

    #[test]
    fn a_declaration_failure_reads_as_the_declared_failure_of_the_same_file() {
        let programs = Scripted::default();
        let broken = MemoryFiles::default().with(
            CONFIG,
            b"[[service]]\nname = \"a\"\ncmd = \"run\"\nport = 0\n",
        );
        let (answer, _) = restarting(&broken, &workspace(), &programs, ON_PATH, &["alpha"]);
        let declared = calling_over(&ProcessCompose, broken, |provider, call| {
            provider.declared(call)
        });
        assert_eq!(
            answer.expect_err("restart"),
            declared.expect_err("declared")
        );
        let (answer, _) = restarting(
            &MemoryFiles::default(),
            &workspace(),
            &programs,
            ON_PATH,
            &["alpha"],
        );
        assert!(
            answer
                .expect_err("missing")
                .message
                .contains("no such file")
        );
        assert_eq!(programs.made().len(), 0);
    }

    #[test]
    fn a_scope_restarts_the_declared_names_its_instance_lists_in_list_order() {
        let programs = Scripted::answering([
            list(&["worker", "extra", "api"]),
            ended(0, "", ""),
            ended(0, "", ""),
        ]);
        let (answer, _) = restarting(&declaration(), &workspace(), &programs, ON_PATH, &["alpha"]);
        answer.expect("restarted");
        assert_eq!(
            calls(&programs),
            ["list -o json", "restart worker", "restart api"]
                .map(|call| call.replace("list -o json", "-o json"))
        );
    }

    #[test]
    fn an_instance_that_lists_none_of_the_matches_is_no_match() {
        let programs = Scripted::answering([list(&["extra"])]);
        let (answer, _) = restarting(
            &declaration(),
            &workspace(),
            &programs,
            ON_PATH,
            &["alpha/api"],
        );
        let failure = answer.expect_err("none listed");
        assert!(failure.message.contains("api"), "{}", failure.message);
        assert_eq!(programs.made().len(), 1);
    }

    #[test]
    fn an_absent_instance_has_nothing_to_restart_and_names_up() {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/bin/process-compose".into());
        host.create_dir_all(Path::new("/ws/alpha"), 0o700)
            .expect("root");
        let programs = Scripted::default();
        let (answer, _) = restarting(&declaration(), &host, &programs, ON_PATH, &["alpha"]);
        let failure = answer.expect_err("absent");
        assert!(
            failure.message.contains("winter service up alpha"),
            "{}",
            failure.message
        );
        assert_eq!(programs.made().len(), 0);
    }

    #[test]
    fn a_stale_instance_has_nothing_to_restart() {
        let programs = Scripted::answering([ended(1, "", "refused")]);
        let (answer, _) = restarting(&declaration(), &workspace(), &programs, ON_PATH, &["alpha"]);
        assert!(
            answer
                .expect_err("stale")
                .message
                .contains("winter service up alpha")
        );
    }

    #[test]
    fn scopes_restart_in_the_order_first_given() {
        let programs = Scripted::answering([
            list(&["api"]),
            ended(0, "", ""),
            list(&["web"]),
            ended(0, "", ""),
        ]);
        let (answer, _) = restarting(
            &declaration(),
            &workspace(),
            &programs,
            ON_PATH,
            &["beta/api", "alpha/web", "beta/nosuch*"],
        );
        answer.expect("restarted");
        let made = programs.made();
        let socket = |index: usize| made[index].args.iter().any(|w| w == BETA_SOCKET);
        assert!(socket(0) && socket(1));
        assert!(!socket(2) && !socket(3));
    }

    #[test]
    fn a_failed_restart_ends_the_action_before_the_next_scope() {
        let programs = Scripted::answering([list(&["api"]), ended(1, "", "boom")]);
        let (answer, _) = restarting(
            &declaration(),
            &workspace(),
            &programs,
            ON_PATH,
            &["beta/api", "alpha/api"],
        );
        let failure = answer.expect_err("failed");
        assert!(
            failure.message.contains("restart api"),
            "{}",
            failure.message
        );
        assert_eq!(programs.made().len(), 2);
    }

    #[test]
    fn an_unreadable_process_list_is_malformed_and_restarts_nothing() {
        let programs = Scripted::answering([ended(0, "not json", "")]);
        let (answer, _) = restarting(&declaration(), &workspace(), &programs, ON_PATH, &["alpha"]);
        let failure = answer.expect_err("malformed");
        assert!(failure.message.contains("alpha"), "{}", failure.message);
        assert!(
            failure.message.contains(ALPHA_SOCKET),
            "{}",
            failure.message
        );
        assert_eq!(programs.made().len(), 1);
    }

    #[test]
    fn a_restart_call_removes_the_managed_names_and_sets_none() {
        let programs = Scripted::answering([list(&["api"]), ended(0, "", "")]);
        let vars = [("PATH", "/bin"), ("WINTER_ENV", "stale")];
        let (answer, _) = restarting(
            &declaration(),
            &workspace(),
            &programs,
            &vars,
            &["alpha/api"],
        );
        answer.expect("restarted");
        for made in programs.made() {
            assert!(made.remove.iter().any(|name| name == "WINTER_ENV"));
            assert!(made.env.is_empty());
        }
    }

    #[test]
    fn a_scope_without_a_root_restarts_unlocked_with_one_warning() {
        use sha2::{Digest, Sha256};
        // A scope name so long that the control socket sits under the runtime directory, which outlives the root.
        let scope = "s".repeat(80);
        let digest = Sha256::digest(format!("/ws/{scope}").as_bytes());
        let hash: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/bin/process-compose".into());
        let dir = Path::new("/run/u").join(format!("winter-pc-{}", host.uid()));
        host.create_dir_all(&dir, 0o700).expect("dir");
        host.replace(&dir.join(format!("{hash}.sock")), b"")
            .expect("socket");
        let programs = Scripted::answering([list(&["api"]), ended(0, "", "")]);
        let vars = [("PATH", "/bin"), ("XDG_RUNTIME_DIR", "/run/u")];
        let operand = format!("{scope}/api");
        let (answer, written) = restarting(&declaration(), &host, &programs, &vars, &[&operand]);
        answer.expect("restarted");
        assert_eq!(written.matches("warning").count(), 1, "{written}");
        assert!(written.contains("without the scope lock"), "{written}");
        assert_eq!(programs.made().len(), 2);
    }

    #[test]
    fn logs_fails_naming_the_action() {
        let options = LogOptions {
            tail: Tail::All,
            since: None,
            until: None,
            follow: false,
            timestamps: false,
        };
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.logs(call, &["alpha/api".to_owned()], &options, &mut Unread)
        });
        assert_unbuilt(answer, "logs");
    }
}
