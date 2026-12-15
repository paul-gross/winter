//! The service domain: which providers are active, what they declare, and what `winter doctor` takes from them.

pub(crate) mod commands;
pub(crate) mod declarations;
pub(crate) mod dispatch;
pub(crate) mod docker;
pub(crate) mod host;
pub(crate) mod logs;
pub(crate) mod observe;
pub(crate) mod process_compose;
pub(crate) mod provider;
pub(crate) mod restart;
pub(crate) mod route;
pub(crate) mod runtime;
#[cfg(test)]
pub(crate) mod testing;
pub(crate) mod tmux;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::diagnostics::{self, Diagnostics};
use crate::files::ReadFiles;
use crate::workspace_files::provider_configs;
use dispatch::{DispatchError, DispatchPorts};
use docker::Docker;
use process_compose::ProcessCompose;
use provider::{
    Backend, CheckStatus, Declared, DeclaredScope, DoctorCheck, ProviderFailure, ServiceProvider,
};
use tmux::Tmux;

/// The providers of one command, with what each declares.
pub struct ProviderIndex<'p> {
    /// The active providers, in provider order; none when no provider is active.
    pub entries: Vec<IndexEntry<'p>>,
}

/// The scope-qualified names of what `index` holds as declared.
pub(crate) fn catalog(index: &ProviderIndex<'_>) -> Vec<String> {
    let mut workspace = BTreeSet::new();
    let mut env = BTreeSet::new();
    let declared = index
        .entries
        .iter()
        .filter_map(|entry| entry.declared.as_ref()?.as_ref().ok())
        .flatten();
    for service in declared {
        match service.scope {
            DeclaredScope::Workspace => workspace.insert(&service.name),
            DeclaredScope::Env => env.insert(&service.name),
        };
    }
    workspace
        .iter()
        .map(|name| format!("workspace/{name}"))
        .chain(env.iter().map(|name| format!("*/{name}")))
        .collect()
}

/// One active provider of a [`ProviderIndex`].
pub struct IndexEntry<'p> {
    pub provider: &'p dyn ServiceProvider,
    /// `None` when the declarations were not read.
    pub declared: Option<Result<Vec<Declared>, ProviderFailure>>,
}

impl ProviderIndex<'_> {
    /// The refusal of a name two providers declare, whatever the scope each declares it in; `None` where no name
    /// is shared.
    ///
    /// The name is the first found declared by an earlier provider too, reading the entries in provider order and
    /// each one's declarations in their order. An entry whose declarations are unread or failed declares nothing.
    pub fn collision(&self) -> Option<DispatchError> {
        let mut owners = BTreeMap::new();
        for entry in &self.entries {
            let Some(Ok(declared)) = &entry.declared else {
                continue;
            };
            let second = entry.provider.backend();
            for service in declared {
                let first = *owners.entry(service.name.as_str()).or_insert(second);
                if first != second {
                    return Some(DispatchError::Collision {
                        service: service.name.clone(),
                        first,
                        second,
                    });
                }
            }
        }
        None
    }
}

/// When [`declared_index`] reads what the providers declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadDeclared {
    Always,
    /// Only when two or more providers are active: one alone owns every service.
    WhenSeveral,
}

/// The providers built into this binary, a fresh list on each call: docker, process-compose, then tmux.
pub(crate) fn builtin() -> Vec<Box<dyn ServiceProvider>> {
    vec![
        Box::new(Docker::default()),
        Box::new(ProcessCompose),
        Box::new(Tmux),
    ]
}

/// What the configuration files of one backend say.
enum Configuration {
    Current(PathBuf),
    /// A file under the old directory name, and none under the current one.
    Removed {
        old: PathBuf,
        new: PathBuf,
    },
    Absent,
}

fn configuration(ports: &DispatchPorts<'_>, backend: Backend) -> Configuration {
    configuration_of(ports.files, &ports.workspace.root, backend)
}

fn configuration_of(files: &dyn ReadFiles, root: &Path, backend: Backend) -> Configuration {
    let [current, old] = provider_configs(root, backend.name());
    if files.exists(&current) {
        Configuration::Current(current)
    } else if files.exists(&old) {
        Configuration::Removed { old, new: current }
    } else {
        Configuration::Absent
    }
}

/// Whether `backend` has a configuration file under the current directory name in the workspace at `root`: the
/// test [`active`] applies to each backend.
pub(crate) fn configured(files: &dyn ReadFiles, root: &Path, backend: Backend) -> bool {
    matches!(
        configuration_of(files, root, backend),
        Configuration::Current(_)
    )
}

/// The provider of `ports` for `backend`; a configured backend is active only where there is one.
fn implementation<'p>(
    ports: &DispatchPorts<'p>,
    backend: Backend,
) -> Option<&'p dyn ServiceProvider> {
    ports
        .providers
        .iter()
        .find(|provider| provider.backend() == backend)
        .map(|provider| provider.as_ref() as &dyn ServiceProvider)
}

/// The providers of `ports` whose configuration file exists, in provider order; none is no active provider.
///
/// A configuration left under the old directory name alone, for any backend, refuses before any method of any
/// provider is called.
pub fn active<'p>(
    ports: &DispatchPorts<'p>,
) -> Result<Vec<&'p dyn ServiceProvider>, DispatchError> {
    let mut configured = Vec::new();
    for backend in Backend::ALL {
        match configuration(ports, backend) {
            Configuration::Current(_) => configured.push(backend),
            Configuration::Removed { old, new } => {
                return Err(DispatchError::RemovedLayout { backend, old, new });
            }
            Configuration::Absent => {}
        }
    }
    Ok(configured
        .into_iter()
        .filter_map(|backend| implementation(ports, backend))
        .collect())
}

/// One entry for each of `active`, in its order, with each `declared` called once where `read` asks for it.
///
/// A failed `declared` is kept in its entry and warned about on stderr.
pub fn declared_index<'p>(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    active: &[&'p dyn ServiceProvider],
    read: ReadDeclared,
) -> ProviderIndex<'p> {
    let wanted = match read {
        ReadDeclared::Always => true,
        ReadDeclared::WhenSeveral => active.len() > 1,
    };
    let entries = active
        .iter()
        .map(|&provider| IndexEntry {
            provider,
            declared: wanted.then(|| declared_by(ports, diagnostics, provider)),
        })
        .collect();
    ProviderIndex { entries }
}

fn declared_by(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    provider: &dyn ServiceProvider,
) -> Result<Vec<Declared>, ProviderFailure> {
    let declared = provider.declared(&mut ports.invocation(diagnostics));
    if let Err(failure) = &declared {
        let line = format!(
            "warning: {} service provider — {failure}",
            provider.backend().name()
        );
        diagnostics::notice(diagnostics.err, &line);
    }
    declared
}

/// One check `winter doctor` takes from the providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedCheck {
    /// `service-<backend>`, or `services` for the check that is no backend's.
    pub source: &'static str,
    pub check: DoctorCheck,
}

/// The providers' checks for `winter doctor`, in provider order; reads only.
///
/// A configuration left under the old directory name alone is that backend's one failed check. An active provider
/// gives a failed check where its `declared` fails, then its own checks. With no active provider, one warning
/// follows whatever the backends gave. Nothing is written to `diagnostics` here; a provider may write to it.
pub fn doctor_checks(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
) -> Vec<SourcedCheck> {
    let mut checks = Vec::new();
    let mut any_active = false;
    for backend in Backend::ALL {
        let source = source_name(backend);
        let current = match configuration(ports, backend) {
            Configuration::Current(current) => current,
            Configuration::Removed { old, new } => {
                let check = removed_layout_check(&old, &new);
                checks.push(SourcedCheck { source, check });
                continue;
            }
            Configuration::Absent => continue,
        };
        let Some(provider) = implementation(ports, backend) else {
            continue;
        };
        any_active = true;
        if let Err(failure) = provider.declared(&mut ports.invocation(diagnostics)) {
            let check = DoctorCheck {
                name: "configuration",
                status: CheckStatus::Fail,
                message: Some(failure.message),
                remediation: Some(format!("correct {}", current.display())),
            };
            checks.push(SourcedCheck { source, check });
        }
        let own = provider.doctor(&mut ports.invocation(diagnostics));
        checks.extend(own.into_iter().map(|check| SourcedCheck { source, check }));
    }
    if !any_active {
        checks.push(SourcedCheck {
            source: "services",
            check: no_provider_check(&ports.workspace.root),
        });
    }
    checks
}

/// The provider of `backend` as a source of what the user reads: `service-<backend>`.
pub(crate) fn source_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Docker => "service-docker",
        Backend::ProcessCompose => "service-process-compose",
        Backend::Tmux => "service-tmux",
    }
}

fn removed_layout_check(old: &Path, new: &Path) -> DoctorCheck {
    let directory = |file: &Path| file.parent().unwrap_or(file).display().to_string();
    DoctorCheck {
        name: "configuration layout",
        status: CheckStatus::Fail,
        message: Some(format!(
            "{} is in a layout that is no longer read; the configuration is read from {}",
            old.display(),
            new.display()
        )),
        remediation: Some(format!(
            "move the directory {} to {}",
            directory(old),
            directory(new)
        )),
    }
}

fn no_provider_check(root: &Path) -> DoctorCheck {
    let paths = Backend::ALL.map(|backend| {
        let [current, _] = provider_configs(root, backend.name());
        current.display().to_string()
    });
    DoctorCheck {
        name: "providers",
        status: CheckStatus::Warn,
        message: Some("no service provider is active".to_owned()),
        remediation: Some(format!(
            "to activate a provider, create its configuration: {}",
            paths.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::host::MemoryHost;
    use super::testing::{Context, Recorded, RecordingProvider, Script};
    use super::*;
    use crate::config_load;
    use crate::config_model::Workspace;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Finished, RunPrograms};

    use Backend::{Docker, ProcessCompose, Tmux};

    const DOCKER: &str = "/ws/.winter/config/service-docker/config.toml";
    const PROCESS_COMPOSE: &str = "/ws/.winter/config/service-process-compose/config.toml";
    const TMUX: &str = "/ws/.winter/config/service-tmux/config.toml";
    const OLD_DOCKER: &str = "/ws/.winter/config/winter-service-docker/config.toml";
    const OLD_TMUX: &str = "/ws/.winter/config/winter-service-tmux/config.toml";

    /// Neither value is the default, so a call built without the workspace's own is seen.
    const WORKSPACE: &[u8] = b"service_prefix = \"acme\"\nports_per_env = 7\n";

    struct NoPrograms;
    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> std::io::Result<Finished> {
            panic!("the activation and the index start no program")
        }
    }

    /// The ports of one command over an in-memory workspace and recording providers.
    struct Fixture {
        files: MemoryFiles,
        workspace: Workspace,
        providers: Vec<Box<dyn ServiceProvider>>,
        scripts: Vec<(Backend, Arc<Mutex<Script>>)>,
        snapshot: ProcessEnv,
        host: MemoryHost,
        interrupts: Interrupts,
    }

    impl Fixture {
        /// A workspace holding the empty files `configured`, with a provider of each of `providers`.
        fn new(configured: &[&str], providers: Vec<(Backend, Script)>) -> Self {
            let files = configured.iter().fold(
                MemoryFiles::default().with("/ws/.winter/config.toml", WORKSPACE),
                |files, path| files.with(path, b""),
            );
            let workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
            let mut scripts = Vec::new();
            let providers = providers
                .into_iter()
                .map(|(backend, script)| {
                    let provider = RecordingProvider::new(backend, script);
                    scripts.push((backend, Arc::clone(&provider.script)));
                    Box::new(provider) as Box<dyn ServiceProvider>
                })
                .collect();
            Self {
                files,
                workspace,
                providers,
                scripts,
                snapshot: ProcessEnv::from_vars([("KEY".into(), "value".into())]),
                host: MemoryHost::default(),
                interrupts: Interrupts::new(),
            }
        }

        /// A fixture with an unscripted provider of every backend.
        fn every_backend(configured: &[&str]) -> Self {
            Self::new(
                configured,
                Backend::ALL.map(|b| (b, Script::default())).into(),
            )
        }

        fn ports(&self) -> DispatchPorts<'_> {
            DispatchPorts {
                providers: &self.providers,
                workspace: &self.workspace,
                snapshot: &self.snapshot,
                files: &self.files,
                host: &self.host,
                programs: &NoPrograms,
                interrupts: &self.interrupts,
            }
        }

        fn calls(&self, backend: Backend) -> Vec<Recorded> {
            let (_, script) = self
                .scripts
                .iter()
                .find(|(held, _)| *held == backend)
                .expect("a provider of the backend");
            script.lock().unwrap().calls.clone()
        }

        fn declared_calls(&self, backend: Backend) -> Vec<Recorded> {
            let mut calls = self.calls(backend);
            calls.retain(|call| matches!(call, Recorded::Declared(_)));
            calls
        }

        fn assert_no_call(&self) {
            for (backend, _) in &self.scripts {
                assert_eq!(self.calls(*backend), [], "{backend:?}");
            }
        }

        fn active_backends(&self) -> Result<Vec<Backend>, DispatchError> {
            Ok(active(&self.ports())?
                .into_iter()
                .map(ServiceProvider::backend)
                .collect())
        }

        /// The doctor checks, and what taking them wrote to stderr.
        fn doctor(&self) -> (Vec<SourcedCheck>, String) {
            let mut err = Vec::new();
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            let checks = doctor_checks(&self.ports(), &mut diagnostics);
            (checks, String::from_utf8(err).expect("UTF-8"))
        }

        /// The methods called on the provider of `backend`, its identification apart.
        fn actions(&self, backend: Backend) -> Vec<Recorded> {
            let mut calls = self.calls(backend);
            calls.retain(|call| *call != Recorded::Backend);
            calls
        }

        /// The index of the active providers, and what building it wrote to stderr.
        fn index(&self, read: ReadDeclared) -> (Vec<(Backend, Entry)>, String) {
            let ports = self.ports();
            let providers = active(&ports).expect("no removed layout");
            let mut err = Vec::new();
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            let entries = declared_index(&ports, &mut diagnostics, &providers, read)
                .entries
                .into_iter()
                .map(|entry| (entry.provider.backend(), entry.declared))
                .collect();
            (entries, String::from_utf8(err).expect("UTF-8"))
        }
    }

    #[test]
    fn builtin_answers_docker_process_compose_and_then_tmux_on_each_call() {
        for _ in 0..2 {
            let backends: Vec<_> = builtin()
                .iter()
                .map(|provider| provider.backend())
                .collect();
            assert_eq!(
                backends,
                [Backend::Docker, Backend::ProcessCompose, Backend::Tmux]
            );
        }
    }

    #[test]
    fn builtin_providers_are_active_where_their_configuration_is_and_not_otherwise() {
        let activation = |configured: &[&str]| {
            let mut fixture = Fixture::new(configured, vec![]);
            fixture.providers = builtin();
            fixture.active_backends()
        };

        assert_active(activation(&[TMUX]), &[Tmux]);
        assert_active(activation(&[PROCESS_COMPOSE]), &[ProcessCompose]);
        assert_active(activation(&[DOCKER, TMUX]), &[Docker, Tmux]);
        assert_active(
            activation(&[TMUX, PROCESS_COMPOSE, DOCKER]),
            &[Docker, ProcessCompose, Tmux],
        );
        assert_active(activation(&[DOCKER]), &[Docker]);
        assert_active(activation(&[]), &[]);
    }

    type Entry = Option<Result<Vec<Declared>, ProviderFailure>>;

    fn assert_removed(
        answer: Result<Vec<Backend>, DispatchError>,
        backend: Backend,
        old: &str,
        new: &str,
    ) {
        assert!(
            matches!(
                &answer,
                Err(DispatchError::RemovedLayout { backend: refused, old: from, new: to })
                    if *refused == backend && from == Path::new(old) && to == Path::new(new)
            ),
            "{answer:?}"
        );
    }

    fn assert_active(answer: Result<Vec<Backend>, DispatchError>, expected: &[Backend]) {
        assert_eq!(answer.expect("no removed layout"), expected);
    }

    fn services(name: &str) -> Vec<Declared> {
        vec![Declared {
            name: name.to_owned(),
            scope: provider::DeclaredScope::Env,
        }]
    }

    fn declaring(answer: Result<Vec<Declared>, ProviderFailure>) -> Script {
        Script {
            declared: [answer].into(),
            ..Script::default()
        }
    }

    fn declared_call() -> Recorded {
        Recorded::Declared(Context {
            root: "/ws".into(),
            service_prefix: "acme".into(),
            ports_per_env: 7,
            snapshot: [("KEY".into(), "value".into())].into(),
        })
    }

    #[test]
    fn no_configuration_activates_no_provider() {
        assert_active(Fixture::every_backend(&[]).active_backends(), &[]);
    }

    #[test]
    fn a_configuration_activates_its_provider_alone() {
        assert_active(Fixture::every_backend(&[TMUX]).active_backends(), &[Tmux]);
    }

    #[test]
    fn active_providers_are_in_provider_order_however_files_and_providers_are_listed() {
        let configured = [TMUX, DOCKER, PROCESS_COMPOSE];
        let expected = [Docker, ProcessCompose, Tmux];

        assert_active(
            Fixture::every_backend(&configured).active_backends(),
            &expected,
        );
        let reversed = Fixture::new(
            &configured,
            [Tmux, ProcessCompose, Docker]
                .map(|b| (b, Script::default()))
                .into(),
        );
        assert_active(reversed.active_backends(), &expected);
    }

    #[test]
    fn an_old_layout_is_refused_with_both_paths_and_no_provider_call() {
        let fixture = Fixture::every_backend(&[OLD_DOCKER]);

        assert_removed(fixture.active_backends(), Docker, OLD_DOCKER, DOCKER);
        fixture.assert_no_call();
    }

    #[test]
    fn an_old_layout_of_a_later_backend_is_refused_before_any_provider_call() {
        let fixture = Fixture::every_backend(&[DOCKER, OLD_TMUX]);

        assert_removed(fixture.active_backends(), Tmux, OLD_TMUX, TMUX);
        fixture.assert_no_call();
    }

    #[test]
    fn an_old_layout_beside_the_current_one_is_ignored() {
        assert_active(
            Fixture::every_backend(&[OLD_DOCKER, DOCKER]).active_backends(),
            &[Docker],
        );
    }

    #[test]
    fn a_local_configuration_alone_activates_nothing() {
        let local = "/ws/.winter/config/service-tmux/config.local.toml";

        assert_active(Fixture::every_backend(&[local]).active_backends(), &[]);
    }

    #[test]
    fn a_backend_with_no_implementation_is_not_active_and_its_old_layout_is_still_refused() {
        let without_docker = |configured: &[&str]| {
            Fixture::new(configured, vec![(Tmux, Script::default())]).active_backends()
        };

        assert_active(without_docker(&[DOCKER]), &[]);
        assert_removed(without_docker(&[OLD_DOCKER]), Docker, OLD_DOCKER, DOCKER);
    }

    #[test]
    fn one_active_provider_is_not_read_when_several_are_asked_for() {
        let fixture = Fixture::every_backend(&[TMUX]);

        assert_eq!(
            fixture.index(ReadDeclared::WhenSeveral),
            (vec![(Tmux, None)], String::new())
        );
        assert_eq!(fixture.declared_calls(Tmux), []);
    }

    #[test]
    fn one_active_provider_is_read_once_when_always_asked_for() {
        let fixture = Fixture::new(&[TMUX], vec![(Tmux, declaring(Ok(services("api"))))]);

        assert_eq!(
            fixture.index(ReadDeclared::Always),
            (vec![(Tmux, Some(Ok(services("api"))))], String::new())
        );
        assert_eq!(fixture.declared_calls(Tmux), [declared_call()]);
    }

    #[test]
    fn several_active_providers_are_each_read_once_in_provider_order() {
        let fixture = Fixture::new(
            &[DOCKER, TMUX],
            vec![
                (Tmux, declaring(Ok(services("api")))),
                (Docker, declaring(Ok(services("db")))),
            ],
        );

        assert_eq!(
            fixture.index(ReadDeclared::WhenSeveral),
            (
                vec![
                    (Docker, Some(Ok(services("db")))),
                    (Tmux, Some(Ok(services("api")))),
                ],
                String::new()
            )
        );
        for backend in [Docker, Tmux] {
            assert_eq!(fixture.declared_calls(backend), [declared_call()]);
        }
    }

    #[test]
    fn a_failed_declared_is_kept_and_warned_about_once() {
        let failure = ProviderFailure {
            kind: crate::services::provider::ProviderFailureKind::Other,
            exit: 1,
            message: "config.toml: no such key".to_owned(),
        };
        let fixture = Fixture::new(
            &[DOCKER, TMUX],
            vec![
                (Docker, declaring(Ok(services("db")))),
                (Tmux, declaring(Err(failure.clone()))),
            ],
        );

        assert_eq!(
            fixture.index(ReadDeclared::WhenSeveral),
            (
                vec![
                    (Docker, Some(Ok(services("db")))),
                    (Tmux, Some(Err(failure))),
                ],
                "warning: tmux service provider — config.toml: no such key\n".to_owned()
            )
        );
    }

    fn check(name: &'static str, status: CheckStatus) -> DoctorCheck {
        DoctorCheck {
            name,
            status,
            message: Some(format!("{name} message")),
            remediation: None,
        }
    }

    fn sourced(source: &'static str, check: DoctorCheck) -> SourcedCheck {
        SourcedCheck { source, check }
    }

    /// A provider whose `declared` answers `declared` and whose `doctor` answers `checks`.
    fn examined(
        declared: Result<Vec<Declared>, ProviderFailure>,
        checks: Vec<DoctorCheck>,
    ) -> Script {
        Script {
            declared: [declared].into(),
            doctor: [checks].into(),
            ..Script::default()
        }
    }

    fn doctor_call() -> Recorded {
        let Recorded::Declared(context) = declared_call() else {
            unreachable!("declared_call is a declared call");
        };
        Recorded::Doctor(context)
    }

    fn two_checks() -> Vec<DoctorCheck> {
        vec![
            check("tmux version", CheckStatus::Pass),
            check("session", CheckStatus::Warn),
        ]
    }

    fn tmux_checks() -> [SourcedCheck; 2] {
        [
            sourced("service-tmux", check("tmux version", CheckStatus::Pass)),
            sourced("service-tmux", check("session", CheckStatus::Warn)),
        ]
    }

    fn no_provider() -> SourcedCheck {
        sourced(
            "services",
            DoctorCheck {
                name: "providers",
                status: CheckStatus::Warn,
                message: Some("no service provider is active".to_owned()),
                remediation: Some(format!(
                    "to activate a provider, create its configuration: {DOCKER}, {PROCESS_COMPOSE}, {TMUX}"
                )),
            },
        )
    }

    fn docker_layout() -> SourcedCheck {
        sourced(
            "service-docker",
            DoctorCheck {
                name: "configuration layout",
                status: CheckStatus::Fail,
                message: Some(format!(
                    "{OLD_DOCKER} is in a layout that is no longer read; the configuration is read from {DOCKER}"
                )),
                remediation: Some(
                    "move the directory /ws/.winter/config/winter-service-docker to \
                     /ws/.winter/config/service-docker"
                        .to_owned(),
                ),
            },
        )
    }

    #[test]
    fn doctor_with_no_configuration_warns_once_and_calls_no_provider() {
        let fixture = Fixture::every_backend(&[]);

        assert_eq!(fixture.doctor(), (vec![no_provider()], String::new()));
        fixture.assert_no_call();
    }

    #[test]
    fn doctor_answers_an_active_providers_checks_under_its_source() {
        let fixture = Fixture::new(
            &[TMUX],
            vec![(Tmux, examined(Ok(services("api")), two_checks()))],
        );

        assert_eq!(fixture.doctor(), (tmux_checks().into(), String::new()));
        assert_eq!(fixture.actions(Tmux), [declared_call(), doctor_call()]);
    }

    #[test]
    fn doctor_answers_a_failed_declared_before_the_providers_checks_and_writes_nothing() {
        let failure = ProviderFailure {
            kind: crate::services::provider::ProviderFailureKind::Other,
            exit: 1,
            message: "config.toml: no such key".to_owned(),
        };
        let fixture = Fixture::new(&[TMUX], vec![(Tmux, examined(Err(failure), two_checks()))]);
        let configuration = sourced(
            "service-tmux",
            DoctorCheck {
                name: "configuration",
                status: CheckStatus::Fail,
                message: Some("config.toml: no such key".to_owned()),
                remediation: Some(format!("correct {TMUX}")),
            },
        );
        let [version, session] = tmux_checks();

        assert_eq!(
            fixture.doctor(),
            (vec![configuration, version, session], String::new())
        );
    }

    #[test]
    fn doctor_goes_on_past_an_old_layout_and_calls_nothing_on_its_provider() {
        let fixture = Fixture::new(
            &[OLD_DOCKER, TMUX],
            vec![
                (Docker, Script::default()),
                (Tmux, examined(Ok(services("api")), two_checks())),
            ],
        );
        let [version, session] = tmux_checks();

        assert_eq!(
            fixture.doctor(),
            (vec![docker_layout(), version, session], String::new())
        );
        assert_eq!(fixture.actions(Docker), []);
    }

    #[test]
    fn doctor_ignores_an_old_layout_beside_the_current_one() {
        let fixture = Fixture::new(
            &[OLD_TMUX, TMUX],
            vec![(Tmux, examined(Ok(services("api")), two_checks()))],
        );

        assert_eq!(fixture.doctor(), (tmux_checks().into(), String::new()));
    }

    #[test]
    fn doctor_warns_of_no_active_provider_after_an_old_layout() {
        let fixture = Fixture::every_backend(&[OLD_DOCKER]);

        assert_eq!(
            fixture.doctor(),
            (vec![docker_layout(), no_provider()], String::new())
        );
        fixture.assert_no_call();
    }

    #[test]
    fn doctor_does_not_count_a_backend_with_no_implementation_as_active() {
        let fixture = Fixture::new(&[DOCKER], vec![(Tmux, Script::default())]);

        assert_eq!(fixture.doctor(), (vec![no_provider()], String::new()));
        assert_eq!(fixture.actions(Tmux), []);
    }

    #[test]
    fn doctor_asks_every_active_provider_in_provider_order_and_acts_on_none() {
        let answering = |name| examined(Ok(services("api")), vec![check(name, CheckStatus::Pass)]);
        let fixture = Fixture::new(
            &[TMUX, PROCESS_COMPOSE, DOCKER],
            vec![
                (Tmux, answering("t")),
                (ProcessCompose, answering("p")),
                (Docker, answering("d")),
            ],
        );

        assert_eq!(
            fixture.doctor().0,
            [
                ("service-docker", "d"),
                ("service-process-compose", "p"),
                ("service-tmux", "t"),
            ]
            .map(|(source, name)| sourced(source, check(name, CheckStatus::Pass)))
        );
        for backend in Backend::ALL {
            // Neither up, down, status, restart, nor logs is among them.
            assert_eq!(fixture.actions(backend), [declared_call(), doctor_call()]);
        }
    }

    fn declared(name: &str, scope: provider::DeclaredScope) -> Declared {
        Declared {
            name: name.to_owned(),
            scope,
        }
    }

    fn env_services(names: &[&str]) -> Vec<Declared> {
        names
            .iter()
            .map(|name| declared(name, provider::DeclaredScope::Env))
            .collect()
    }

    /// A fixture of docker and tmux, both active, declaring `docker` and `tmux`.
    fn declaring_pair(docker: Vec<Declared>, tmux: Vec<Declared>) -> Fixture {
        Fixture::new(
            &[DOCKER, TMUX],
            vec![(Docker, declaring(Ok(docker))), (Tmux, declaring(Ok(tmux)))],
        )
    }

    /// What `collision` answers over the index of `fixture`, once `change` has had it.
    fn collided(
        fixture: &Fixture,
        change: impl FnOnce(&mut ProviderIndex<'_>),
    ) -> Option<(String, Backend, Backend)> {
        let ports = fixture.ports();
        let providers = active(&ports).expect("no removed layout");
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut index = declared_index(
            &ports,
            &mut diagnostics,
            &providers,
            ReadDeclared::WhenSeveral,
        );
        change(&mut index);
        index.collision().map(|error| match error {
            DispatchError::Collision {
                service,
                first,
                second,
            } => (service, first, second),
            other => panic!("not a collision: {other:?}"),
        })
    }

    #[test]
    fn a_collision_names_the_first_shared_name_in_provider_then_declaration_order() {
        let shared = |name: &str| Some((name.to_owned(), Docker, Tmux));
        let later = declaring_pair(
            env_services(&["a", "b", "c"]),
            env_services(&["d", "c", "b"]),
        );
        let across_scopes = declaring_pair(
            vec![declared("a", provider::DeclaredScope::Workspace)],
            env_services(&["a"]),
        );

        assert_eq!(collided(&later, |_| {}), shared("c"));
        assert_eq!(collided(&across_scopes, |_| {}), shared("a"));
    }

    #[test]
    fn distinct_names_and_a_name_one_provider_repeats_are_no_collision() {
        let fixture = declaring_pair(
            vec![
                declared("a", provider::DeclaredScope::Env),
                declared("a", provider::DeclaredScope::Workspace),
            ],
            env_services(&["b"]),
        );

        assert_eq!(collided(&fixture, |_| {}), None);
    }

    #[test]
    fn an_unread_entry_is_no_collision() {
        let fixture = declaring_pair(env_services(&["api"]), env_services(&["api"]));

        assert_eq!(
            collided(&fixture, |index| index.entries[1].declared = None),
            None
        );
    }

    #[test]
    fn configured_is_true_exactly_where_configuration_is_current() {
        let files = MemoryFiles::default().with(DOCKER, b"").with(OLD_TMUX, b"");
        let root = Path::new("/ws");

        assert!(configured(&files, root, Docker));
        assert!(!configured(&files, root, Tmux), "removed layout");
        assert!(!configured(&files, root, ProcessCompose), "absent");
        for backend in Backend::ALL {
            assert_eq!(
                configured(&files, root, backend),
                matches!(
                    configuration_of(&files, root, backend),
                    Configuration::Current(_)
                )
            );
        }
    }
}
