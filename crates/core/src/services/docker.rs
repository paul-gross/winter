//! The built-in docker provider: its configuration and the services it declares.
//!
//! `<root>/.winter/config/service-docker/config.toml` is the only file read, once per [`Docker`] value; the compose
//! files it names are left to `docker compose`.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use toml::{Table, Value};

use super::provider::{
    Backend, Declared, DeclaredScope, DoctorCheck, Invocation, LogOptions, LogSink,
    ProviderFailure, ServiceProvider, StatusDocument, Target,
};
use crate::config_model::is_empty_form;
use crate::diagnostics;
use crate::scope_env::LaunchEnvironment;
use crate::workspace_files::provider_configs;

/// The docker provider of one command; the first action on a value loads its configuration, and every later
/// one, on any thread, reuses that result.
#[derive(Default)]
pub struct Docker {
    config: OnceLock<Result<DockerConfig, ConfigFault>>,
}

/// The loaded `config.toml`.
///
/// A compose file path is absolute and lexically clean: a relative one is joined to the configuration
/// directory, and no link is resolved.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DockerConfig {
    pub environment_compose_file: Option<PathBuf>,
    pub workspace_compose_file: Option<PathBuf>,
    /// The services of scope `project`, in declaration order.
    pub env_services: Vec<String>,
    /// The services of scope `workspace`, in declaration order.
    pub workspace_services: Vec<String>,
}

/// Why `config.toml` cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ConfigFault {
    #[error("cannot be read: {cause}")]
    Read { cause: String },
    #[error("is not valid TOML: {cause}")]
    Toml { cause: String },
    #[error(
        "`compose_file` is no longer read; name the compose files with `environment_compose_file` and \
         `workspace_compose_file`"
    )]
    LegacyComposeFile,
    #[error("`{key}` must be a string")]
    NotString { key: &'static str },
    #[error(
        "`environment_compose_file` and `workspace_compose_file` both name {}; each scope needs its own file",
        path.display()
    )]
    SameComposeFile { path: PathBuf },
    #[error("`service` must be an array of tables, written as `[[service]]`")]
    ServiceNotTableList,
    /// `index` counts from 0.
    #[error("`[[service]]` entry {} needs a `name` that is a non-empty string", index + 1)]
    MissingName { index: usize },
    #[error("service {name:?}: `scope` must be \"project\" or \"workspace\"")]
    InvalidScope { name: String },
    #[error("service {name:?} is declared more than once")]
    DuplicateName { name: String },
    #[error(
        "service {name:?}: in uppercase, the name of a service of scope \"project\" may hold only `A-Z`, \
         `0-9`, and `_`"
    )]
    PortName { name: String },
    #[error("services {first:?} and {second:?} have the same name in uppercase")]
    PortNameCollision { first: String, second: String },
    /// `position` counts from 0 among the services of scope `project`.
    #[error(
        "service {name:?} is at position {position} of the services of scope \"project\", counted from 0, \
         past the port band of `ports_per_env = {ports_per_env}`"
    )]
    BandCapacity {
        name: String,
        position: usize,
        ports_per_env: i64,
    },
}

const ENVIRONMENT_COMPOSE_FILE: &str = "environment_compose_file";
const WORKSPACE_COMPOSE_FILE: &str = "workspace_compose_file";
const LEGACY_COMPOSE_FILE: &str = "compose_file";

/// The keys `config.toml` defines at its top level.
const KEYS: [&str; 4] = [
    "project_prefix",
    ENVIRONMENT_COMPOSE_FILE,
    WORKSPACE_COMPOSE_FILE,
    "service",
];

/// The keys a `[[service]]` table defines.
const SERVICE_KEYS: [&str; 2] = ["name", "scope"];

fn config_path(root: &Path) -> PathBuf {
    let [current, _] = provider_configs(root, Backend::Docker.name());
    current
}

/// Reads and checks `config.toml`, warning of each key it does not define once every check has passed.
fn load(call: &mut Invocation<'_, '_>) -> Result<DockerConfig, ConfigFault> {
    let path = config_path(call.root);
    let bytes = match call.files.read(&path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            let cause = std::io::Error::from(std::io::ErrorKind::NotFound).to_string();
            return Err(ConfigFault::Read { cause });
        }
        Err(error) => {
            let cause = error.to_string();
            return Err(ConfigFault::Read { cause });
        }
    };
    let table: Table = toml::from_slice(&bytes).map_err(|error| ConfigFault::Toml {
        cause: error.to_string(),
    })?;
    if table.contains_key(LEGACY_COMPOSE_FILE) {
        return Err(ConfigFault::LegacyComposeFile);
    }

    let directory = path.parent().unwrap_or(&path);
    let mut config = DockerConfig {
        environment_compose_file: compose_file(&table, ENVIRONMENT_COMPOSE_FILE, directory)?,
        workspace_compose_file: compose_file(&table, WORKSPACE_COMPOSE_FILE, directory)?,
        env_services: Vec::new(),
        workspace_services: Vec::new(),
    };
    if let Some(file) = &config.environment_compose_file
        && config.workspace_compose_file.as_ref() == Some(file)
    {
        return Err(ConfigFault::SameComposeFile { path: file.clone() });
    }

    let services = service_tables(&table)?;
    let mut names = BTreeSet::new();
    for (index, service) in services.iter().enumerate() {
        let name = match service.get("name") {
            Some(Value::String(name)) if !name.is_empty() => name,
            _ => return Err(ConfigFault::MissingName { index }),
        };
        let declared = match service.get("scope") {
            None => &mut config.env_services,
            Some(Value::String(scope)) if scope == "project" => &mut config.env_services,
            Some(Value::String(scope)) if scope == "workspace" => &mut config.workspace_services,
            Some(_) => return Err(ConfigFault::InvalidScope { name: name.clone() }),
        };
        if !names.insert(name) {
            return Err(ConfigFault::DuplicateName { name: name.clone() });
        }
        declared.push(name.clone());
    }
    check_ports(&config.env_services, call.ports_per_env)?;

    let top = table.keys().filter(|key| !KEYS.contains(&key.as_str()));
    let nested = services.iter().flat_map(|service| {
        service
            .keys()
            .filter(|key| !SERVICE_KEYS.contains(&key.as_str()))
    });
    let unknown = top
        .map(|key| (key, ""))
        .chain(nested.map(|key| (key, " in `[[service]]`")));
    for (key, place) in unknown {
        let line = format!(
            "warning: {}: unknown key {key:?}{place} is ignored",
            path.display()
        );
        diagnostics::notice(call.diagnostics.err, &line);
    }
    Ok(config)
}

/// The compose file `key` names, or `None` when it is absent or an empty form.
fn compose_file(
    table: &Table,
    key: &'static str,
    directory: &Path,
) -> Result<Option<PathBuf>, ConfigFault> {
    match table.get(key) {
        None => Ok(None),
        Some(value) if is_empty_form(value) => Ok(None),
        Some(Value::String(file)) => Ok(Some(clean(&directory.join(file)))),
        Some(_) => Err(ConfigFault::NotString { key }),
    }
}

/// `path` cleaned by its text alone, as Go's `filepath.Clean` does: `.` parts dropped, `x/..` collapsed, `..`
/// above the root dropped, and repeated and trailing `/` removed. No link is resolved.
fn clean(path: &Path) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match cleaned.components().next_back() {
                Some(Component::Normal(_)) => {
                    cleaned.pop();
                }
                Some(Component::RootDir) => {}
                _ => cleaned.push(part),
            },
            _ => cleaned.push(part),
        }
    }
    if cleaned.as_os_str().is_empty() {
        cleaned.push(".");
    }
    cleaned
}

/// The `[[service]]` tables, in declaration order.
fn service_tables(table: &Table) -> Result<Vec<&Table>, ConfigFault> {
    let services = match table.get("service") {
        None => return Ok(Vec::new()),
        Some(Value::Array(services)) => services,
        Some(_) => return Err(ConfigFault::ServiceNotTableList),
    };
    services
        .iter()
        .map(|service| service.as_table().ok_or(ConfigFault::ServiceNotTableList))
        .collect()
}

/// Refuses a feature service whose port could not be named or would fall outside the band of its scope.
fn check_ports(services: &[String], ports_per_env: i64) -> Result<(), ConfigFault> {
    let mut earlier: Vec<(String, &String)> = Vec::new();
    for (position, name) in services.iter().enumerate() {
        let upper = name.to_uppercase();
        let allowed = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
        if !upper.chars().all(allowed) {
            return Err(ConfigFault::PortName { name: name.clone() });
        }
        if let Some((_, first)) = earlier.iter().find(|(held, _)| *held == upper) {
            return Err(ConfigFault::PortNameCollision {
                first: (*first).clone(),
                second: name.clone(),
            });
        }
        if i64::try_from(position).map_or(true, |position| position >= ports_per_env) {
            return Err(ConfigFault::BandCapacity {
                name: name.clone(),
                position,
                ports_per_env,
            });
        }
        earlier.push((upper, name));
    }
    Ok(())
}

/// The failure every action answers for `fault`.
fn load_failure(root: &Path, fault: &ConfigFault) -> ProviderFailure {
    ProviderFailure {
        exit: 1,
        message: format!("{}: {fault}", config_path(root).display()),
    }
}

impl Docker {
    fn config(&self, call: &mut Invocation<'_, '_>) -> Result<&DockerConfig, ProviderFailure> {
        self.config
            .get_or_init(|| load(call))
            .as_ref()
            .map_err(|fault| load_failure(call.root, fault))
    }

    /// The ending of an action that is not built: the load failure if there is one, else a failure naming it.
    fn unbuilt<T>(
        &self,
        call: &mut Invocation<'_, '_>,
        action: &str,
    ) -> Result<T, ProviderFailure> {
        self.config(call)?;
        Err(ProviderFailure {
            exit: 1,
            message: format!("the docker provider does not support `{action}` yet"),
        })
    }
}

impl ServiceProvider for Docker {
    fn backend(&self) -> Backend {
        Backend::Docker
    }

    fn declared(&self, call: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure> {
        let config = self.config(call)?;
        let of = |names: &[String], scope: DeclaredScope| {
            let declare = move |name: &String| Declared {
                name: name.clone(),
                scope,
            };
            names.iter().map(declare).collect::<Vec<_>>()
        };
        let mut declared = of(&config.workspace_services, DeclaredScope::Workspace);
        declared.extend(of(&config.env_services, DeclaredScope::Env));
        Ok(declared)
    }

    fn up(
        &self,
        call: &mut Invocation<'_, '_>,
        _target: &Target,
        _env: &LaunchEnvironment,
        _budget: Duration,
    ) -> Result<(), ProviderFailure> {
        self.unbuilt(call, "up")
    }

    fn down(
        &self,
        call: &mut Invocation<'_, '_>,
        _target: &Target,
        _env: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        self.unbuilt(call, "down")
    }

    fn status(
        &self,
        call: &mut Invocation<'_, '_>,
        _target: &Target,
        _env: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        self.unbuilt(call, "status")
    }

    fn restart(
        &self,
        call: &mut Invocation<'_, '_>,
        _patterns: &[String],
    ) -> Result<(), ProviderFailure> {
        self.unbuilt(call, "restart")
    }

    fn logs(
        &self,
        call: &mut Invocation<'_, '_>,
        _patterns: &[String],
        _options: &LogOptions,
        _sink: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        self.unbuilt(call, "logs")
    }

    fn doctor(&self, _call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
        Vec::new()
    }

    fn env_state(&self, _root: &Path, _env: &str) -> Vec<PathBuf> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::{MemoryFiles, ReadFiles};
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::services::host::MemoryHost;
    use crate::services::provider::{Closed, LogRecord, Tail};

    const PATH: &str = "/ws/.winter/config/service-docker/config.toml";
    const DIRECTORY: &str = "/ws/.winter/config/service-docker";

    struct NoPrograms;
    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            panic!("no docker call is made")
        }
    }

    struct NoSink;
    impl LogSink for NoSink {
        fn record(&mut self, _: LogRecord) -> Result<(), Closed> {
            panic!("no record is written")
        }
    }

    /// Runs `act` with an invocation over `files`, and answers what it answered and what it wrote to stderr.
    fn invoke<T>(
        files: &dyn ReadFiles,
        ports_per_env: i64,
        act: impl FnOnce(&mut Invocation<'_, '_>) -> T,
    ) -> (T, String) {
        let snapshot = ProcessEnv::from_vars([]);
        let host = MemoryHost::default();
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let answer = act(&mut Invocation {
            root: Path::new("/ws"),
            service_prefix: "acme",
            ports_per_env,
            snapshot: &snapshot,
            files,
            host: &host,
            programs: &NoPrograms,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        });
        (answer, String::from_utf8(err).expect("UTF-8"))
    }

    fn files(config: &str) -> MemoryFiles {
        MemoryFiles::default().with(PATH, config.as_bytes())
    }

    fn load_files(files: &MemoryFiles) -> Result<DockerConfig, ConfigFault> {
        invoke(files, 20, load).0
    }

    fn loaded(config: &str) -> DockerConfig {
        load_files(&files(config)).expect("a configuration")
    }

    fn fault(config: &str) -> ConfigFault {
        let fault = load_files(&files(config)).expect_err("a fault");
        assert_names_the_file(&fault);
        fault
    }

    fn assert_names_the_file(fault: &ConfigFault) {
        let failure = load_failure(Path::new("/ws"), fault);
        assert_eq!(failure.exit, 1);
        assert_eq!(failure.message, format!("{PATH}: {fault}"));
    }

    fn services(entries: &[(&str, &str)]) -> String {
        entries
            .iter()
            .map(|(name, scope)| format!("[[service]]\nname = \"{name}\"\nscope = \"{scope}\"\n"))
            .collect()
    }

    fn target() -> Target {
        Target {
            scope: "alpha".to_owned(),
            service: None,
        }
    }

    fn environment() -> LaunchEnvironment {
        LaunchEnvironment {
            remove: Vec::new(),
            env: Vec::new(),
        }
    }

    /// The answer of each action but `declared`, in the order up, down, status, restart, logs.
    fn actions(docker: &Docker, call: &mut Invocation<'_, '_>) -> [Result<(), ProviderFailure>; 5] {
        let options = LogOptions {
            tail: Tail::All,
            since: None,
            until: None,
            follow: false,
            timestamps: false,
        };
        [
            docker.up(call, &target(), &environment(), Duration::ZERO),
            docker.down(call, &target(), &environment()),
            docker.status(call, &target(), &environment()).map(drop),
            docker.restart(call, &[]),
            docker.logs(call, &[], &options, &mut NoSink),
        ]
    }

    #[test]
    fn a_file_that_cannot_be_read_is_a_read_fault() {
        let files = MemoryFiles::default().failing(PATH, io::ErrorKind::PermissionDenied);
        let fault = load_files(&files).expect_err("a fault");
        assert!(matches!(fault, ConfigFault::Read { .. }), "{fault:?}");
        assert_names_the_file(&fault);

        let fault = load_files(&MemoryFiles::default()).expect_err("a fault");
        assert!(matches!(fault, ConfigFault::Read { .. }), "{fault:?}");
    }

    #[test]
    fn a_file_that_is_no_toml_is_a_toml_fault() {
        let fault = fault("service = [");
        assert!(matches!(fault, ConfigFault::Toml { .. }), "{fault:?}");
    }

    #[test]
    fn the_old_compose_file_key_is_refused_naming_its_replacements() {
        let fault = fault("compose_file = \"compose.yml\"\n");
        assert_eq!(fault, ConfigFault::LegacyComposeFile);
        let message = fault.to_string();
        assert!(message.contains(ENVIRONMENT_COMPOSE_FILE), "{message}");
        assert!(message.contains(WORKSPACE_COMPOSE_FILE), "{message}");
    }

    #[test]
    fn a_compose_file_that_is_no_string_is_refused() {
        for key in [ENVIRONMENT_COMPOSE_FILE, WORKSPACE_COMPOSE_FILE] {
            assert_eq!(
                fault(&format!("{key} = 7\n")),
                ConfigFault::NotString { key }
            );
        }
    }

    #[test]
    fn both_compose_files_resolving_to_one_path_are_refused() {
        let config = format!(
            "environment_compose_file = \"./a.yml\"\nworkspace_compose_file = \"{DIRECTORY}/b/../a.yml\"\n"
        );
        let path = PathBuf::from(format!("{DIRECTORY}/a.yml"));
        assert_eq!(fault(&config), ConfigFault::SameComposeFile { path });
    }

    #[test]
    fn a_service_that_is_no_table_list_is_refused() {
        for config in [
            "service = \"api\"\n",
            "service = [\"api\"]\n",
            "[service]\nname = \"api\"\n",
        ] {
            assert_eq!(fault(config), ConfigFault::ServiceNotTableList, "{config}");
        }
    }

    #[test]
    fn a_service_with_no_name_is_refused_at_its_index() {
        for second in ["", "name = \"\"\n", "name = 3\n"] {
            let config = format!("[[service]]\nname = \"api\"\n[[service]]\n{second}");
            assert_eq!(fault(&config), ConfigFault::MissingName { index: 1 });
        }
    }

    #[test]
    fn a_scope_that_is_neither_project_nor_workspace_is_refused() {
        for scope in ["\"env\"", "\"\"", "1"] {
            let config = format!("[[service]]\nname = \"api\"\nscope = {scope}\n");
            let name = "api".to_owned();
            assert_eq!(fault(&config), ConfigFault::InvalidScope { name });
        }
    }

    #[test]
    fn a_name_declared_in_both_scopes_is_refused() {
        let config = services(&[("api", "project"), ("api", "workspace")]);
        let name = "api".to_owned();
        assert_eq!(fault(&config), ConfigFault::DuplicateName { name });
    }

    #[test]
    fn a_feature_service_whose_uppercase_name_is_no_variable_name_is_refused() {
        let config = services(&[("api", "project"), ("my-db", "project")]);
        let name = "my-db".to_owned();
        assert_eq!(fault(&config), ConfigFault::PortName { name });
    }

    #[test]
    fn two_feature_services_with_one_uppercase_name_are_refused_naming_both() {
        let config = services(&[("api", "project"), ("API", "project")]);
        let fault = fault(&config);
        assert_eq!(
            fault,
            ConfigFault::PortNameCollision {
                first: "api".to_owned(),
                second: "API".to_owned(),
            }
        );
        let message = fault.to_string();
        assert!(message.contains("\"api\"") && message.contains("\"API\""));
    }

    #[test]
    fn a_feature_service_past_the_port_band_is_refused() {
        let config = services(&[
            ("db", "workspace"),
            ("a", "project"),
            ("b", "project"),
            ("c", "project"),
        ]);
        let fault = invoke(&files(&config), 2, load).0.expect_err("a fault");
        assert_eq!(
            fault,
            ConfigFault::BandCapacity {
                name: "c".to_owned(),
                position: 2,
                ports_per_env: 2,
            }
        );
        assert_names_the_file(&fault);
    }

    #[test]
    fn a_workspace_service_takes_any_name_and_no_port_position() {
        let config = services(&[
            ("my-db", "workspace"),
            ("MY-DB", "workspace"),
            ("a", "project"),
        ]);
        let config = invoke(&files(&config), 1, load).0.expect("a configuration");
        assert_eq!(config.workspace_services, ["my-db", "MY-DB"]);
        assert_eq!(config.env_services, ["a"]);
    }

    #[test]
    fn a_relative_compose_file_is_joined_to_the_configuration_directory_and_cleaned() {
        let config = loaded(
            "environment_compose_file = \"compose/../env.yml\"\nworkspace_compose_file = \"./a//b/\"\n",
        );
        assert_eq!(
            config.environment_compose_file.expect("a file").as_os_str(),
            format!("{DIRECTORY}/env.yml").as_str()
        );
        assert_eq!(
            config.workspace_compose_file.expect("a file").as_os_str(),
            format!("{DIRECTORY}/a/b").as_str()
        );
    }

    #[test]
    fn an_absolute_compose_file_is_kept_and_cleaned() {
        let config = loaded("environment_compose_file = \"//srv/./x/../compose.yml/\"\n");
        assert_eq!(
            config.environment_compose_file.expect("a file").as_os_str(),
            "/srv/compose.yml"
        );
    }

    #[test]
    fn cleaning_follows_the_text_of_a_path_alone() {
        for (path, cleaned) in [
            ("/..", "/"),
            ("/../../a", "/a"),
            ("a/..", "."),
            ("../../a/../b", "../../b"),
            ("./a/.", "a"),
        ] {
            assert_eq!(clean(Path::new(path)).as_os_str(), cleaned, "{path}");
        }
    }

    #[test]
    fn an_empty_form_is_an_absent_compose_file() {
        for value in ["false", "0", "0.0", "\"\"", "[]", "{}"] {
            let config = loaded(&format!(
                "environment_compose_file = {value}\nworkspace_compose_file = {value}\n"
            ));
            assert_eq!(config.environment_compose_file, None, "{value}");
            assert_eq!(config.workspace_compose_file, None, "{value}");
        }
    }

    #[test]
    fn the_project_prefix_is_a_known_key() {
        let (config, err) = invoke(&files("project_prefix = \"app\"\n"), 20, load);
        config.expect("a configuration");
        assert_eq!(err, "");
    }

    #[test]
    fn each_unknown_key_is_warned_of_and_ignored() {
        let config = "colour = \"red\"\n[[service]]\nname = \"api\"\nports = [80]\n";
        let (config, err) = invoke(&files(config), 20, load);
        assert_eq!(config.expect("a configuration").env_services, ["api"]);
        assert_eq!(
            err,
            format!(
                "warning: {PATH}: unknown key \"colour\" is ignored\n\
                 warning: {PATH}: unknown key \"ports\" in `[[service]]` is ignored\n"
            )
        );
    }

    #[test]
    fn declared_lists_workspace_services_then_env_services_each_in_declaration_order() {
        let config = services(&[
            ("web", "project"),
            ("db", "workspace"),
            ("api", "project"),
            ("cache", "workspace"),
        ]);
        let (declared, _) = invoke(&files(&config), 20, |call| Docker::default().declared(call));
        let declared: Vec<_> = declared
            .expect("declarations")
            .into_iter()
            .map(|service| (service.name, service.scope))
            .collect();
        let expected = [
            ("db", DeclaredScope::Workspace),
            ("cache", DeclaredScope::Workspace),
            ("web", DeclaredScope::Env),
            ("api", DeclaredScope::Env),
        ];
        assert_eq!(
            declared,
            expected.map(|(name, scope)| (name.to_owned(), scope))
        );
    }

    #[test]
    fn every_action_answers_the_load_failure_of_a_bad_configuration() {
        let docker = Docker::default();
        let ((declared, others), _) = invoke(&files("compose_file = 1\n"), 20, |call| {
            (docker.declared(call), actions(&docker, call))
        });
        let failure = load_failure(Path::new("/ws"), &ConfigFault::LegacyComposeFile);
        assert_eq!(declared, Err(failure.clone()));
        assert_eq!(others, [(); 5].map(|()| Err(failure.clone())));
    }

    #[test]
    fn an_action_that_is_not_built_fails_naming_itself_and_doctor_answers_no_check() {
        let docker = Docker::default();
        let ((answers, checks), _) = invoke(&files(""), 20, |call| {
            (actions(&docker, call), docker.doctor(call))
        });
        for (answer, action) in answers
            .into_iter()
            .zip(["up", "down", "status", "restart", "logs"])
        {
            let failure = answer.expect_err("a failure");
            assert_eq!(failure.exit, 1);
            assert!(
                failure.message.contains(&format!("`{action}`")),
                "{failure}"
            );
        }
        assert_eq!(checks, []);
        assert_eq!(
            docker.env_state(Path::new("/ws"), "alpha"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(docker.backend(), Backend::Docker);
    }

    /// Files that count their reads.
    struct Counted {
        files: MemoryFiles,
        reads: AtomicUsize,
    }

    impl ReadFiles for Counted {
        fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.files.read(path)
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.is_file(path)
        }

        fn exists(&self, path: &Path) -> bool {
            self.files.exists(path)
        }

        fn missing(&self, path: &Path) -> bool {
            self.files.missing(path)
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.files.is_dir(path)
        }

        fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
            self.files.entries(path)
        }

        fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
            self.files.read_link(path)
        }
    }

    #[test]
    fn one_value_reads_the_file_once_across_threads_and_a_fresh_value_reads_it_again() {
        let counted = Counted {
            files: files(""),
            reads: AtomicUsize::new(0),
        };
        let docker = Docker::default();
        let status = |docker: &Docker| {
            invoke(&counted, 20, |call| {
                docker.status(call, &target(), &environment())
            })
        };

        std::thread::scope(|scope| {
            scope.spawn(|| status(&docker));
            scope.spawn(|| status(&docker));
        });
        assert_eq!(counted.reads.load(Ordering::SeqCst), 1);

        let (answer, _) = status(&Docker::default());
        assert!(answer.is_err());
        assert_eq!(counted.reads.load(Ordering::SeqCst), 2);
    }
}
