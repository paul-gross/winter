//! The recorded reference's command line as it is spelled for Rust replay.

use std::borrow::Cow;

/// Translate the command path and the options whose meaning moved with it. Root options, including
/// options that the parser must refuse, are carried through verbatim.
pub(super) fn rust_args(args: &[String]) -> Cow<'_, [String]> {
    let start = command_start(args);
    let words: Vec<&str> = args[start..].iter().map(String::as_str).collect();
    let (path, tail): (&[&str], &[&str]) = match words.as_slice() {
        ["ws", "init", rest @ ..] if positional_slots(rest).next().is_some() => {
            (&["env", "create"], rest)
        }
        ["ws", "init", rest @ ..] => (&["setup"], rest),
        [
            "ws",
            name @ ("list" | "destroy" | "clean" | "index"),
            rest @ ..,
        ] => {
            return translated(&args[..start], &["env", name], rest.iter().copied());
        }
        [
            "ws",
            name @ ("status" | "diff" | "fetch" | "pull" | "push" | "checkout" | "connect"
            | "disconnect" | "reset" | "restack" | "prune"),
            rest @ ..,
        ] => return translated(&args[..start], &[*name], rest.iter().copied()),
        ["ws", "merge", rest @ ..] => {
            let mut slots = positional_slots(rest);
            let first = slots.next();
            if let Some(first) = first.filter(|_| slots.next().is_some()) {
                let rest = rest[..first].iter().chain(&rest[first + 1..]);
                let source = words[2 + first];
                return translated(&args[..start], &["merge"], rest.copied().chain([source]));
            }
            (&["merge"], rest)
        }
        ["ws", "update", rest @ ..] => {
            let freeze = rest
                .iter()
                .take_while(|&&word| word != "--")
                .position(|&word| word == "--freeze");
            if let Some(freeze) = freeze {
                let rest = rest[..freeze].iter().chain(&rest[freeze + 1..]);
                return translated(&args[..start], &["standalone", "freeze"], rest.copied());
            }
            (&["standalone", "update"], rest)
        }
        ["ws", name @ ("worktrees" | "fingerprint"), rest @ ..] => {
            return translated(&args[..start], &["inspect", name], rest.iter().copied());
        }
        ["ws", rest @ ..] => (&["env"], rest),
        ["env", rest @ ..] => (&["env", "export"], rest),
        // In the reference CLI this is an environment, never the cleanup command.
        ["provision", "clean", rest @ ..] => {
            let mut options = Vec::new();
            let mut patterns = vec!["clean"];
            let mut words = rest.iter().copied();
            while let Some(word) = words.next() {
                match word {
                    "--" => break,
                    "--stage" | "--name" => {
                        options.push(word);
                        let Some(value) = words.next() else {
                            // Do not let the escape below become a missing option's value.
                            return translated(&args[..start], &["provision"], options.into_iter());
                        };
                        options.push(value);
                    }
                    flag if flag.starts_with('-') && flag != "-" => options.push(flag),
                    pattern => patterns.push(pattern),
                }
            }
            return translated(
                &args[..start],
                &["provision"],
                options
                    .into_iter()
                    .chain(["--"])
                    .chain(patterns)
                    .chain(words),
            );
        }
        ["clean", rest @ ..] if dry_run(rest) => (&["provision", "clean"], rest),
        ["clean", rest @ ..] => (&["provision", "clean", "--confirm-clean"], rest),
        ["graph", rest @ ..] => (&["inspect", "dependencies"], rest),
        ["agents", rest @ ..] => (&["inspect", "agents"], rest),
        ["space", rest @ ..] => (&["inspect", "path"], rest),
        _ => return Cow::Borrowed(args),
    };
    translated(&args[..start], path, tail.iter().copied())
}

fn translated<'a, 'b>(
    prefix: &'a [String],
    path: &[&'b str],
    tail: impl Iterator<Item = &'b str>,
) -> Cow<'a, [String]> {
    Cow::Owned(
        prefix
            .iter()
            .cloned()
            .chain(path.iter().copied().chain(tail).map(str::to_owned))
            .collect(),
    )
}

/// The first command word, stepping over root option values without moving flags out of their scope.
fn command_start(args: &[String]) -> usize {
    let mut words = args.iter().enumerate();
    while let Some((index, arg)) = words.next() {
        match arg.as_str() {
            "--source-override" | "--service-orchestrator" => {
                words.next();
            }
            "--" => return index + 1,
            word if !word.starts_with('-') => return index,
            _ => {}
        }
    }
    args.len()
}

/// The positional slots of commands whose options are all flags, including literal values after `--`.
fn positional_slots<'a>(args: &'a [&str]) -> impl Iterator<Item = usize> + 'a {
    let mut literal = false;
    args.iter().enumerate().filter_map(move |(index, &word)| {
        if literal || word == "-" || !word.starts_with('-') {
            Some(index)
        } else {
            literal = word == "--";
            None
        }
    })
}

fn dry_run(args: &[&str]) -> bool {
    let mut words = args.iter().copied();
    while let Some(word) = words.next() {
        match word {
            "--stage" | "--name" => {
                words.next();
            }
            "--" => break,
            "--dry-run" => return true,
            _ => {}
        }
    }
    false
}

/// JSON fields where a command spelling is part of the recorded result.
#[derive(Clone, Copy)]
pub(super) enum Guidance {
    Doctor,
    Provision,
}

impl Guidance {
    pub(super) fn for_args(args: &[String]) -> Option<Self> {
        match args.get(command_start(args))?.as_str() {
            "doctor" => Some(Self::Doctor),
            "provision" => Some(Self::Provision),
            _ => None,
        }
    }
}

/// The full recorded remediation strings whose commands have different spellings in Rust.
pub(super) fn doctor_remediation(text: &str) -> Option<String> {
    let changes: &[(&str, &str)] = match text {
        "Run `winter ws init` to clone declared repos."
        | "Remove the stray directory and re-run `winter ws init`."
        | "Run `winter ws init` to prune stale extension symlinks."
        | "Run `winter ws init` to sync skill projections."
        | "Run `winter ws init` to sync agent copies." => {
            &[("winter ws init", "winter-workspace setup")]
        }
        "Run `winter ws init alpha` to reconcile worktrees."
        | "Run `winter ws init alpha` to record it in the registry."
        | "Run `winter ws init beta` to record it in the registry." => {
            &[("winter ws init", "winter-workspace env create")]
        }
        "Run `winter ws destroy alpha` and re-init to get a valid index, or increase envs_per_workspace in .winter/config.toml."
        | "Run `winter ws destroy beta` and re-init to get a unique index." => {
            &[("winter ws destroy", "winter-workspace env destroy")]
        }
        "Run `winter ws destroy ghost` to remove the stale registry entry, or re-run `winter ws init ghost` to recreate the env." => {
            &[
                ("winter ws destroy", "winter-workspace env destroy"),
                ("winter ws init", "winter-workspace env create"),
            ]
        }
        _ => return None,
    };
    let mut expected = text.to_owned();
    for (from, to) in changes {
        expected = expected.replace(from, to);
    }
    Some(expected)
}

/// The precondition guidance recorded in `provision/missing-environment`.
pub(super) fn provision_precondition(text: &str) -> Option<String> {
    (text == "environment aaa does not exist (expected <ROOT>/ws/aaa); run `winter ws init aaa`")
        .then(|| "environment aaa does not exist (expected <ROOT>/ws/aaa); run `winter-workspace env create aaa`".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_reference_paths_and_their_options() {
        let cases: &[(&[&str], &[&str])] = &[
            (&["ws", "init"], &["setup"]),
            (
                &["ws", "init", "--all", "--json"],
                &["setup", "--all", "--json"],
            ),
            (
                &["ws", "init", "--json", "alpha"],
                &["env", "create", "--json", "alpha"],
            ),
            (
                &["ws", "init", "--", "--all"],
                &["env", "create", "--", "--all"],
            ),
            (&["ws", "list", "--json"], &["env", "list", "--json"]),
            (
                &["ws", "destroy", "alpha", "--force"],
                &["env", "destroy", "alpha", "--force"],
            ),
            (&["ws", "clean", "alpha"], &["env", "clean", "alpha"]),
            (
                &["env", "workspace", "--resolve"],
                &["env", "export", "workspace", "--resolve"],
            ),
            (
                &["clean", "alpha", "--stage", "resource"],
                &[
                    "provision",
                    "clean",
                    "--confirm-clean",
                    "alpha",
                    "--stage",
                    "resource",
                ],
            ),
            (
                &["clean", "--name=feature.db", "alpha", "--dry-run"],
                &[
                    "provision",
                    "clean",
                    "--name=feature.db",
                    "alpha",
                    "--dry-run",
                ],
            ),
            (
                &["clean", "alpha", "--name", "--dry-run"],
                &[
                    "provision",
                    "clean",
                    "--confirm-clean",
                    "alpha",
                    "--name",
                    "--dry-run",
                ],
            ),
            (
                &["clean", "--", "--dry-run"],
                &["provision", "clean", "--confirm-clean", "--", "--dry-run"],
            ),
            (
                &["ws", "merge", "{main}", "alpha", "--json"],
                &["merge", "alpha", "--json", "{main}"],
            ),
            (
                &["ws", "merge", "--all", "main", "alpha", "--", "-beta"],
                &["merge", "--all", "alpha", "--", "-beta", "main"],
            ),
            (
                &["ws", "merge", "--standalone", "v1"],
                &["merge", "--standalone", "v1"],
            ),
            (
                &["ws", "update", "kit", "--json"],
                &["standalone", "update", "kit", "--json"],
            ),
            (
                &["ws", "update", "--force", "--freeze"],
                &["standalone", "freeze", "--force"],
            ),
            (
                &["ws", "update", "--", "--freeze"],
                &["standalone", "update", "--", "--freeze"],
            ),
            (
                &["ws", "worktrees", "--status"],
                &["inspect", "worktrees", "--status"],
            ),
            (&["ws", "fingerprint"], &["inspect", "fingerprint"]),
            (&["graph", "--json"], &["inspect", "dependencies", "--json"]),
            (&["agents", "--json"], &["inspect", "agents", "--json"]),
            (&["space", "scores"], &["inspect", "path", "scores"]),
            (&["provision", "clean"], &["provision", "--", "clean"]),
            (
                &[
                    "provision",
                    "clean",
                    "beta",
                    "--stage",
                    "data",
                    "--json",
                    "--",
                    "--name",
                ],
                &[
                    "provision",
                    "--stage",
                    "data",
                    "--json",
                    "--",
                    "clean",
                    "beta",
                    "--name",
                ],
            ),
            (
                &["provision", "ws", "env", "clean"],
                &["provision", "ws", "env", "clean"],
            ),
        ];
        for (reference, rust) in cases {
            assert_translation(reference, rust);
        }
        for command in [
            "status",
            "diff",
            "fetch",
            "pull",
            "push",
            "checkout",
            "connect",
            "disconnect",
            "reset",
            "restack",
            "prune",
        ] {
            assert_translation(&["ws", command, "--help"], &[command, "--help"]);
        }
    }

    #[test]
    fn preserves_root_flags_and_parser_faults() {
        let cases: &[(&[&str], &[&str])] = &[
            (&[], &[]),
            (
                &["-v", "-v", "ws", "index", "alpha"],
                &["-v", "-v", "env", "index", "alpha"],
            ),
            (
                &["--source-override", "env", "ws", "index", "alpha"],
                &["--source-override", "env", "env", "index", "alpha"],
            ),
            (
                &["--source-override=env", "ws", "index"],
                &["--source-override=env", "env", "index"],
            ),
            (
                &["--service-orchestrator", "X", "ws", "index", "alpha"],
                &["--service-orchestrator", "X", "env", "index", "alpha"],
            ),
            (
                &["--", "ws", "index", "alpha"],
                &["--", "env", "index", "alpha"],
            ),
            (&["--version", "--bogus"], &["--version", "--bogus"]),
            (&["ws"], &["env"]),
            (&["ws", "--help"], &["env", "--help"]),
            (&["ws", "nope"], &["env", "nope"]),
            (
                &["ws", "index", "-v", "alpha"],
                &["env", "index", "-v", "alpha"],
            ),
            (
                &["ws", "index", "--json", "--", "--json"],
                &["env", "index", "--json", "--", "--json"],
            ),
        ];
        for (reference, rust) in cases {
            assert_translation(reference, rust);
        }
    }

    fn assert_translation(reference: &[&str], rust: &[&str]) {
        let args: Vec<_> = reference.iter().map(|arg| (*arg).to_owned()).collect();
        assert_eq!(rust_args(&args).as_ref(), rust, "{reference:?}");
    }
}
