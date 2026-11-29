//! The variables of a scope: what a scope is, how its bands resolve, and how a command entry's value is looked
//! up.

use crate::termination::{ConfigError, EnvError};

pub(crate) mod lookup;
pub(crate) mod resolve;

/// A recorded index outside the index layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IndexFault {
    /// 0, the workspace scope's.
    #[error("it is reserved for the workspace scope")]
    Reserved,
    /// The slot after the aliases, which is never assigned.
    #[error("it is the buffer slot, which is never assigned")]
    Buffer,
    /// Below 0, or above `envs_per_workspace`.
    #[error("it is outside the index layout")]
    OutsideLayout,
}

/// The failure of the domain entry of `winter env`.
#[derive(Debug, thiserror::Error)]
pub enum EnvCommandError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    Env(Box<EnvError>),
}
