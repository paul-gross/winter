//! What dispatching to the service providers is handed, and how it refuses.

use std::path::PathBuf;

use super::host::ProviderHost;
use super::provider::{Backend, ServiceProvider};
use crate::config_model::Workspace;
use crate::files::ReadFiles;
use crate::process::{Interrupts, ProcessEnv};
use crate::programs::RunPrograms;

/// The providers a command may dispatch to, and what every call to one of them is built from.
pub struct DispatchPorts<'a> {
    /// At most one per [`Backend`].
    pub providers: &'a [Box<dyn ServiceProvider>],
    pub workspace: &'a Workspace,
    pub snapshot: &'a ProcessEnv,
    pub files: &'a dyn ReadFiles,
    pub host: &'a dyn ProviderHost,
    pub programs: &'a dyn RunPrograms,
    pub interrupts: &'a Interrupts,
}

/// A refusal made before any provider acts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DispatchError {
    /// A provider's configuration is under the old directory name alone.
    #[error(
        "the {} service provider is configured at {}, a layout that is no longer read; move the directory so that the file is {}",
        .backend.name(),
        .old.display(),
        .new.display()
    )]
    RemovedLayout {
        backend: Backend,
        old: PathBuf,
        new: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_layout_names_the_backend_and_both_paths_and_says_to_move_the_directory() {
        let error = DispatchError::RemovedLayout {
            backend: Backend::ProcessCompose,
            old: "/ws/.winter/config/winter-service-process-compose/config.toml".into(),
            new: "/ws/.winter/config/service-process-compose/config.toml".into(),
        };

        assert_eq!(
            error.to_string(),
            "the process-compose service provider is configured at \
             /ws/.winter/config/winter-service-process-compose/config.toml, a layout that is no longer read; \
             move the directory so that the file is /ws/.winter/config/service-process-compose/config.toml"
        );
    }
}
