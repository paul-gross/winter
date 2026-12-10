//! Read-only resolution of artifact directories.

use std::path::{Path, PathBuf};

use crate::config_load;
use crate::config_model::space_dir;
use crate::files::ReadFiles;
use crate::process::Homes;
use crate::termination::{ConfigError, repr};

#[derive(Debug, thiserror::Error)]
pub enum SpaceError {
    #[error("invalid kind {} — a kind is a single name (letters, digits, '.', '_', '-'), not a path.", repr(.kind))]
    InvalidKind { kind: String },
}

#[derive(Debug)]
pub enum ResolveError {
    Kind(SpaceError),
    Config(Box<ConfigError>),
}

pub fn resolve(
    files: &dyn ReadFiles,
    cwd: &Path,
    homes: &Homes,
    kind: &str,
) -> Result<PathBuf, ResolveError> {
    check_kind(kind).map_err(ResolveError::Kind)?;
    let workspace = config_load::load(files, cwd).map_err(|e| ResolveError::Config(Box::new(e)))?;
    Ok(lexical(&space_dir(
        &workspace.config.space,
        &workspace.root,
        homes,
        kind,
    )))
}

fn check_kind(kind: &str) -> Result<(), SpaceError> {
    let mut bytes = kind.bytes();
    if bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        Ok(())
    } else {
        Err(SpaceError::InvalidKind { kind: kind.into() })
    }
}

fn lexical(path: &Path) -> PathBuf {
    path.components().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_grammar_accepts_ascii_names_and_refuses_boundaries() {
        for kind in ["A", "Z", "a", "z", "0", "9", "A0.z_9-X", "1-._"] {
            assert!(check_kind(kind).is_ok(), "{kind:?}");
        }
        for kind in ["", ".x", "_x", "-x", "/x", "x/", "x ", "x\n", "é", "xé"] {
            assert!(check_kind(kind).is_err(), "{kind:?}");
        }
    }

    #[test]
    fn lexical_removes_redundancy_without_collapsing_parent() {
        for (input, expected) in [
            ("/ws/./a//b/", "/ws/a/b"),
            ("/ws/.winter/../out", "/ws/.winter/../out"),
            ("//srv/x", "/srv/x"),
        ] {
            assert_eq!(lexical(Path::new(input)).as_os_str(), expected);
        }
    }
}
