//! The results the providers own, read as doctor results.

use crate::checks::ProbeResult;
use crate::diagnostics::Diagnostics;
use crate::services::dispatch::DispatchPorts;
use crate::services::{self, SourcedCheck};

/// One result per check of `services::doctor_checks`, in the order it returns them: the source, name, status,
/// and remediation as given, and a message that is `None` read as `""`.
pub(super) fn providers(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
) -> Vec<ProbeResult> {
    services::doctor_checks(ports, diagnostics)
        .into_iter()
        .map(result)
        .collect()
}

fn result(sourced: SourcedCheck) -> ProbeResult {
    ProbeResult {
        source: sourced.source.to_owned(),
        name: sourced.check.name.to_owned(),
        status: sourced.check.status,
        message: sourced.check.message.unwrap_or_default(),
        remediation: sourced.check.remediation,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{providers, result};
    use crate::checks::{CheckStatus, ProbeResult};
    use crate::config_load;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::services::dispatch::DispatchPorts;
    use crate::services::host::MemoryHost;
    use crate::services::provider::DoctorCheck;
    use crate::services::{SourcedCheck, builtin};

    /// A host with no program on it: every start fails.
    struct NoPrograms;
    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> std::io::Result<Finished> {
            Err(std::io::ErrorKind::NotFound.into())
        }
    }

    fn results(files: &MemoryFiles) -> Vec<ProbeResult> {
        let workspace = config_load::load(files, Path::new("/ws")).expect("a workspace");
        let all = builtin();
        let snapshot = ProcessEnv::from_vars([]);
        let host = MemoryHost::default();
        let interrupts = Interrupts::new();
        let ports = DispatchPorts {
            providers: &all,
            workspace: &workspace,
            snapshot: &snapshot,
            files,
            host: &host,
            programs: &NoPrograms,
            interrupts: &interrupts,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        providers(&ports, &mut diagnostics)
    }

    #[test]
    fn no_provider_configuration_gives_the_one_services_row_with_its_remediation() {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");

        let results = results(&files);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, "services");
        assert_eq!(results[0].name, "providers");
        assert_eq!(results[0].status, CheckStatus::Warn);
        assert_eq!(results[0].message, "no service provider is active");
        assert!(
            results[0]
                .remediation
                .as_deref()
                .is_some_and(|text| text.contains("/ws/.winter/config/service-tmux/config.toml"))
        );
    }

    #[test]
    fn a_malformed_provider_configuration_gives_its_failed_configuration_first() {
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"")
            .with("/ws/.winter/config/service-tmux/config.toml", b"not [valid");

        let results = results(&files);

        assert_eq!(results[0].source, "service-tmux");
        assert_eq!(results[0].name, "configuration");
        assert_eq!(results[0].status, CheckStatus::Fail);
        assert_eq!(
            results[0].remediation.as_deref(),
            Some("correct /ws/.winter/config/service-tmux/config.toml")
        );
    }

    #[test]
    fn a_check_with_no_message_has_an_empty_message_and_the_rest_as_given() {
        let sourced = SourcedCheck {
            source: "service-tmux",
            check: DoctorCheck {
                name: "version",
                status: CheckStatus::Pass,
                message: None,
                remediation: Some("fix".to_owned()),
            },
        };

        assert_eq!(
            result(sourced),
            ProbeResult {
                source: "service-tmux".to_owned(),
                name: "version".to_owned(),
                status: CheckStatus::Pass,
                message: String::new(),
                remediation: Some("fix".to_owned()),
            }
        );
    }
}
