//! Status acceptance through the provider, with in-memory ports.

use std::path::Path;

use super::ProcessCompose;
use crate::diagnostics::Diagnostics;
use crate::files::MemoryFiles;
use crate::logging::Log;
use crate::process::{Interrupts, ProcessEnv};
use crate::scope_env::LaunchEnvironment;
use crate::services::host::{MemoryHost, ProviderHost};
use crate::services::provider::{
    Health, Invocation, ProviderFailure, ServiceProvider, State, StatusDocument, Target,
};
use crate::services::testing::{Scripted, ended};

const SOCKET: &str = "/ws/alpha/.winter/process-compose/pc.sock";
const CONFIG: &str = "/ws/.winter/config/service-process-compose/config.toml";

fn host(socket: bool) -> MemoryHost {
    let host = MemoryHost::default();
    host.state
        .lock()
        .expect("host")
        .executable
        .insert("/bin/process-compose".into());
    if socket {
        host.create_dir_all(Path::new("/ws/alpha/.winter/process-compose"), 0o700)
            .expect("state");
        host.replace(Path::new(SOCKET), b"").expect("socket");
    }
    host
}

fn run(
    host: &MemoryHost,
    programs: &Scripted,
    config: &str,
    target: Target,
    env: &LaunchEnvironment,
) -> Result<StatusDocument, ProviderFailure> {
    let files = MemoryFiles::default().with(CONFIG, config.as_bytes());
    let snapshot = ProcessEnv::from_vars([
        ("PATH".into(), "/bin".into()),
        ("WINTER_ENV".into(), "stale".into()),
        ("WINTER_PORT_BASE".into(), "9000".into()),
        ("WINTER_WORKSPACE_PORT_BASE".into(), "8000".into()),
    ]);
    let interrupts = Interrupts::new();
    let mut err = Vec::new();
    let mut diagnostics = Diagnostics {
        err: &mut err,
        log: Log::DEFAULT,
    };
    let mut call = Invocation {
        root: Path::new("/ws"),
        service_prefix: "acme",
        ports_per_env: 10,
        snapshot: &snapshot,
        files: &files,
        host,
        programs,
        interrupts: &interrupts,
        diagnostics: &mut diagnostics,
    };
    let provider: &dyn ServiceProvider = &ProcessCompose;
    {
        let mut state = host.state.lock().expect("host");
        state.mutations.clear();
        state.signals.clear();
    }
    let answer = provider.status(&mut call, &target, env);
    let state = host.state.lock().expect("host");
    assert!(
        state.mutations.is_empty(),
        "status mutated host: {:?}",
        state.mutations
    );
    assert!(
        state.signals.is_empty(),
        "status signalled processes: {:?}",
        state.signals
    );
    answer
}

fn target(scope: &str, service: Option<&str>) -> Target {
    Target {
        scope: scope.into(),
        service: service.map(str::to_owned),
    }
}

fn env(base: Option<&str>) -> LaunchEnvironment {
    let mut values = vec![
        ("WINTER_ENV".into(), "alpha".into()),
        ("CUSTOM".into(), "launch".into()),
    ];
    if let Some(base) = base {
        values.push(("WINTER_PORT_BASE".into(), base.into()));
    }
    LaunchEnvironment {
        remove: vec!["WINTER_ENV", "WINTER_PORT_BASE"],
        env: values,
    }
}

const DECLARATIONS: &str = r#"
[[service]]
name = "api"
cmd = "run"
port = 8080
[[service]]
name = "job"
cmd = "run"
port = "WINTER_PORT_BASE + 5"
[[service]]
name = "pending"
cmd = "run"
[[service]]
name = "missing"
cmd = "run"
"#;

const LIST: &str = r#"[
 {"name":"extra","status":"Running","pid":99},
 {"name":"pending","status":"Pending"},
 {"name":"job","status":"Completed","is_ready":"Ready","has_ready_probe":true,"pid":7},
 {"name":"api","status":"Running","is_ready":"Ready","has_ready_probe":true,"pid":42,
  "process_start_time":"2026-01-01T00:00:00.1234567+02:00"}
]"#;

#[test]
fn status_maps_processes_and_appends_undeclared_in_list_order() {
    let host = host(true);
    let programs = Scripted::answering([ended(0, LIST, "")]);
    let document = run(
        &host,
        &programs,
        DECLARATIONS,
        target("alpha", None),
        &env(Some("4000")),
    )
    .expect("status");
    assert_eq!(document.envs.len(), 1);
    let scope = &document.envs[0];
    assert_eq!(scope.env, "alpha");
    assert_eq!(scope.session.as_deref(), Some("alpha"));
    assert_eq!(scope.port_base, Some(4000));
    let services = &scope.services;
    assert_eq!(
        services.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["api", "job", "pending", "missing", "extra"]
    );
    assert_eq!(
        (services[0].state, services[0].health),
        (State::Running, Health::Healthy)
    );
    assert_eq!(services[0].handle.as_deref(), Some("42"));
    assert_eq!(services[0].ports, [8080]);
    assert_eq!(
        services[0].since.as_deref(),
        Some("2025-12-31T22:00:00.123456Z")
    );
    assert_eq!(
        services[0].log_path.as_deref(),
        Some("/ws/alpha/.winter/process-compose/logs/api.log")
    );
    assert_eq!(
        (services[1].state, services[1].health),
        (State::Stopped, Health::Unhealthy)
    );
    assert_eq!(services[1].handle.as_deref(), Some("7"));
    assert_eq!(services[1].ports, [4005]);
    assert_eq!(services[2].state, State::Unknown);
    assert_eq!(
        (services[3].state, services[3].health),
        (State::Stopped, Health::Unknown)
    );
    assert_eq!(services[3].handle, None);
    assert_eq!(services[3].since, None);
    assert!(services[4].ports.is_empty());
}

#[test]
fn list_receives_launch_environment_in_place_of_stale_snapshot_scope() {
    let host = host(true);
    let programs = Scripted::answering([ended(0, "[]", "")]);
    run(
        &host,
        &programs,
        DECLARATIONS,
        target("alpha", None),
        &env(Some("4000")),
    )
    .expect("status");
    let made = programs.made();
    assert_eq!(made.len(), 1);
    assert!(made[0].remove.contains(&"WINTER_ENV".into()));
    assert!(made[0].env.contains(&("WINTER_ENV".into(), "alpha".into())));
    assert!(made[0].env.contains(&("CUSTOM".into(), "launch".into())));
    assert!(
        made[0]
            .env
            .contains(&("WINTER_PORT_BASE".into(), "4000".into()))
    );
}

#[test]
fn expression_ports_require_a_base_and_stay_in_range() {
    for (base, expected) in [
        (Some("4000"), vec![4005]),
        (Some("65535"), vec![]),
        (None, vec![]),
    ] {
        let host = host(false);
        let document = run(
            &host,
            &Scripted::default(),
            DECLARATIONS,
            target("alpha", None),
            &env(base),
        )
        .expect("status");
        assert_eq!(document.envs[0].services[0].ports, [8080]);
        assert_eq!(document.envs[0].services[1].ports, expected, "{base:?}");
    }
}

#[test]
fn timestamps_are_normalized_or_discarded() {
    for (input, expected) in [
        (
            "2026-01-01T00:00:00.1234567+02:00",
            Some("2025-12-31T22:00:00.123456Z"),
        ),
        ("2026-01-01T01:02:03", Some("2026-01-01T01:02:03.000000Z")),
        ("1999-12-31T00:00:00", None),
        ("x", None),
    ] {
        let host = host(true);
        let listing =
            format!(r#"[{{"name":"api","status":"Running","process_start_time":"{input}"}}]"#);
        let programs = Scripted::answering([ended(0, &listing, "")]);
        let document = run(
            &host,
            &programs,
            DECLARATIONS,
            target("alpha", Some("api")),
            &env(None),
        )
        .expect("status");
        assert_eq!(document.envs[0].services.len(), 1);
        assert_eq!(
            document.envs[0].services[0].since.as_deref(),
            expected,
            "{input}"
        );
    }
}

#[test]
fn stale_socket_fails_with_recovery_and_does_not_remove_socket() {
    let host = host(true);
    let programs = Scripted::answering([ended(1, "", "refused")]);
    let failure = run(
        &host,
        &programs,
        DECLARATIONS,
        target("alpha", None),
        &env(None),
    )
    .expect_err("stale");
    assert_eq!(failure.exit, 1);
    assert!(failure.message.contains("alpha"), "{}", failure.message);
    assert!(failure.message.contains(SOCKET), "{}", failure.message);
    assert!(
        failure.message.contains("winter service up"),
        "{}",
        failure.message
    );
    assert!(failure.message.contains("down"), "{}", failure.message);
    assert!(host.exists(Path::new(SOCKET)));
}

#[test]
fn missing_scope_is_absent_without_creating_anything() {
    let host = host(false);
    let programs = Scripted::default();
    let document = run(
        &host,
        &programs,
        DECLARATIONS,
        target("alpha", None),
        &env(None),
    )
    .expect("absent");
    assert!(
        document.envs[0]
            .services
            .iter()
            .all(|service| service.state == State::Stopped)
    );
    assert!(programs.made().is_empty());
    assert!(!host.exists(Path::new("/ws")));
}

#[test]
fn malformed_list_fails_instead_of_reporting_stopped() {
    let host = host(true);
    let programs = Scripted::answering([ended(0, "not json", "")]);
    let failure = run(
        &host,
        &programs,
        DECLARATIONS,
        target("alpha", None),
        &env(None),
    )
    .expect_err("malformed");
    assert_eq!(failure.exit, 1);
    assert!(failure.message.contains(SOCKET), "{}", failure.message);
}

#[test]
fn workspace_uses_only_its_launch_base() {
    let config =
        "[[service]]\nname='db'\ncmd='run'\nscope='workspace'\nport='WINTER_PORT_BASE + 5'\n";
    for base in [None, Some("3000"), Some("bad")] {
        let mut launch = env(Some("4000"));
        if let Some(base) = base {
            launch
                .env
                .push(("WINTER_WORKSPACE_PORT_BASE".into(), base.into()));
        }
        let document = run(
            &host(false),
            &Scripted::default(),
            config,
            target("workspace", None),
            &launch,
        )
        .expect("status");
        let expected = if base == Some("3000") {
            Some(3000)
        } else {
            None
        };
        assert_eq!(document.envs[0].port_base, expected);
        assert_eq!(
            document.envs[0].services[0].ports,
            expected
                .map(|b| (b + 5) as u16)
                .into_iter()
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn selection_matches_each_segment_without_crossing_slashes() {
    for (scope, pattern, expected) in [
        ("alpha", "a?i", vec!["api"]),
        ("alpha", "[aj]*", vec!["api", "job"]),
        ("alpha", "*/api", vec![]),
        ("a[bc]", "*", vec![]),
    ] {
        let document = run(
            &host(false),
            &Scripted::default(),
            DECLARATIONS,
            target(scope, Some(pattern)),
            &env(None),
        )
        .expect("status");
        assert_eq!(
            document.envs[0]
                .services
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn declaration_failures_name_the_file_and_presence_precedes_loading() {
    let programs = Scripted::default();
    let failure = run(
        &host(false),
        &programs,
        "[[service]]\nname='api'\ncmd='run'\nport=0\n",
        target("alpha", None),
        &env(None),
    )
    .expect_err("invalid");
    assert!(failure.message.contains(CONFIG), "{}", failure.message);
    let failure = run(
        &MemoryHost::default(),
        &programs,
        "invalid",
        target("alpha", None),
        &env(None),
    )
    .expect_err("missing binary");
    assert!(
        failure.message.contains("not on PATH"),
        "{}",
        failure.message
    );
    assert!(programs.made().is_empty());
}

#[test]
fn supervisor_states_and_health_map_independently() {
    for (status, state) in [
        ("Running", State::Running),
        ("Completed", State::Stopped),
        ("Error", State::Stopped),
        ("Skipped", State::Stopped),
        ("Disabled", State::Stopped),
        ("Pending", State::Unknown),
        ("Stopped", State::Unknown),
    ] {
        for probe in [false, true] {
            for ready in ["Ready", "Not Ready"] {
                let listing = format!(
                    r#"[{{"name":"api","status":"{status}","is_ready":"{ready}","has_ready_probe":{probe}}}]"#
                );
                let document = run(
                    &host(true),
                    &Scripted::answering([ended(0, &listing, "")]),
                    DECLARATIONS,
                    target("alpha", Some("api")),
                    &env(None),
                )
                .expect("status");
                let health = if probe && state == State::Stopped {
                    Health::Unhealthy
                } else if ready == "Ready" {
                    Health::Healthy
                } else if probe {
                    Health::Unhealthy
                } else {
                    Health::Unknown
                };
                assert_eq!(
                    (
                        document.envs[0].services[0].state,
                        document.envs[0].services[0].health
                    ),
                    (state, health),
                    "{status} {probe} {ready}"
                );
            }
        }
    }
}
