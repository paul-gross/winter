//! The grant file: which workspace plugin directories the operator has trusted.
//!
//! The file is `dashboard.toml` in the launch home's Winter configuration directory. Its `[[enable]]` records are
//! compared with literal strings and never resolved, so a grant names one place and nothing a link or a rename could
//! lead to later. A file that cannot be understood grants nothing.

use std::path::Path;

use thiserror::Error;
use toml::{Table, Value};

use crate::dashboard::plugin_manifest::valid_id;
use crate::files::ReadFiles;

/// One `[[enable]]` record, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Grant {
    pub workspace: String,
    pub directory: String,
    pub id: String,
}

/// What reading the grant file found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantStatus {
    /// There is no home, or no grant file: nothing is granted.
    Absent,
    /// The file was read and its records apply.
    Read { records: usize },
    /// The file is unusable: nothing is granted.
    Malformed(GrantFault),
}

/// Why a grant file grants nothing. A name or key it carries is file text and is sanitized before it is drawn.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GrantFault {
    #[error("the file cannot be read")]
    Unreadable,
    #[error("the file is not UTF-8 text")]
    NotUtf8,
    #[error("invalid TOML near line {line}")]
    Syntax { line: usize },
    #[error("the top-level key `{key}` is not supported")]
    UnknownKey { key: String },
    #[error("`enable` must be an array of tables")]
    EnableShape,
    /// A record, by one-based position.
    #[error("enable[{index}]: {problem} `{key}`")]
    Record {
        index: usize,
        key: String,
        problem: RecordProblem,
    },
}

/// What is wrong with a key of an `[[enable]]` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RecordProblem {
    #[error("missing")]
    Missing,
    #[error("wrong type for")]
    WrongType,
    #[error("unknown key")]
    Unknown,
    #[error("relative path in")]
    Relative,
    #[error("invalid id in")]
    InvalidId,
}

const KEYS: [&str; 3] = ["workspace", "directory", "id"];

/// The grants in `file`, and what reading it found. A fault grants nothing.
pub(super) fn read(files: &dyn ReadFiles, file: Option<&Path>) -> (Vec<Grant>, GrantStatus) {
    let Some(file) = file else {
        return (Vec::new(), GrantStatus::Absent);
    };
    let bytes = match files.read(file) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return (Vec::new(), GrantStatus::Absent),
        Err(_) => return refused(GrantFault::Unreadable),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return refused(GrantFault::NotUtf8);
    };
    match parse(&text) {
        Ok(grants) => {
            let records = grants.len();
            (grants, GrantStatus::Read { records })
        }
        Err(fault) => refused(fault),
    }
}

fn refused(fault: GrantFault) -> (Vec<Grant>, GrantStatus) {
    (Vec::new(), GrantStatus::Malformed(fault))
}

fn parse(text: &str) -> Result<Vec<Grant>, GrantFault> {
    let table: Table = text
        .parse()
        .map_err(|error: toml::de::Error| GrantFault::Syntax {
            line: error.span().map_or(1, |span| {
                text[..span.start.min(text.len())].matches('\n').count() + 1
            }),
        })?;
    if let Some(key) = table.keys().find(|key| key.as_str() != "enable") {
        return Err(GrantFault::UnknownKey { key: key.clone() });
    }
    let records = match table.get("enable") {
        None => return Ok(Vec::new()),
        Some(Value::Array(records)) => records,
        Some(_) => return Err(GrantFault::EnableShape),
    };
    records
        .iter()
        .enumerate()
        .map(|(position, record)| {
            let Value::Table(record) = record else {
                return Err(GrantFault::EnableShape);
            };
            record_of(position + 1, record)
        })
        .collect()
}

fn record_of(index: usize, record: &Table) -> Result<Grant, GrantFault> {
    let fault = |key: &str, problem| GrantFault::Record {
        index,
        key: key.to_owned(),
        problem,
    };
    if let Some(key) = record.keys().find(|key| !KEYS.contains(&key.as_str())) {
        return Err(fault(key, RecordProblem::Unknown));
    }
    let string = |key: &str| match record.get(key) {
        None => Err(fault(key, RecordProblem::Missing)),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(fault(key, RecordProblem::WrongType)),
    };
    let workspace = string("workspace")?;
    let directory = string("directory")?;
    let id = string("id")?;
    for (key, path) in [("workspace", &workspace), ("directory", &directory)] {
        if !Path::new(path).is_absolute() {
            return Err(fault(key, RecordProblem::Relative));
        }
    }
    if !valid_id(&id) {
        return Err(fault("id", RecordProblem::InvalidId));
    }
    Ok(Grant {
        workspace,
        directory,
        id,
    })
}
