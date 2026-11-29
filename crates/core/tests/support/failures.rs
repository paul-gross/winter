//! What a failed git operation answers, for the component tests that assert it.

use winter_workspace_core::{GitFailure, GitOperation, RepoMessage};

/// The operation of the repo error `answer` failed with.
pub fn failed_operation<T: std::fmt::Debug>(answer: Result<T, GitFailure>) -> GitOperation {
    match answer {
        Err(GitFailure::Repo(error)) => match error.message {
            RepoMessage::GitFailure { operation, .. } => operation,
            other => panic!("another message: {other:?}"),
        },
        other => panic!("no repo error: {other:?}"),
    }
}
