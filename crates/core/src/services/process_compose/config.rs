//! The process-compose project file of one scope: every declared service as a supervisor process. Pure: it
//! reads no file, starts no process, and runs no lookup.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::declarations::{PcService, Restart};
use super::instance::PcScope;
use crate::scope_env::quote;
use crate::services::declarations::{Health, HealthKind, Part, Startup, parts};

/// What one render of a scope's project file is made from.
pub(crate) struct RenderInput<'a> {
    pub scope: &'a PcScope,
    /// The scope's services, in declaration order.
    pub services: &'a [PcService],
    /// The names rendered without `disabled`.
    pub enabled: &'a BTreeSet<String>,
    /// The environment the daemon is launched with, from which probe targets take their `${NAME}` values.
    pub environment: &'a [(OsString, OsString)],
    /// The `up` call's budget, which bounds how long a probe may keep failing.
    pub budget: Duration,
}

/// Why a project file could not be rendered.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RenderError {
    #[error(
        "service '{service}': its health target references ${{{variable}}}, which the environment does not set"
    )]
    UnsetProbeVariable { service: String, variable: String },
    #[error(
        "service '{service}': health target '{target}' has a port that is not a number in 0..=65535"
    )]
    ProbeUrl { service: String, target: String },
}

/// The project file of `input.scope`: one process per service, enabled or not.
pub(crate) fn render(input: &RenderInput<'_>) -> Result<Value, RenderError> {
    let mut processes = Map::new();
    for service in input.services {
        processes.insert(service.name.clone(), process(input, service)?);
    }
    Ok(json!({
        "version": "0.5",
        "disable_env_expansion": true,
        "processes": processes,
    }))
}

fn process(input: &RenderInput<'_>, service: &PcService) -> Result<Value, RenderError> {
    let mut object = Map::new();
    object.insert(
        "command".to_owned(),
        launch_line(&input.scope.name, service).into(),
    );
    object.insert(
        "working_dir".to_owned(),
        text(&working_dir(&input.scope.root, service.cwd.as_deref())),
    );
    object.insert(
        "log_location".to_owned(),
        text(&input.scope.log_path(&service.name)),
    );
    object.insert(
        "log_configuration".to_owned(),
        json!({"flush_each_line": true, "add_timestamp": true}),
    );
    if !input.enabled.contains(&service.name) {
        object.insert("disabled".to_owned(), true.into());
    }
    if let Some(availability) = availability(service.restart.as_ref(), service.startup.as_ref()) {
        object.insert("availability".to_owned(), availability);
    }
    if let Some(health) = &service.health {
        object.insert(
            "readiness_probe".to_owned(),
            probe(&service.name, health, input.environment, input.budget)?,
        );
    }
    if !service.depends_on.is_empty() {
        let mut depends_on = Map::new();
        for dependency in &service.depends_on {
            let probed = input
                .services
                .iter()
                .any(|other| other.name == *dependency && other.health.is_some());
            let condition = if probed {
                "process_healthy"
            } else {
                "process_started"
            };
            depends_on.insert(dependency.clone(), json!({ "condition": condition }));
        }
        object.insert("depends_on".to_owned(), depends_on.into());
    }
    Ok(object.into())
}

fn text(path: &Path) -> Value {
    path.to_string_lossy().into_owned().into()
}

/// The shell line a process runs: the scope's values looked up afresh, the service's own variables exported
/// with `$` left live, then its command. It holds no resolved value.
fn launch_line(scope: &str, service: &PcService) -> String {
    let mut parts = vec![
        format!(
            "__winter_env=\"$(winter env {} --resolve)\" || exit 1",
            quote(scope)
        ),
        "eval \"$__winter_env\"".to_owned(),
    ];
    for (key, value) in &service.env {
        parts.push(format!("export {}=\"{}\"", quote(key), escape(value)));
    }
    parts.push(service.cmd.clone());
    parts.join("; ")
}

/// `value` for the inside of a double-quoted shell word, with `$` left live.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | '"' | '`') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// The scope root, or the lexical normal form of `cwd` below it.
fn working_dir(root: &Path, cwd: Option<&str>) -> PathBuf {
    let mut parts: Vec<&str> = Vec::new();
    for part in cwd.unwrap_or_default().split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts
        .iter()
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// The restart behaviour: a declared `[service.restart]` wins outright; startup retries otherwise restart on
/// failure; neither gives none.
fn availability(restart: Option<&Restart>, startup: Option<&Startup>) -> Option<Value> {
    if let Some(restart) = restart {
        let mut object = Map::new();
        object.insert("restart".to_owned(), restart.policy.as_str().into());
        if let Some(backoff) = restart.backoff_seconds {
            object.insert("backoff_seconds".to_owned(), number(backoff));
        }
        if let Some(max) = restart.max_restarts {
            object.insert("max_restarts".to_owned(), max.into());
        }
        return Some(object.into());
    }
    let startup = startup.filter(|startup| startup.retries > 0)?;
    Some(json!({
        "restart": "on_failure",
        "backoff_seconds": number(startup.retry_delay),
        "max_restarts": startup.retries,
    }))
}

/// 2^53: below it every whole `f64` is exactly an `i64`.
const EXACT_WHOLE_LIMIT: f64 = 9_007_199_254_740_992.0;

/// A number of seconds: an integer when it is whole, which the supervisor's integer fields read.
fn number(seconds: f64) -> Value {
    if seconds.fract() == 0.0 && seconds.abs() < EXACT_WHOLE_LIMIT {
        (seconds as i64).into()
    } else {
        seconds.into()
    }
}

fn probe(
    service: &str,
    health: &Health,
    environment: &[(OsString, OsString)],
    budget: Duration,
) -> Result<Value, RenderError> {
    let target = substitute(service, &health.target, environment)?;
    let threshold = budget.as_secs_f64().ceil().max(1.0) as u64;
    let mut object = Map::new();
    object.insert("period_seconds".to_owned(), 1.into());
    object.insert("failure_threshold".to_owned(), threshold.into());
    if let Some(timeout) = health.timeout {
        object.insert("timeout_seconds".to_owned(), number(timeout));
    }
    match health.kind {
        HealthKind::Url => {
            let check = http_get(&target).map_err(|InvalidPort| RenderError::ProbeUrl {
                service: service.to_owned(),
                target: target.clone(),
            })?;
            object.insert("http_get".to_owned(), check);
        }
        HealthKind::Cmd | HealthKind::Log | HealthKind::Uptime => {
            object.insert("exec".to_owned(), json!({ "command": target }));
        }
    }
    Ok(object.into())
}

/// `target` with each `${NAME}` replaced by NAME's value in `environment`; any other `$` is left as written.
fn substitute(
    service: &str,
    target: &str,
    environment: &[(OsString, OsString)],
) -> Result<String, RenderError> {
    let mut out = String::with_capacity(target.len());
    for part in parts(target) {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Reference(name) => {
                let (_, value) = environment
                    .iter()
                    .find(|(key, _)| key.as_os_str() == name)
                    .ok_or_else(|| RenderError::UnsetProbeVariable {
                        service: service.to_owned(),
                        variable: name.to_owned(),
                    })?;
                out.push_str(&value.to_string_lossy());
            }
        }
    }
    Ok(out)
}

/// The `http_get` check of `url`, split as Python's `urllib.parse.urlsplit` splits it.
fn http_get(url: &str) -> Result<Value, InvalidPort> {
    let parts = urlsplit(url);
    let port = match parts.port()? {
        Some(port) if port != 0 => port,
        _ if parts.scheme == "https" => 443,
        _ => 80,
    };
    let mut path = if parts.path.is_empty() {
        "/".to_owned()
    } else {
        parts.path.to_owned()
    };
    if !parts.query.is_empty() {
        path.push('?');
        path.push_str(parts.query);
    }
    let scheme = if parts.scheme.is_empty() {
        "http".to_owned()
    } else {
        parts.scheme.clone()
    };
    let host = parts.hostname().unwrap_or_else(|| "localhost".to_owned());
    Ok(json!({ "scheme": scheme, "host": host, "port": port, "path": path }))
}

/// The parts of a URL `urlsplit` answers that a probe uses.
struct UrlParts<'a> {
    /// Lowercased; empty when there is none.
    scheme: String,
    netloc: &'a str,
    path: &'a str,
    query: &'a str,
}

fn urlsplit(url: &str) -> UrlParts<'_> {
    let url = url.trim_start_matches(|c: char| c <= ' ');
    let mut scheme = String::new();
    let mut rest = url;
    if let Some(colon) = url.find(':') {
        let candidate = &url[..colon];
        let valid = candidate.starts_with(|c: char| c.is_ascii_alphabetic())
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid {
            scheme = candidate.to_ascii_lowercase();
            rest = &url[colon + 1..];
        }
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
        rest = &after[end..];
    }
    if let Some(hash) = rest.find('#') {
        rest = &rest[..hash];
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    UrlParts {
        scheme,
        netloc,
        path,
        query,
    }
}

impl UrlParts<'_> {
    /// The host and port text of the network location, without user information.
    fn host_info(&self) -> (&str, &str) {
        let info = self
            .netloc
            .rsplit_once('@')
            .map_or(self.netloc, |(_, info)| info);
        match info.split_once('[') {
            Some((_, bracketed)) => {
                let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
                (host, after.split_once(':').map_or("", |(_, port)| port))
            }
            None => info.split_once(':').unwrap_or((info, "")),
        }
    }

    /// Lowercased; none when empty.
    fn hostname(&self) -> Option<String> {
        let (host, _) = self.host_info();
        (!host.is_empty()).then(|| host.to_lowercase())
    }

    /// The explicit port, if any.
    fn port(&self) -> Result<Option<u16>, InvalidPort> {
        let (_, port) = self.host_info();
        if port.is_empty() {
            return Ok(None);
        }
        if !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(InvalidPort);
        }
        port.parse::<u16>().map(Some).map_err(|_| InvalidPort)
    }
}

/// A URL port that is not a number in 0..=65535.
struct InvalidPort;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::services::process_compose::declarations::RestartPolicy;

    fn service(name: &str) -> PcService {
        PcService {
            name: name.to_owned(),
            cmd: "run".to_owned(),
            cwd: None,
            env: Vec::new(),
            port: None,
            health: None,
            depends_on: Vec::new(),
            startup: None,
            restart: None,
        }
    }

    fn health(kind: HealthKind, target: &str) -> Option<Health> {
        Some(Health {
            kind,
            target: target.to_owned(),
            timeout: None,
        })
    }

    fn scope() -> PcScope {
        PcScope::of(Path::new("/ws"), "alpha")
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    fn rendered(
        services: &[PcService],
        enabled: &[&str],
        environment: &[(&str, &str)],
        budget: Duration,
    ) -> Result<Value, RenderError> {
        let scope = scope();
        let enabled: BTreeSet<String> = enabled.iter().map(|&name| name.to_owned()).collect();
        let environment = vars(environment);
        render(&RenderInput {
            scope: &scope,
            services,
            enabled: &enabled,
            environment: &environment,
            budget,
        })
    }

    /// The process `name` of a render of `services` with every one enabled and a 120 s budget.
    fn process_of(services: &[PcService], name: &str, environment: &[(&str, &str)]) -> Value {
        let names: Vec<&str> = services
            .iter()
            .map(|service| service.name.as_str())
            .collect();
        let file =
            rendered(services, &names, environment, Duration::from_secs(120)).expect("renders");
        file["processes"][name].clone()
    }

    #[test]
    fn the_project_file_defines_every_service_enabled_or_not() {
        let file = rendered(
            &[service("api"), service("db")],
            &["db"],
            &[],
            Duration::from_secs(1),
        )
        .expect("renders");
        assert_eq!(file["version"], "0.5");
        assert_eq!(file["disable_env_expansion"], true);
        let processes = file["processes"].as_object().expect("processes");
        assert_eq!(processes.len(), 2);
        assert_eq!(processes["api"]["disabled"], true);
        assert!(processes["db"].get("disabled").is_none());
    }

    #[test]
    fn a_probed_db_and_an_unprobed_api_render_whole() {
        let mut db = service("db");
        db.cmd = "postgres".to_owned();
        db.health = Some(Health {
            kind: HealthKind::Cmd,
            target: "pg_isready -p ${PORT}".to_owned(),
            timeout: Some(2.5),
        });
        let mut cache = service("cache");
        cache.cwd = Some("cache".to_owned());
        let mut api = service("api");
        api.cwd = Some("./sub/../app".to_owned());
        api.depends_on = vec!["db".to_owned(), "cache".to_owned()];
        let services = [db, cache, api];
        let environment = [("PORT", "5432")];
        let launch = |cmd: &str| {
            format!(
                "__winter_env=\"$(winter env alpha --resolve)\" || exit 1; eval \"$__winter_env\"; {cmd}"
            )
        };
        assert_eq!(
            process_of(&services, "db", &environment),
            json!({
                "command": launch("postgres"),
                "working_dir": "/ws/alpha",
                "log_location": "/ws/alpha/.winter/process-compose/logs/db.log",
                "log_configuration": {"flush_each_line": true, "add_timestamp": true},
                "readiness_probe": {
                    "period_seconds": 1,
                    "failure_threshold": 120,
                    "timeout_seconds": 2.5,
                    "exec": {"command": "pg_isready -p 5432"},
                },
            })
        );
        assert_eq!(
            process_of(&services, "api", &environment),
            json!({
                "command": launch("run"),
                "working_dir": "/ws/alpha/app",
                "log_location": "/ws/alpha/.winter/process-compose/logs/api.log",
                "log_configuration": {"flush_each_line": true, "add_timestamp": true},
                "depends_on": {
                    "db": {"condition": "process_healthy"},
                    "cache": {"condition": "process_started"},
                },
            })
        );
        for name in ["db", "cache", "api"] {
            let process = process_of(&services, name, &environment);
            for field in ["environment", "shell", "namespace", "replicas", "ports"] {
                assert!(process.get(field).is_none(), "{name} has {field}");
            }
        }
    }

    #[test]
    fn the_workspace_scope_works_in_the_workspace_root() {
        let scope = PcScope::of(Path::new("/ws"), "workspace");
        let mut tool = service("tool");
        tool.cwd = Some("tools/./x/".to_owned());
        let file = render(&RenderInput {
            scope: &scope,
            services: &[tool],
            enabled: &BTreeSet::new(),
            environment: &[],
            budget: Duration::from_secs(1),
        })
        .expect("renders");
        assert_eq!(file["processes"]["tool"]["working_dir"], "/ws/tools/x");
        assert!(
            file["processes"]["tool"]["command"]
                .as_str()
                .expect("command")
                .contains("winter env workspace --resolve")
        );
    }

    #[test]
    fn the_launch_line_quotes_the_scope_and_keys_and_escapes_values_with_dollar_live() {
        let mut api = service("api");
        api.env = vec![
            ("A".to_owned(), "1".to_owned()),
            ("B".to_owned(), "x\\y\"z`w $X".to_owned()),
        ];
        let line = launch_line("my scope", &api);
        assert_eq!(
            line,
            "__winter_env=\"$(winter env 'my scope' --resolve)\" || exit 1; \
             eval \"$__winter_env\"; export A=\"1\"; export B=\"x\\\\y\\\"z\\`w $X\"; run"
        );
        assert_eq!(quote("my scope"), "'my scope'");
        assert_eq!(quote("A"), "A");
    }

    fn availability_of(restart: Option<Restart>, startup: Option<Startup>) -> Option<Value> {
        availability(restart.as_ref(), startup.as_ref())
    }

    #[test]
    fn a_declared_restart_alone_gives_its_policy_and_declared_keys() {
        let restart = Restart {
            policy: RestartPolicy::Always,
            backoff_seconds: Some(1.5),
            max_restarts: Some(4),
        };
        assert_eq!(
            availability_of(Some(restart), None),
            Some(json!({"restart": "always", "backoff_seconds": 1.5, "max_restarts": 4}))
        );
        let bare = Restart {
            policy: RestartPolicy::No,
            backoff_seconds: None,
            max_restarts: None,
        };
        assert_eq!(
            availability_of(Some(bare), None),
            Some(json!({"restart": "no"}))
        );
    }

    #[test]
    fn a_declared_restart_ignores_startup() {
        let restart = Restart {
            policy: RestartPolicy::OnFailure,
            backoff_seconds: None,
            max_restarts: None,
        };
        let startup = Startup {
            retries: 5,
            retry_delay: 9.0,
        };
        assert_eq!(
            availability_of(Some(restart), Some(startup)),
            Some(json!({"restart": "on_failure"}))
        );
    }

    #[test]
    fn startup_retries_restart_on_failure_and_zero_retries_give_nothing() {
        let retrying = Startup {
            retries: 3,
            retry_delay: 2.0,
        };
        assert_eq!(
            availability_of(None, Some(retrying)),
            Some(json!({"restart": "on_failure", "backoff_seconds": 2, "max_restarts": 3}))
        );
        let none = Startup {
            retries: 0,
            retry_delay: 2.0,
        };
        assert_eq!(availability_of(None, Some(none)), None);
        assert_eq!(availability_of(None, None), None);
    }

    #[test]
    fn retry_delay_defaults_to_two_seconds_from_a_loaded_declaration() {
        let loaded =
            loaded("[[service]]\nname = \"api\"\ncmd = \"run\"\nstartup = { retries = 3 }\n");
        assert_eq!(
            process_of(&loaded, "api", &[])["availability"],
            json!({"restart": "on_failure", "backoff_seconds": 2, "max_restarts": 3})
        );
    }

    #[test]
    fn a_declared_cwd_with_a_leading_dot_renders_its_lexical_normal_form() {
        let loaded = loaded("[[service]]\nname = \"api\"\ncmd = \"run\"\ncwd = \"./sub/../app\"\n");
        assert_eq!(
            process_of(&loaded, "api", &[])["working_dir"],
            "/ws/alpha/app"
        );
    }

    /// The project services `text` declares, as `load` reads them.
    fn loaded(text: &str) -> Vec<PcService> {
        use crate::diagnostics::Diagnostics;
        use crate::files::MemoryFiles;
        use crate::logging::Log;
        let files = MemoryFiles::default().with(
            "/ws/.winter/config/service-process-compose/config.toml",
            text.as_bytes(),
        );
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        super::super::declarations::load(&files, Path::new("/ws"), &mut diagnostics)
            .expect("loads")
            .services
    }

    fn probe_of(target: &str, kind: HealthKind, budget: Duration) -> Result<Value, RenderError> {
        let mut api = service("api");
        api.health = health(kind, target);
        rendered(&[api], &[], &[("PORT", "8080")], budget)
            .map(|file| file["processes"]["api"]["readiness_probe"].clone())
    }

    fn url_check(target: &str) -> Value {
        probe_of(target, HealthKind::Url, Duration::from_secs(1)).expect("renders")["http_get"]
            .clone()
    }

    #[test]
    fn the_failure_threshold_is_the_budget_in_whole_seconds_and_at_least_one() {
        let threshold = |budget| {
            probe_of("true", HealthKind::Cmd, budget).expect("renders")["failure_threshold"].clone()
        };
        assert_eq!(threshold(Duration::from_secs(120)), json!(120));
        assert_eq!(threshold(Duration::from_millis(400)), json!(1));
        assert_eq!(threshold(Duration::from_millis(1500)), json!(2));
        assert_eq!(threshold(Duration::ZERO), json!(1));
    }

    #[test]
    fn a_probe_without_a_declared_timeout_has_no_timeout_field() {
        let probe = probe_of("true", HealthKind::Cmd, Duration::from_secs(1)).expect("renders");
        assert_eq!(
            probe,
            json!({"period_seconds": 1, "failure_threshold": 1, "exec": {"command": "true"}})
        );
    }

    #[test]
    fn a_url_target_is_split_as_urlsplit_splits_it() {
        assert_eq!(
            url_check("https://h/p?q=1"),
            json!({"scheme": "https", "host": "h", "port": 443, "path": "/p?q=1"})
        );
        assert_eq!(
            url_check("http://h:0"),
            json!({"scheme": "http", "host": "h", "port": 80, "path": "/"})
        );
        assert_eq!(
            url_check("HTTP://User@Example.COM:${PORT}/health#frag"),
            json!({"scheme": "http", "host": "example.com", "port": 8080, "path": "/health"})
        );
        assert_eq!(
            url_check("//:9"),
            json!({"scheme": "http", "host": "localhost", "port": 9, "path": "/"})
        );
        assert_eq!(
            url_check("http://[::1]:7/x?"),
            json!({"scheme": "http", "host": "::1", "port": 7, "path": "/x"})
        );
    }

    #[test]
    fn a_url_port_outside_the_range_or_not_a_number_is_a_probe_url_error() {
        for target in [
            "http://h:99999",
            "http://h:x",
            "http://h:1:2",
            "http://h:-1",
        ] {
            assert_eq!(
                probe_of(target, HealthKind::Url, Duration::from_secs(1)),
                Err(RenderError::ProbeUrl {
                    service: "api".to_owned(),
                    target: target.to_owned(),
                }),
                "{target}"
            );
        }
    }

    #[test]
    fn probe_values_come_from_the_environment_and_never_from_the_service_env() {
        let mut api = service("api");
        api.health = health(
            HealthKind::Url,
            "http://localhost:${PORT}/$PORT/${bad-name}",
        );
        api.env = vec![("PORT".to_owned(), "1".to_owned())];
        let file = rendered(
            &[api.clone()],
            &[],
            &[("PORT", "8080")],
            Duration::from_secs(1),
        )
        .expect("renders");
        assert_eq!(
            file["processes"]["api"]["readiness_probe"]["http_get"],
            json!({"scheme": "http", "host": "localhost", "port": 8080, "path": "/$PORT/${bad-name}"})
        );
        assert_eq!(
            rendered(&[api], &[], &[], Duration::from_secs(1)),
            Err(RenderError::UnsetProbeVariable {
                service: "api".to_owned(),
                variable: "PORT".to_owned(),
            })
        );
    }

    #[test]
    fn an_unset_probe_variable_in_a_disabled_service_fails_the_render() {
        let mut db = service("db");
        db.health = health(HealthKind::Cmd, "check ${PORT}");
        assert!(matches!(
            rendered(&[service("api"), db], &["api"], &[], Duration::from_secs(1)),
            Err(RenderError::UnsetProbeVariable { .. })
        ));
    }

    #[test]
    fn a_definition_changes_only_with_what_it_references() {
        let mut db = service("db");
        db.health = health(HealthKind::Cmd, "check ${PORT}");
        let services = [db, service("api")];
        let budget = Duration::from_secs(10);
        let of = |enabled: &[&str], environment: &[(&str, &str)], budget| {
            rendered(&services, enabled, environment, budget).expect("renders")["processes"].clone()
        };
        let base = of(&["db"], &[("PORT", "1"), ("OTHER", "a")], budget);
        assert_eq!(base, of(&["db"], &[("PORT", "1"), ("OTHER", "b")], budget));

        let moved = of(&["db"], &[("PORT", "2"), ("OTHER", "a")], budget);
        assert_eq!(moved["api"], base["api"]);
        assert_ne!(
            moved["db"]["readiness_probe"],
            base["db"]["readiness_probe"]
        );
        let mut without_probe = moved["db"].clone();
        without_probe["readiness_probe"] = base["db"]["readiness_probe"].clone();
        assert_eq!(without_probe, base["db"]);

        let longer = of(&["db"], &[("PORT", "1")], Duration::from_secs(30));
        assert_eq!(longer["api"], base["api"]);
        assert_eq!(longer["db"]["readiness_probe"]["failure_threshold"], 30);

        let both = of(&["db", "api"], &[("PORT", "1")], budget);
        let mut api = both["api"].clone();
        api.as_object_mut()
            .expect("object")
            .insert("disabled".to_owned(), true.into());
        assert_eq!(api, base["api"]);
        assert_eq!(both["db"], base["db"]);
    }

    #[test]
    fn working_dir_is_the_lexical_normal_form_below_the_root() {
        let root = Path::new("/ws/alpha");
        assert_eq!(working_dir(root, None), PathBuf::from("/ws/alpha"));
        assert_eq!(working_dir(root, Some("")), PathBuf::from("/ws/alpha"));
        assert_eq!(
            working_dir(root, Some("./sub/../app")),
            PathBuf::from("/ws/alpha/app")
        );
        assert_eq!(
            working_dir(root, Some("sub/..")),
            PathBuf::from("/ws/alpha")
        );
        assert_eq!(
            working_dir(root, Some("a//b/./../c")),
            PathBuf::from("/ws/alpha/a/c")
        );
    }
}
