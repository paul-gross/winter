//! Git as the driver runs it: the host's program, under an environment that nothing of the developer's reaches.

use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// What every git command is given, beside `PATH` and `HOME`.
const GIT_ENVIRONMENT: [(&str, &str); 4] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("LC_ALL", "C.UTF-8"),
];

/// Why no git can be run.
#[derive(Debug)]
pub(crate) enum Unavailable {
    /// `PATH` names no directory that holds an executable `git`.
    NotFound,
    /// No temporary home could be made for it.
    Home(std::io::Error),
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("PATH names no directory that holds an executable git"),
            Self::Home(error) => write!(f, "no temporary directory for the HOME of git: {error}"),
        }
    }
}

/// The git a driver command reads a repository with, and the environment it is given.
#[derive(Debug)]
pub(crate) struct Git {
    /// The directory of git.
    directory: PathBuf,
    /// The `HOME` of every command.
    home: tempfile::TempDir,
}

impl Git {
    /// Git as the first directory of `path` that is absolute and holds an executable `git` has it.
    pub(crate) fn find(path: Option<&OsStr>) -> Result<Self, Unavailable> {
        let directory = path
            .and_then(|path| {
                std::env::split_paths(path).find(|directory| {
                    directory.is_absolute() && is_executable(&directory.join("git"))
                })
            })
            .ok_or(Unavailable::NotFound)?;
        let home = tempfile::Builder::new()
            .prefix("winter-workspace-dev-git-")
            .tempdir()
            .map_err(Unavailable::Home)?;
        Ok(Self { directory, home })
    }

    /// The `HOME` of every command, removed with this value.
    pub(crate) fn home(&self) -> &Path {
        self.home.path()
    }

    /// `git -C <directory> <args>`, under the cleared environment and `extra`, reading `input` when one is
    /// given. The error names the command.
    pub(crate) fn run(
        &self,
        directory: &Path,
        args: &[&str],
        extra: &[(&str, &Path)],
        input: Option<&Path>,
    ) -> Result<Output, (String, String)> {
        let named = format!("git -C {} {}", directory.display(), args.join(" "));
        let failed = |error: std::io::Error| (named.clone(), error.to_string());
        let mut search = self.directory.clone().into_os_string();
        search.push(":/usr/bin:/bin");
        let mut command = Command::new(self.directory.join("git"));
        command
            .arg("-C")
            .arg(directory)
            .args(args)
            .env_clear()
            .env("PATH", search)
            .env("HOME", self.home.path())
            .envs(GIT_ENVIRONMENT)
            .envs(extra.iter().copied())
            .stdin(match input {
                Some(input) => Stdio::from(File::open(input).map_err(failed)?),
                None => Stdio::null(),
            });
        command.output().map_err(failed)
    }
}

/// Whether `path`, every link followed, is a file some permission lets execute.
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}
