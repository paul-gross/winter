//! List each feature environment present, with its feature branch.

use clap::{Arg, ArgAction, ArgMatches};

use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::env_list::{self, EnvListError, Listing};
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command.about("List all feature envs").arg(
        Arg::new("json")
            .long("json")
            .action(ArgAction::SetTrue)
            .help("Print the result as one JSON document"),
    )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let listing = match env_list::list(&ports, &mut diagnostics, cx.cwd) {
        Ok(listing) => listing,
        Err(EnvListError::Config(error)) => return Termination::Config(error),
        Err(EnvListError::Repo(error)) => return Termination::Repo(error),
        Err(EnvListError::Internal(error)) => return Termination::Internal(error),
    };
    if matches.get_flag("json") {
        output::document(cx.out, &document(&listing))
    } else {
        output::text(cx.out, &table(&listing))
    }
}

/// One object per environment, in listing order, each with the values of the workspace it belongs to.
fn document(listing: &Listing) -> serde_json::Value {
    let root = listing.workspace.root.to_string_lossy();
    let config = &listing.workspace.config;
    listing
        .listed
        .iter()
        .map(|env| {
            serde_json::json!({
                "environment": {
                    "workspace": {
                        "root_path": root,
                        "service_prefix": config.service_prefix,
                        "main_branch": config.main_branch,
                        "base_port": config.ports.base_port,
                        "ports_per_env": config.ports.ports_per_env,
                    },
                    "name": env.name,
                    "index": env.index,
                    "path": env.path.to_string_lossy(),
                },
                "feature_branch": env.feature_branch,
                "distinct_remote_count": env.distinct_remote_count,
                "extensions": {},
            })
        })
        .collect()
}

/// The header row, and one row per environment in listing order; `-` stands for what an environment has not.
fn table(listing: &Listing) -> String {
    let mut rows = vec![
        ["ENV", "FEATURE BRANCH", "STATUS"]
            .map(str::to_owned)
            .to_vec(),
    ];
    rows.extend(listing.listed.iter().map(|env| {
        vec![
            env.name.clone(),
            env.feature_branch.clone().unwrap_or_else(|| "-".to_owned()),
            "-".to_owned(),
        ]
    }));
    output::table(&rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("list").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn the_json_flag_is_accepted_and_nothing_else() {
        args(clap::Command::new("list")).debug_assert();
        assert!(!parsed(&[]).expect("bare").get_flag("json"));
        assert!(parsed(&["--json"]).expect("JSON").get_flag("json"));
        assert!(parsed(&["alpha"]).is_err());
        assert!(parsed(&["--status"]).is_err());
    }
}
