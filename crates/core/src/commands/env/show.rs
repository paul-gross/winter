//! `env show`: one scope's layout, Git tracking and observable service state.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::env_show::{self, ProviderStatus, Runtime, ShowError, Shown, Worktree};
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::scope_env::{Scope, WORKSPACE_SCOPE};
use crate::termination::{Termination, repr};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

#[derive(Debug, PartialEq, Eq)]
struct Params<'a> {
    scope: &'a str,
    json: bool,
}

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Show a scope's layout, tracking, and service state")
        .arg(
            Arg::new("scope")
                .value_name("SCOPE")
                .required(true)
                .help("'workspace' or a registered feature environment name"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the result as one JSON document"),
        )
}

fn params(matches: &ArgMatches) -> Result<Params<'_>, Termination> {
    Ok(Params {
        scope: arguments::required::<String>(matches, "scope")?,
        json: matches.get_flag("json"),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
        Err(ended) => return ended,
    };
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let shown = match env_show::show(&ports, cx.host, cx.env, cx.interrupts, cx.cwd, params.scope) {
        Ok(shown) => shown,
        Err(ShowError::Config(error)) => return Termination::Config(error),
        Err(ShowError::Env(error)) => return Termination::Env(error),
        Err(ShowError::Interrupted) => return Termination::Aborted { interrupted: true },
    };
    if params.json {
        output::document(cx.out, &document(&shown))
    } else {
        output::text(cx.out, &text(&shown))
    }
}

fn scope_fields(scope: &Scope) -> (&str, &str) {
    match scope {
        Scope::Workspace => (WORKSPACE_SCOPE, "workspace"),
        Scope::Feature(name) => (name, "feature"),
    }
}

fn document(shown: &Shown) -> Value {
    let (scope, kind) = scope_fields(&shown.identity.scope);
    let (providers, unavailable) = match &shown.runtime {
        Runtime::Unavailable(reason) => (Vec::new(), Some(reason)),
        Runtime::Providers(providers) => (providers.iter().map(provider_document).collect(), None),
    };
    json!({
        "scope": scope,
        "kind": kind,
        "path": shown.path.to_string_lossy(),
        "present": shown.present,
        "workspace_path": shown.workspace_path.to_string_lossy(),
        "index": shown.identity.index,
        "index_fault": shown.identity.index_fault.map(|fault| fault.to_string()),
        "port_base": shown.identity.port_base,
        "workspace_port_base": shown.identity.workspace_port_base,
        "ports_per_env": shown.ports_per_env,
        "envs_per_workspace": shown.envs_per_workspace,
        "service_prefix": shown.identity.service_prefix,
        "worktrees": shown.worktrees.iter().map(worktree_document).collect::<Vec<_>>(),
        "runtime": { "providers": providers, "unavailable": unavailable },
    })
}

fn worktree_document(worktree: &Worktree) -> Value {
    let (branch, upstream, unavailable) = match &worktree.tracking {
        Ok(tracking) => (
            tracking.branch.as_deref(),
            tracking.upstream.as_deref(),
            None,
        ),
        Err(reason) => (None, None, Some(reason)),
    };
    json!({
        "repo": worktree.repo,
        "path": worktree.path.to_string_lossy(),
        "pinned": worktree.pinned,
        "branch": branch,
        "upstream": upstream,
        "unavailable": unavailable,
    })
}

fn provider_document(provider: &ProviderStatus) -> Value {
    let (services, unavailable) = match &provider.services {
        Ok(services) => (
            services
                .iter()
                .map(|service| {
                    json!({
                        "name": service.name,
                        "state": service.state.as_str(),
                        "health": service.health.as_str(),
                        "ports": service.ports,
                    })
                })
                .collect::<Vec<_>>(),
            None,
        ),
        Err(reason) => (Vec::new(), Some(reason)),
    };
    json!({ "provider": provider.provider, "services": services, "unavailable": unavailable })
}

fn text(shown: &Shown) -> String {
    let (scope, kind) = scope_fields(&shown.identity.scope);
    let presence = if shown.present { "" } else { " (not present)" };
    let mut text = format!(
        "Scope: {} ({kind})\nPath: {:?}{presence}\nWorkspace: {:?}\nIndex: {}",
        repr(scope),
        shown.path,
        shown.workspace_path,
        shown.identity.index,
    );
    if let Some(fault) = shown.identity.index_fault {
        text.push_str(&format!(" ({fault})"));
    }
    let base = shown
        .identity
        .port_base
        .map_or_else(|| "—".to_owned(), |base| base.to_string());
    text.push_str(&format!(
        "\nPort base: {base}\nWorkspace port base: {}\nPorts per env: {}\n\
         Envs per workspace: {}\nService prefix: {}\n",
        shown.identity.workspace_port_base,
        shown.ports_per_env,
        shown.envs_per_workspace,
        repr(&shown.identity.service_prefix),
    ));
    text.push_str("Worktrees:\n");
    if shown.worktrees.is_empty() {
        text.push_str("  (none)\n");
    }
    for worktree in &shown.worktrees {
        let tracking = match &worktree.tracking {
            Ok(tracking) => {
                let branch = tracking
                    .branch
                    .as_deref()
                    .map_or_else(|| "(detached)".to_owned(), repr);
                let upstream = tracking
                    .upstream
                    .as_deref()
                    .map_or_else(|| "(no upstream)".to_owned(), repr);
                format!("{branch} → {upstream}")
            }
            Err(reason) => format!("unavailable: {reason}"),
        };
        let pinned = if worktree.pinned { " (pinned)" } else { "" };
        text.push_str(&format!(
            "  {}{pinned} {:?}: {tracking}\n",
            repr(&worktree.repo),
            worktree.path,
        ));
    }
    text.push_str("Services:\n");
    match &shown.runtime {
        Runtime::Unavailable(reason) => text.push_str(&format!("  {reason}\n")),
        Runtime::Providers(providers) => {
            for provider in providers {
                text.push_str(&provider_text(provider));
            }
        }
    }
    text
}

fn provider_text(provider: &ProviderStatus) -> String {
    let name = provider.provider;
    match &provider.services {
        Err(reason) => format!("  {name}: unavailable — {reason}\n"),
        Ok(services) if services.is_empty() => format!("  {name}: (none)\n"),
        Ok(services) => {
            let mut text = format!("  {name}:\n");
            for service in services {
                let ports: Vec<String> = service.ports.iter().map(u16::to_string).collect();
                let ports = if ports.is_empty() {
                    String::new()
                } else {
                    format!("; ports {}", ports.join(", "))
                };
                text.push_str(&format!(
                    "    {}: {} (health {}{ports})\n",
                    repr(&service.name),
                    service.state.as_str(),
                    service.health.as_str(),
                ));
            }
            text
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_requires_one_literal_scope_and_accepts_json() {
        let command = || args(clap::Command::new("show").no_binary_name(true));
        command().debug_assert();
        let matches = command()
            .try_get_matches_from(["--json", "workspace"])
            .expect("scope and JSON");
        assert_eq!(
            params(&matches).expect("parsed arguments"),
            Params {
                scope: "workspace",
                json: true,
            }
        );
        for bad in [
            &[][..],
            &["--json"],
            &["alpha", "beta"],
            &["alpha", "--resolve"],
        ] {
            assert!(command().try_get_matches_from(bad).is_err(), "{bad:?}");
        }
    }
}
