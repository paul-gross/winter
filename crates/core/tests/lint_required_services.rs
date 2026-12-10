//! Direct component coverage of the built-in service reference check.
use std::fs;
use winter_workspace_core::{
    Backend, CheckStatus, DeclaredScope, Diagnostics, DispatchPorts, Interrupts, Level, Log,
    OsFiles, ProcessEnv, ProviderFailure, ServiceProvider, load_workspace, required_services,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder};

#[path = "support/hosts.rs"]
mod hosts;
#[path = "support/programs.rs"]
mod programs;
#[path = "support/stand_in_provider.rs"]
mod stand_in_provider;
use stand_in_provider::{Calls, StandIn};

fn check(
    text: &str,
    config: Option<&str>,
    failed: bool,
    log: Log,
) -> (Vec<winter_workspace_core::LintFinding>, String) {
    check_declared(
        text,
        config,
        failed,
        log,
        vec![
            ("db", DeclaredScope::Workspace),
            ("api", DeclaredScope::Env),
        ],
    )
}

fn check_declared(
    text: &str,
    config: Option<&str>,
    failed: bool,
    log: Log,
    declared: Vec<(&'static str, DeclaredScope)>,
) -> (Vec<winter_workspace_core::LintFinding>, String) {
    let tree = TempTree::new().unwrap();
    let mut builder = WorkspaceBuilder::new(&tree).config("");
    if let Some(config) = config {
        builder = builder.file(config, b"");
    }
    builder = builder
        .file(
            ".winter/config.local.toml",
            b"required_services = ['ignored']\n",
        )
        .file("ext/winter-ext.toml", b"required_services = ['ignored']\n");
    let root = builder.build().unwrap().root;
    let workspace = load_workspace(&OsFiles, &root).unwrap();
    fs::write(root.join(".winter/config.toml"), text).unwrap();
    let calls = Calls::default();
    let mut provider = StandIn::new(Backend::Docker, "api", &calls);
    provider.declared = declared;
    if failed {
        provider.declared_failure = Some(ProviderFailure {
            exit: 1,
            message: "broken".into(),
        });
    }
    let providers: Vec<Box<dyn ServiceProvider>> = vec![Box::new(provider)];
    let env = ProcessEnv::from_vars(
        tree.env()
            .variables()
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
    );
    let programs = programs::pinned(&tree);
    let host = hosts::ScriptedHost::default();
    let interrupts = Interrupts::new();
    let ports = DispatchPorts {
        providers: &providers,
        workspace: &workspace,
        snapshot: &env,
        files: &OsFiles,
        host: &host,
        programs: &programs,
        interrupts: &interrupts,
    };
    let mut err = Vec::new();
    let findings = required_services(&ports, &mut Diagnostics { err: &mut err, log });
    (findings, String::from_utf8(err).unwrap())
}

#[test]
fn suggestions_rank_scores_preserve_ties_and_limit_and_filter_results() {
    let (f, err) = check_declared(
        "required_services = ['alpha/abcd', 'alpha/zzzz']",
        Some(CURRENT),
        false,
        Log::DEFAULT,
        vec![
            ("bcd", DeclaredScope::Env),
            ("abcdx", DeclaredScope::Env),
            ("unrelated", DeclaredScope::Env),
            ("abcde", DeclaredScope::Env),
            ("ab", DeclaredScope::Workspace),
            ("abcd", DeclaredScope::Workspace),
        ],
    );
    assert!(err.is_empty());
    assert_eq!(f.len(), 2);
    assert_eq!(
        f[0].message,
        ".winter/config.toml: unknown env-scoped (scope='alpha') service 'alpha/abcd' in 'project'. No provider declares a service named 'abcd' with scope 'project'. Did you mean: workspace/abcd, workspace/ab, */abcde?"
    );
    assert_eq!(
        f[1].message,
        ".winter/config.toml: unknown env-scoped (scope='alpha') service 'alpha/zzzz' in 'project'. No provider declares a service named 'zzzz' with scope 'project'."
    );
    // "abz" shares one of eleven bigrams with the reference: its score is below 0.1, not zero.
    let (below, _) = check_declared(
        "required_services = ['alpha/abcdefghijk']",
        Some(CURRENT),
        false,
        Log::DEFAULT,
        vec![("abz", DeclaredScope::Env)],
    );
    assert_eq!(below.len(), 1);
    assert_eq!(
        below[0].message,
        ".winter/config.toml: unknown env-scoped (scope='alpha') service 'alpha/abcdefghijk' in 'project'. No provider declares a service named 'abcdefghijk' with scope 'project'."
    );
}

const CURRENT: &str = ".winter/config/service-docker/config.toml";
const DEBUG: Log = Log {
    threshold: Level::Debug,
    switched: true,
};

#[test]
fn catalog_membership_and_suggestions() {
    let (f, err) = check(
        "required_services = [\"workspace/db\", \"alpha/api\", \"workspace/dbx\", \"nope\", \"alpha/ap\"]",
        Some(CURRENT),
        false,
        Log::DEFAULT,
    );
    assert!(err.is_empty());
    assert_eq!(f.len(), 3);
    assert!(f.iter().all(|x| x.source == "core"
        && x.check == "required-services"
        && x.status == CheckStatus::Fail
        && x.file.as_deref() == Some(".winter/config.toml")
        && x.line == Some(1)));
    assert_eq!(
        f[0].message,
        ".winter/config.toml: unknown workspace-scoped service 'workspace/dbx' in 'project'. No provider declares a service named 'dbx' with scope 'workspace'. Did you mean: workspace/db?"
    );
    assert_eq!(
        f[0].remediation.as_deref(),
        Some("Check the service name for typos. Available services: workspace/db, */api")
    );
    assert_eq!(
        f[1].message,
        ".winter/config.toml: required_services entry 'nope' in 'project' is not a valid scope-qualified name. Expected format: 'workspace/<service>' or '<env>/<service>'."
    );
    assert_eq!(
        f[2].message,
        ".winter/config.toml: unknown env-scoped (scope='alpha') service 'alpha/ap' in 'project'. No provider declares a service named 'ap' with scope 'project'. Did you mean: */api?"
    );
}

#[test]
fn text_scan_and_key_line() {
    let (f, _) = check(
        "[any]\nrequired_services = [\n  \"nope\",\n] # 'also-bad'\n",
        Some(CURRENT),
        false,
        Log::DEFAULT,
    );
    assert_eq!(f.len(), 2);
    assert!(f.iter().all(|x| x.line == Some(2)));
    assert!(f[0].message.contains("'nope'"));
    assert!(f[1].message.contains("'also-bad'"));
}

#[test]
fn absent_provider_and_removed_layout_warn_after_malformed() {
    let (f, _) = check("required_services = ['nope']", None, false, Log::DEFAULT);
    assert_eq!(f.len(), 2);
    assert_eq!(f[0].status, CheckStatus::Fail);
    assert_eq!(f[1].status, CheckStatus::Warn);
    assert_eq!(f[1].line, None);
    assert_eq!(
        f[1].message,
        "required_services references cannot be validated: no service provider is active"
    );
    let (f, _) = check(
        "required_services = ['alpha/api']",
        Some(".winter/config/winter-service-docker/config.toml"),
        false,
        Log::DEFAULT,
    );
    assert_eq!(f.len(), 1);
    assert!(f[0].message.contains("winter-service-docker/config.toml"));
    assert!(f[0].message.contains("service-docker/config.toml"));
}

#[test]
fn failed_provider_is_silent_except_at_debug_and_not_read_without_refs() {
    let (f, err) = check("nothing = 1", Some(CURRENT), true, DEBUG);
    assert!(f.is_empty() && err.is_empty());
    let (_, err) = check(
        "required_services = ['alpha/api']",
        Some(CURRENT),
        true,
        Log::DEFAULT,
    );
    assert!(err.is_empty());
    let (_, err) = check(
        "required_services = ['alpha/api']",
        Some(CURRENT),
        true,
        DEBUG,
    );
    assert!(
        err.contains("catalog: docker service provider — broken"),
        "{err}"
    );
    assert_eq!(err.lines().count(), 1);
}
