//! The failures of the process-compose provider's actions.

use std::path::PathBuf;

use crate::services::provider::ProviderFailure;

/// Why a process-compose action ended; every failure exits 1.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PcFailure {
    /// The root of the scope is gone, and a removed root is never recreated.
    #[error("scope {scope}: its root {} does not exist", root.display())]
    MissingRoot { scope: String, root: PathBuf },
    /// Neither the primary nor the fallback control socket path fits the socket address limit.
    #[error(
        "scope {scope}: neither control socket path fits {limit} bytes: {} or {}; set a shorter \
         XDG_RUNTIME_DIR",
        primary.display(),
        fallback.display()
    )]
    EndpointTooLong {
        scope: String,
        primary: PathBuf,
        fallback: PathBuf,
        limit: usize,
    },
    #[error("{}: {cause}", path.display())]
    Io { path: PathBuf, cause: String },
}

impl From<PcFailure> for ProviderFailure {
    fn from(failure: PcFailure) -> Self {
        Self {
            exit: 1,
            message: failure.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::PcFailure;
    use crate::services::provider::ProviderFailure;

    #[test]
    fn a_failure_converts_to_exit_1_with_its_display() {
        let failure = PcFailure::Io {
            path: PathBuf::from("/ws/.winter/lock"),
            cause: "denied".to_owned(),
        };
        let converted = ProviderFailure::from(failure.clone());
        assert_eq!(converted.exit, 1);
        assert_eq!(converted.message, failure.to_string());
        assert_eq!(converted.message, "/ws/.winter/lock: denied");
    }

    #[test]
    fn too_long_names_both_paths_the_limit_and_the_remedy() {
        let message = PcFailure::EndpointTooLong {
            scope: "alpha".to_owned(),
            primary: PathBuf::from("/a/pc.sock"),
            fallback: PathBuf::from("/b/x.sock"),
            limit: 107,
        }
        .to_string();
        for part in ["/a/pc.sock", "/b/x.sock", "107", "XDG_RUNTIME_DIR", "alpha"] {
            assert!(message.contains(part), "{message}");
        }
    }
}
