//! The development driver of the repository. Its one entry is [`main_with`]; the binary target only calls it.

pub mod architecture;
pub mod bless;
pub mod dist;
mod fmt;
mod gate;
mod git;
mod notes;
pub mod notices;
mod release;
pub mod smoke;
mod step;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

pub use fmt::format_files;
pub use gate::{Gate, plan};
pub use step::{STEP_DEADLINE, Step, run_steps};

const USAGE: &str = "usage: cargo dev gate slice | cargo dev gate full | cargo dev fmt | cargo dev notes check | cargo dev notes cut <X.Y.Z> | cargo dev notes owed <base> <head> | cargo dev notices | cargo dev notices check | cargo dev release check <tag> | cargo dev release verify <tag> | cargo dev release body <tag> | cargo dev release smoke <dir> <target> <tag> | cargo dev dist check | cargo dev dist build | cargo dev dist smoke | cargo dev bless <scenario id>...";

/// The directory of the recorded scenarios, under the repository root.
pub(crate) const SCENARIOS: &str = "scenarios";

/// Runs the driver command that `args` names and returns the process exit code.
///
/// `env` looks up one variable of the driver's environment and `root` is the repository root. The commands
/// are `gate slice`, `gate full`, `fmt`, `notices`, `notices check`, `dist check`, and `dist build`; each answers 0 when every step it ran passed and 1 otherwise.
/// `notices` rewrites `THIRD-PARTY-NOTICES.md` and `notices check` checks it, as [`notices`] describes.
/// `bless`, with the arguments after it, is [`bless::run`] over the scenarios of the repository.
/// `notes check` returns 1 for invalid change notes and 0 otherwise. `notes owed <base> <head>` returns 1 for
/// each change note the commits between the two revisions owe and for any released note they alter, and 0 otherwise.
/// `notes cut <X.Y.Z>` files the pending notes under that stable version and writes its `CHANGELOG.md` section; it
/// returns 1, having moved nothing, for another kind of version or invalid notes.
/// `release check <tag>` returns 1 for a tag that may not be released and 0 otherwise.
/// `release verify <tag>` returns 1 for a published release that fails a check; otherwise it returns 0 and writes
/// the SHA-256 digest of each target's archive to stdout.
/// `release body <tag>` puts the install instructions on the page of a published release and returns 1 when it cannot.
/// `release smoke <dir> <target> <tag>` judges the staged package of `target` in `<dir>` as the installer would and
/// runs its executable natively, returning 1 for any failure; `dist smoke` does the same for the package `dist build`
/// left, the host's target, and the tag of the workspace version.
/// Arguments that name no command the driver has are unknown and answer 2.
pub fn main_with(args: &[OsString], env: &dyn Fn(&str) -> Option<OsString>, root: &Path) -> u8 {
    main_to(args, env, root, &mut std::io::stderr())
}

/// [`main_with`], writing what the driver itself reports to `err`.
fn main_to(
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    root: &Path,
    err: &mut dyn Write,
) -> u8 {
    if let Some((command, rest)) = args.split_first()
        && command == "bless"
    {
        return bless::run(rest, env, root, err);
    }
    if let [notes, owed, base, head] = args
        && notes == "notes"
        && owed == "owed"
    {
        return match notes::owed(root, base, head) {
            Ok(failures) => {
                for failure in &failures {
                    let _ = writeln!(err, "{failure}");
                }
                u8::from(!failures.is_empty())
            }
            Err(e) => {
                let _ = writeln!(err, "notes-owed: {e}");
                1
            }
        };
    }
    let words: Vec<Option<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    let command = match words.as_slice() {
        [Some("notes"), Some("check")] => return notes::check(root, err),
        [Some("notes"), Some("cut"), Some(version)] => {
            return match notes::cut(root, version, env("PATH").as_deref()) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(err, "{e}");
                    1
                }
            };
        }
        [Some("gate"), Some("slice")] => Command::Gate(Gate::Slice),
        [Some("gate"), Some("full")] => Command::Gate(Gate::Full),
        [Some("fmt")] => Command::Format,
        [Some("notices")] => Command::Notices,
        [Some("notices"), Some("check")] => Command::NoticesCheck,
        [Some("release"), Some("check"), Some(tag)] => Command::ReleaseCheck(tag),
        [Some("release"), Some("verify"), Some(tag)] => Command::ReleaseVerify(tag),
        [Some("release"), Some("body"), Some(tag)] => Command::ReleaseBody(tag),
        [
            Some("release"),
            Some("smoke"),
            Some(dir),
            Some(target),
            Some(tag),
        ] => {
            return smoke::release(Path::new(dir), target, tag, env, err);
        }
        [Some("dist"), Some("smoke")] => return smoke::dist(root, env, err),
        [Some("dist"), Some("check")] => Command::DistCheck,
        [Some("dist"), Some("build")] => Command::DistBuild,
        _ => {
            let _ = writeln!(err, "{USAGE}");
            return 2;
        }
    };

    let Some(cargo) = env("CARGO").map(PathBuf::from) else {
        let _ = writeln!(
            err,
            "the CARGO environment variable is not set; run the driver through `cargo dev`"
        );
        return 1;
    };

    step::watch_interrupts();
    match command {
        Command::Gate(gate) => {
            run_steps(gate.name(), &plan(gate, &cargo, root), STEP_DEADLINE, err)
        }
        Command::Format => {
            let format = fmt::step(&cargo, root, false);
            match step::run_step(&format, STEP_DEADLINE, err) {
                step::Outcome::Passed => 0,
                step::Outcome::Failed | step::Outcome::Interrupted => 1,
            }
        }
        Command::Notices => match notices::write(root, STEP_DEADLINE, err) {
            Ok(()) => {
                let _ = writeln!(err, "notices: ok");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "notices: failed: {e}");
                1
            }
        },
        Command::NoticesCheck => {
            let errors = notices::check(&cargo, root, STEP_DEADLINE, err);
            for e in &errors {
                let _ = writeln!(err, "notices check: {e}");
            }
            if errors.is_empty() {
                let _ = writeln!(err, "notices check: ok");
                0
            } else {
                let _ = writeln!(err, "notices check: failed");
                1
            }
        }
        Command::ReleaseCheck(tag) => release::check(tag, &cargo, env, root, err),
        Command::ReleaseVerify(tag) => {
            release::verify(tag, &cargo, env, root, &mut std::io::stdout(), err)
        }
        Command::ReleaseBody(tag) => release::body(tag, &cargo, env, root, err),
        Command::DistCheck => report("dist check", dist::check(root, STEP_DEADLINE, err), err),
        Command::DistBuild => {
            let target = match dist::host_target(std::env::consts::OS, std::env::consts::ARCH) {
                Ok(target) => target,
                Err(e) => return report("dist build", vec![e], err),
            };
            report(
                "dist build",
                dist::build(root, target, env, STEP_DEADLINE, err),
                err,
            )
        }
    }
}

/// Writes each of `errors` and the closing `<command>: ok` or `<command>: failed` line; answers the exit code.
fn report(command: &str, errors: Vec<String>, err: &mut dyn Write) -> u8 {
    for e in &errors {
        let _ = writeln!(err, "{command}: {e}");
    }
    if errors.is_empty() {
        let _ = writeln!(err, "{command}: ok");
        0
    } else {
        let _ = writeln!(err, "{command}: failed");
        1
    }
}

enum Command<'a> {
    Gate(Gate),
    Format,
    Notices,
    NoticesCheck,
    ReleaseCheck(&'a str),
    ReleaseVerify(&'a str),
    ReleaseBody(&'a str),
    DistCheck,
    DistBuild,
}

/// Scratch directories for the driver's unit tests.
#[cfg(test)]
mod scratch {
    use super::*;

    /// A directory of its own under the system's temporary directory, removed when dropped.
    pub(crate) struct Scratch(PathBuf);

    impl Scratch {
        /// `label` tells the directories of one test run apart; each test passes its own.
        pub(crate) fn new(label: &str) -> Self {
            let name = format!("winter-workspace-dev-{}-{label}", std::process::id());
            let path = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    fn no_environment(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn arguments_that_name_no_command_are_unknown() {
        let root = Path::new("/nowhere");

        for unknown in [
            &[][..],
            &["gate"],
            &["gate", "nope"],
            &["gate", "slice", "more"],
            &["fmt", "--check"],
            &["notes"],
            &["notes", "check", "extra"],
            &["notes", "owed"],
            &["notes", "owed", "main"],
            &["notes", "owed", "main", "HEAD", "more"],
            &["notes", "cut"],
            &["notes", "cut", "1.2.3", "extra"],
            &["notices", "write"],
            &["notices", "check", "more"],
            &["release", "check"],
            &["release", "check", "v0.1.0", "more"],
            &["release", "verify"],
            &["release", "verify", "v0.1.0", "more"],
            &["release", "body"],
            &["release", "body", "v0.1.0", "more"],
            &["dist"],
            &["dist", "check", "more"],
            &["dist", "publish"],
            &["dist", "smoke", "more"],
            &["release", "smoke"],
            &["release", "smoke", "dir", "target"],
            &["release", "smoke", "dir", "target", "v0.1.0", "more"],
            &["blessed"],
        ] {
            let mut err = Vec::new();

            let code = main_to(&args(unknown), &no_environment, root, &mut err);

            assert_eq!(code, 2, "{unknown:?}");
            assert_eq!(String::from_utf8(err).unwrap(), format!("{USAGE}\n"));
        }
    }

    #[test]
    fn a_command_without_the_cargo_variable_fails_and_names_it() {
        let root = Path::new("/nowhere");

        for command in [
            &["gate", "slice"][..],
            &["gate", "full"],
            &["fmt"],
            &["notices"],
            &["notices", "check"],
            &["release", "check", "v0.1.0"],
            &["release", "verify", "v0.1.0"],
            &["release", "body", "v0.1.0"],
            &["dist", "check"],
            &["dist", "build"],
        ] {
            let mut err = Vec::new();

            let code = main_to(&args(command), &no_environment, root, &mut err);

            assert_eq!(code, 1, "{command:?}");
            assert!(String::from_utf8(err).unwrap().contains("CARGO"));
        }
    }

    #[test]
    fn main_with_reads_cargo_through_the_lookup_it_is_given() {
        let root = Path::new("/nowhere");

        assert_eq!(
            main_with(&args(&["gate", "slice"]), &no_environment, root),
            1
        );
        assert_eq!(
            main_with(&args(&["gate", "nope"]), &no_environment, root),
            2
        );
    }
}
