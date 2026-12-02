//! The process-compose provider's `doctor` check: the binary is on `PATH` and at least the oldest version the
//! provider drives. It reads only: the version call is the one process it starts, no instance is inspected, and
//! no file is written.

use std::cmp::Ordering;

use super::instance::{CallEnvironment, Supervisor, presence};
use crate::services::provider::{CheckStatus, DoctorCheck, Invocation};

/// The oldest process-compose the provider drives.
pub(crate) const MIN_VERSION: (u32, u32, u32) = (1, 122, 0);

/// Where process-compose is installed from.
pub(super) const INSTALL_URL: &str = "https://f1bonacc1.github.io/process-compose/installation/";

/// The one check of the provider.
pub(crate) fn doctor(call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
    let min = min_text();
    let fail = |message: String| DoctorCheck {
        name: "process-compose",
        status: CheckStatus::Fail,
        message: Some(message),
        remediation: Some(format!(
            "Install process-compose {min} or newer from {INSTALL_URL} and put it on PATH."
        )),
    };
    let check = if presence(call.snapshot, call.root, call.host).is_err() {
        fail("process-compose is not on PATH".to_owned())
    } else {
        let mut supervisor = Supervisor {
            programs: call.programs,
            environment: CallEnvironment::Base,
            diagnostics: &mut *call.diagnostics,
            root: call.root,
        };
        let version = supervisor
            .version()
            .ok()
            .and_then(|finished| read_version(&finished.stdout));
        match version {
            None => fail("could not read the process-compose version".to_owned()),
            Some(version) if at_least_min(&version) => DoctorCheck {
                name: "process-compose",
                status: CheckStatus::Pass,
                message: Some(format!("process-compose {version}")),
                remediation: None,
            },
            Some(version) => fail(format!("process-compose {version} is older than {min}")),
        }
    };
    vec![check]
}

pub(super) fn min_text() -> String {
    let (major, minor, patch) = MIN_VERSION;
    format!("{major}.{minor}.{patch}")
}

/// The version of the first line of `stdout` matching `^Version:\s*v?([0-9][0-9.]*)`, or none.
pub(crate) fn read_version(stdout: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout).lines().find_map(|line| {
        let rest = line.strip_prefix("Version:")?.trim_start();
        let rest = rest.strip_prefix('v').unwrap_or(rest);
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let version = &rest[..end];
        version
            .starts_with(|c: char| c.is_ascii_digit())
            .then(|| version.to_owned())
    })
}

/// Whether `version` is at or above [`MIN_VERSION`] in Version order, the `sort -V` order of the reference: its
/// dot-separated fields compared as numbers from the left, empty fields dropped, a version that stops short of
/// the other's fields being the lower.
pub(crate) fn at_least_min(version: &str) -> bool {
    let (major, minor, patch) = MIN_VERSION;
    let min = [u128::from(major), u128::from(minor), u128::from(patch)];
    let fields: Vec<u128> = version
        .split('.')
        .filter(|field| !field.is_empty())
        .map(|field| field.parse().unwrap_or(u128::MAX))
        .collect();
    fields.cmp(&min.to_vec()) != Ordering::Less
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Group, Program, Stdin};
    use crate::scope_env::MANAGED_NAMES;
    use crate::services::host::MemoryHost;
    use crate::services::process_compose::ProcessCompose;
    use crate::services::provider::ServiceProvider;
    use crate::services::testing::{Made, Scripted, ended};

    fn read(text: &str) -> Option<String> {
        read_version(text.as_bytes())
    }

    #[test]
    fn versions_are_read_from_the_first_matching_line() {
        assert_eq!(read("Version: v1.122.0\n").as_deref(), Some("1.122.0"));
        assert_eq!(read("Version: 1.122").as_deref(), Some("1.122"));
        assert_eq!(
            read("Commit: abc\nVersion:\tv1.5.0\nVersion: v9\n").as_deref(),
            Some("1.5.0")
        );
        assert_eq!(read("version 1.122.0"), None);
        assert_eq!(read("Version: vnext\nVersion: 2.0").as_deref(), Some("2.0"));
        assert_eq!(read(""), None);
    }

    #[test]
    fn the_order_follows_version_order() {
        for passes in ["1.122.0", "1.122.0.1", "1.123", "2", "1.122.0."] {
            assert!(at_least_min(passes), "{passes}");
        }
        for fails in ["1.121.9", "1.99.0", "1", "1.122"] {
            assert!(!at_least_min(fails), "{fails}");
        }
    }

    /// Runs the doctor of `ProcessCompose` with `process-compose` on `PATH` when `present`, the program port
    /// answering `answers`; answers the checks and the calls made.
    fn checked(
        present: bool,
        answers: Vec<std::io::Result<crate::programs::Finished>>,
    ) -> (Vec<DoctorCheck>, Vec<Made>) {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/bin/process-compose".into());
        let vars = if present { "/bin" } else { "/nowhere" };
        let snapshot = ProcessEnv::from_vars([("PATH".into(), vars.into())]);
        let programs = Scripted::answering(answers);
        let files = MemoryFiles::default();
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let checks = {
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
                host: &host,
                programs: &programs,
                interrupts: &interrupts,
                diagnostics: &mut diagnostics,
            };
            let provider: &dyn ServiceProvider = &ProcessCompose;
            provider.doctor(&mut call)
        };
        assert_eq!(err, b"");
        (checks, programs.made())
    }

    const REMEDIATION: &str = "Install process-compose 1.122.0 or newer from \
         https://f1bonacc1.github.io/process-compose/installation/ and put it on PATH.";

    fn failed(message: &str) -> DoctorCheck {
        DoctorCheck {
            name: "process-compose",
            status: CheckStatus::Fail,
            message: Some(message.to_owned()),
            remediation: Some(REMEDIATION.to_owned()),
        }
    }

    #[test]
    fn a_missing_binary_fails_without_a_call() {
        let (checks, made) = checked(false, vec![]);
        assert_eq!(checks, [failed("process-compose is not on PATH")]);
        assert_eq!(made, []);
    }

    #[test]
    fn an_unreadable_version_fails() {
        for answer in [ended(0, "no version here\n", ""), ended(1, "", "boom")] {
            let (checks, made) = checked(true, vec![answer]);
            assert_eq!(
                checks,
                [failed("could not read the process-compose version")]
            );
            assert_eq!(made.len(), 1);
        }
    }

    #[test]
    fn a_new_enough_version_passes_with_one_base_version_call() {
        let (checks, made) = checked(true, vec![ended(0, "Version: v1.122.0\n", "")]);
        assert_eq!(
            checks,
            [DoctorCheck {
                name: "process-compose",
                status: CheckStatus::Pass,
                message: Some("process-compose 1.122.0".to_owned()),
                remediation: None,
            }]
        );
        assert_eq!(
            made,
            [Made {
                program: Program::Argv,
                args: vec!["process-compose".into(), "version".into()],
                cwd: "/ws".into(),
                env: vec![],
                remove: MANAGED_NAMES.iter().map(Into::into).collect(),
                stdin: Stdin::Inherit,
                group: Group::Inherit,
                timeout: None,
                interruptible: false,
            }]
        );
    }

    #[test]
    fn an_older_version_fails_naming_both() {
        let (checks, made) = checked(true, vec![ended(0, "Version: v1.99.0\n", "")]);
        assert_eq!(
            checks,
            [failed("process-compose 1.99.0 is older than 1.122.0")]
        );
        assert_eq!(made.len(), 1);
    }
}
