//! The process-compose service provider.

pub(crate) mod config;
pub(crate) mod declarations;
pub(crate) mod doctor;
pub(crate) mod instance;
pub(crate) mod lifecycle;
pub(crate) mod logs;
#[cfg(test)]
mod logs_tests;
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
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
        budget: Duration,
    ) -> Result<(), ProviderFailure> {
        lifecycle::up(call, target, env, budget).map_err(ProviderFailure::from)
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

    /// Follow is not built yet, and fails naming the action before any file is read.
    fn logs(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
        options: &LogOptions,
        sink: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        if options.follow {
            return unbuilt("logs");
        }
        logs::logs(call, patterns, options, sink).map_err(ProviderFailure::from)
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
    use std::path::{Path, PathBuf};

    use super::{ProcessCompose, instance};
    use crate::files::MemoryFiles;
    use crate::programs::Finished;
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::services::provider::*;
    use crate::services::testing::{Scripted, ended, invoking};
    use crate::services::testing::{Unread, assert_unbuilt, calling, calling_over};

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

    const CONFIG: &str = "/ws/.winter/config/service-process-compose/config.toml";
    const ALPHA_SOCKET: &str = "/ws/alpha/.winter/process-compose/pc.sock";
    const BETA_SOCKET: &str = "/ws/beta/.winter/process-compose/pc.sock";
    const WORKSPACE_SOCKET: &str = "/ws/.winter/process-compose/pc.sock";
    const ON_PATH: &[(&str, &str)] = &[("PATH", "/bin")];

    /// A host with `process-compose` on `/bin` and a socket file at each of `sockets`, their directories made.
    fn host_with(sockets: &[&str]) -> MemoryHost {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/bin/process-compose".into());
        for socket in sockets {
            let socket = Path::new(socket);
            host.create_dir_all(socket.parent().expect("state"), 0o700)
                .expect("state");
            host.replace(socket, b"").expect("socket");
        }
        host
    }

    /// Scopes `alpha` and `beta`, each with an instance's socket file.
    fn workspace() -> MemoryHost {
        host_with(&[ALPHA_SOCKET, BETA_SOCKET])
    }

    /// Project services `api`, `web`, and `worker`, and the workspace service `dash`.
    fn declaration() -> MemoryFiles {
        let service = |name: &str, scope: &str| {
            format!("[[service]]\nname = \"{name}\"\ncmd = \"run\"\nscope = \"{scope}\"\n")
        };
        let text = [
            service("api", "project"),
            service("web", "project"),
            service("worker", "project"),
            service("dash", "workspace"),
        ]
        .concat();
        MemoryFiles::default().with(CONFIG, text.as_bytes())
    }

    /// Restarts `patterns` through `ServiceProvider`; answers it and what was written on stderr.
    fn restarting(
        files: &MemoryFiles,
        host: &MemoryHost,
        programs: &Scripted,
        vars: &[(&str, &str)],
        patterns: &[&str],
    ) -> (Result<(), ProviderFailure>, String) {
        let patterns: Vec<String> = patterns.iter().map(|&pattern| pattern.to_owned()).collect();
        invoking(files, host, programs, vars, |call| {
            ProcessCompose.restart(call, &patterns)
        })
    }

    /// A `process list -o json` that lists `names`.
    fn list(names: &[&str]) -> std::io::Result<Finished> {
        let entries: Vec<String> = names
            .iter()
            .map(|name| format!("{{\"name\":\"{name}\"}}"))
            .collect();
        ended(0, &format!("[{}]", entries.join(",")), "")
    }

    fn list_call(socket: &str) -> Vec<String> {
        command(socket, &["process", "list", "-o", "json"])
    }

    fn restart_call(socket: &str, name: &str) -> Vec<String> {
        command(socket, &["process", "restart", name])
    }

    fn command(socket: &str, words: &[&str]) -> Vec<String> {
        ["process-compose", "-U", "-u", socket]
            .iter()
            .chain(words)
            .map(|&word| word.to_owned())
            .collect()
    }

    /// Every command line `programs` was given, in order.
    fn calls(programs: &Scripted) -> Vec<Vec<String>> {
        programs
            .made()
            .iter()
            .map(|made| made.words().into_iter().map(str::to_owned).collect())
            .collect()
    }

    #[test]
    fn a_restart_operand_with_a_wildcard_or_empty_scope_is_refused_before_any_call() {
        for (operand, scope) in [
            ("*/api", "'*'"),
            ("/api", "''"),
            ("*", "'*'"),
            ("", "''"),
            ("al*/api", "'al*'"),
        ] {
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
            assert_eq!(
                failure.message,
                format!(
                    "restart: scope {scope} must be one concrete scope, not empty or a pattern"
                )
            );
            assert_eq!(programs.made().len(), 0, "{operand}");
            assert_eq!(written, "");
        }
    }

    #[test]
    fn a_scope_without_a_match_fails_the_whole_restart_before_any_lock_or_call() {
        let host = workspace();
        // Taking either scope's lock would fail as an I/O error, so the answer shows no lock was taken.
        for lock in [ALPHA_SOCKET, BETA_SOCKET] {
            host.state.lock().expect("state").errors.insert(
                ("lock", Path::new(lock).with_file_name("lock")),
                Box::new(|| std::io::ErrorKind::PermissionDenied.into()),
            );
        }
        let programs = Scripted::default();
        let (answer, written) = restarting(
            &declaration(),
            &host,
            &programs,
            ON_PATH,
            &["beta/api", "alpha/nosuch"],
        );
        assert_eq!(
            answer.expect_err("no match").message,
            "scope alpha: no service to restart matches nosuch"
        );
        assert_eq!(programs.made().len(), 0);
        assert_eq!(written, "");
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
        assert_eq!(programs.made().len(), 0);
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
        let declared = declared.expect_err("declared");
        assert!(declared.message.starts_with(CONFIG), "{}", declared.message);
        assert_eq!(answer.expect_err("restart"), declared);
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
            list(&["worker", "extra", "dash", "api"]),
            ended(0, "", ""),
            ended(0, "", ""),
        ]);
        let (answer, _) = restarting(&declaration(), &workspace(), &programs, ON_PATH, &["alpha"]);
        answer.expect("restarted");
        assert_eq!(
            calls(&programs),
            [
                list_call(ALPHA_SOCKET),
                restart_call(ALPHA_SOCKET, "worker"),
                restart_call(ALPHA_SOCKET, "api"),
            ]
        );
    }

    #[test]
    fn the_workspace_scope_restarts_workspace_services_alone() {
        let host = host_with(&[WORKSPACE_SOCKET]);
        let programs = Scripted::default();
        let (answer, _) = restarting(
            &declaration(),
            &host,
            &programs,
            ON_PATH,
            &["workspace/api"],
        );
        assert_eq!(
            answer.expect_err("a project service").message,
            "scope workspace: no service to restart matches api"
        );
        assert_eq!(programs.made().len(), 0);

        let programs = Scripted::answering([list(&["api", "dash"]), ended(0, "", "")]);
        let (answer, _) = restarting(&declaration(), &host, &programs, ON_PATH, &["workspace"]);
        answer.expect("restarted");
        assert_eq!(
            calls(&programs),
            [
                list_call(WORKSPACE_SOCKET),
                restart_call(WORKSPACE_SOCKET, "dash"),
            ]
        );

        let programs = Scripted::default();
        let (answer, _) = restarting(
            &declaration(),
            &workspace(),
            &programs,
            ON_PATH,
            &["alpha/dash"],
        );
        assert_eq!(
            answer.expect_err("a workspace service").message,
            "scope alpha: no service to restart matches dash"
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
        assert_eq!(
            answer.expect_err("none listed").message,
            "scope alpha: no service to restart matches api"
        );
        assert_eq!(calls(&programs), [list_call(ALPHA_SOCKET)]);
    }

    #[test]
    fn a_rooted_scope_without_a_socket_has_nothing_to_restart_and_names_up() {
        let host = host_with(&[]);
        host.create_dir_all(Path::new("/ws/alpha"), 0o700)
            .expect("root");
        let programs = Scripted::default();
        let (answer, written) = restarting(&declaration(), &host, &programs, ON_PATH, &["alpha"]);
        assert_eq!(
            answer.expect_err("absent").message,
            "scope alpha: no running instance to restart; run `winter service up alpha` first"
        );
        assert_eq!(programs.made().len(), 0);
        assert_eq!(written, "");
    }

    #[test]
    fn a_scope_without_a_root_or_a_socket_has_nothing_to_restart_and_warns_nothing() {
        let programs = Scripted::default();
        let (answer, written) = restarting(
            &declaration(),
            &host_with(&[]),
            &programs,
            ON_PATH,
            &["alpha"],
        );
        assert!(
            answer
                .expect_err("no root")
                .message
                .contains("winter service up alpha")
        );
        assert_eq!(programs.made().len(), 0);
        assert_eq!(written, "");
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
        assert_eq!(calls(&programs), [list_call(ALPHA_SOCKET)]);
    }

    #[test]
    fn scopes_restart_in_the_order_first_given_each_with_its_own_globs() {
        let all = ["api", "web", "worker"];
        let programs = Scripted::answering([
            list(&all),
            ended(0, "", ""),
            ended(0, "", ""),
            list(&all),
            ended(0, "", ""),
        ]);
        let (answer, _) = restarting(
            &declaration(),
            &workspace(),
            &programs,
            ON_PATH,
            &["beta/api", "alpha/web", "beta/wor*"],
        );
        answer.expect("restarted");
        assert_eq!(
            calls(&programs),
            [
                list_call(BETA_SOCKET),
                restart_call(BETA_SOCKET, "api"),
                restart_call(BETA_SOCKET, "worker"),
                list_call(ALPHA_SOCKET),
                restart_call(ALPHA_SOCKET, "web"),
            ]
        );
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
        assert_eq!(
            answer.expect_err("failed").message,
            "process-compose restart api failed: exit 1: boom"
        );
        assert_eq!(
            calls(&programs),
            [list_call(BETA_SOCKET), restart_call(BETA_SOCKET, "api")]
        );
    }

    #[test]
    fn an_unreadable_process_list_is_malformed_and_restarts_nothing() {
        let programs = Scripted::answering([ended(0, "not json", "")]);
        let (answer, _) = restarting(&declaration(), &workspace(), &programs, ON_PATH, &["alpha"]);
        let failure = answer.expect_err("malformed");
        assert!(
            failure
                .message
                .starts_with(&format!("scope alpha: the daemon at {ALPHA_SOCKET}")),
            "{}",
            failure.message
        );
        assert_eq!(calls(&programs), [list_call(ALPHA_SOCKET)]);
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
        let made = programs.made();
        assert_eq!(made.len(), 2);
        for made in made {
            assert!(made.remove.iter().any(|name| name == "WINTER_ENV"));
            assert!(made.env.is_empty());
        }
    }

    #[test]
    fn a_scope_without_a_root_restarts_unlocked_with_one_warning() {
        // A scope name so long that its control socket sits under the runtime directory, which outlives the root.
        let scope = "s".repeat(80);
        let vars = [("PATH", "/bin"), ("XDG_RUNTIME_DIR", "/run/u")];
        let host = host_with(&[]);
        let (socket, _) = invoking(
            &MemoryFiles::default(),
            &host,
            &Scripted::default(),
            &vars,
            |call| instance::socket_path(&instance::PcScope::of(call.root, &scope), call),
        );
        let socket = socket.expect("the fallback socket");
        assert!(socket.starts_with("/run/u"), "{}", socket.display());
        let socket = socket.to_str().expect("utf-8").to_owned();
        let host = host_with(&[&socket]);
        let programs = Scripted::answering([list(&["api"]), ended(0, "", "")]);
        let operand = format!("{scope}/api");
        let (answer, written) = restarting(&declaration(), &host, &programs, &vars, &[&operand]);
        answer.expect("restarted");
        assert_eq!(written.lines().count(), 1, "{written}");
        assert!(written.contains("without the scope lock"), "{written}");
        assert_eq!(
            calls(&programs),
            [list_call(&socket), restart_call(&socket, "api")]
        );
    }

    #[test]
    fn logs_with_follow_fails_naming_the_action() {
        let options = LogOptions {
            tail: Tail::All,
            since: None,
            until: None,
            follow: true,
            timestamps: false,
        };
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.logs(call, &["alpha/api".to_owned()], &options, &mut Unread)
        });
        assert_unbuilt(answer, "logs");
    }
}
