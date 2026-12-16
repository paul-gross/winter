//! The root's help categories and the displayed names of command aliases.

use std::fmt::Write as _;

pub(super) const NAME: &str = "help";

const CATEGORIES: &[(&str, &[&str])] = &[
    ("Getting started", &["init", "setup", "dashboard"]),
    ("Feature environments", &["env", "provision", "service"]),
    (
        "Working with changes",
        &["status", "diff", "fetch", "pull", "push", "merge"],
    ),
    (
        "Branch management",
        &["checkout", "connect", "disconnect", "reset", "restack"],
    ),
    ("Workspace management", &["repo", "standalone", "prune"]),
    (
        "Inspection and diagnostics",
        &["inspect", "doctor", "lint", "context"],
    ),
];

const TRACING_NOTICE: &str = "WINTER_OTEL_EXPORTER_OTLP_ENDPOINT makes a command send a trace span; 'context tracing' says what.";

/// Replaces clap's one root command list with the categorized list of commands actually discovered.
/// Commands without a category remain visible under `Commands`.
pub(super) fn categorize_root(command: clap::Command, program: &str) -> clap::Command {
    let mut listing = String::new();
    let width = command
        .get_subcommands()
        .filter(|node| !node.is_hide_set())
        .map(|node| node.get_name().len())
        .max()
        .unwrap_or_default();
    for (heading, names) in CATEGORIES {
        let commands = names
            .iter()
            .filter_map(|name| command.find_subcommand(name))
            .filter(|node| !node.is_hide_set());
        section(&mut listing, heading, width, commands);
    }
    let mut remaining: Vec<_> = command
        .get_subcommands()
        .filter(|node| !node.is_hide_set())
        .filter(|node| {
            !CATEGORIES
                .iter()
                .any(|(_, names)| names.contains(&node.get_name()))
        })
        .collect();
    remaining.sort_by_key(|node| node.get_name());
    section(&mut listing, "Commands", width, remaining.into_iter());
    let command = if listing.is_empty() {
        command
    } else {
        command.before_help(listing.trim_end().to_owned())
    };
    command
        .help_template("{about-with-newline}\n{usage-heading} {usage}\n\n{before-help}Options:\n{options}{after-help}")
        .after_help(format!(
            "Use '{program} help [command] [subcommand]' to learn about a command.\n\n{TRACING_NOTICE}"
        ))
}

fn section<'a>(
    listing: &mut String,
    heading: &str,
    width: usize,
    commands: impl Iterator<Item = &'a clap::Command>,
) {
    let mut commands = commands.peekable();
    if commands.peek().is_none() {
        return;
    }
    let _ = writeln!(listing, "{heading}:");
    for node in commands {
        let name = node.get_name();
        let description = node
            .get_about()
            .map_or_else(String::new, ToString::to_string);
        if description.is_empty() {
            let _ = writeln!(listing, "  {name}");
        } else {
            let _ = writeln!(listing, "  {name:width$}  {description}");
        }
    }
    listing.push('\n');
}

/// Lists aliases with their canonical command while leaving their own parser nodes addressable.
pub(super) fn with_aliases(
    node: clap::Command,
    aliases: impl Iterator<Item = &'static str>,
) -> clap::Command {
    let aliases: Vec<_> = aliases.collect();
    if aliases.is_empty() {
        return node;
    }
    let mut description = node.get_about().cloned().unwrap_or_default();
    if !description.to_string().is_empty() {
        description.push_str(" ");
    }
    description.push_str(&format!("[aliases: {}]", aliases.join(", ")));
    node.about(description)
}
