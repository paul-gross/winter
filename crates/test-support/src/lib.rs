//! Test support for the `winter-workspace` packages: isolated trees, a process runner, fixtures, and a
//! loopback trace collector.

mod env;
mod git;
mod otlp;
mod process;
pub mod scenario;
mod stacked;
mod tree;
mod workspace;

pub use env::PinnedEnv;
pub use git::{CommitSpec, Git, GitError};
pub use otlp::{
    Answer, Collector, ReceivedExport, ReceivedRequest, ReceivedSpan, RefusedEndpoint,
    decode_export,
};
pub use process::{
    Exit, FailureKind, Invocation, InvocationFailure, Observation, StdoutFault, invoke,
    invoke_with_stdout,
};
pub use stacked::StackedEnvs;
pub use tree::{
    Found, TempTree, mode_of, modified_of, set_mode, set_modified_to, snapshot,
    snapshot_outside_git,
};
pub use workspace::{
    Workspace, WorkspaceBuilder, read_workspace_file, rooted_workspace, stand_in_git,
    workspace_git, workspace_path,
};
