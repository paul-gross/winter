//! The env index registry of a workspace, held in its machine-local state file.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};
use std::path::Path;

use toml_edit::{DocumentMut, Item, Table, Value};

use crate::env_index::{self, Allocation, EnvIndexError};
use crate::files::{ReadFiles, WriteFiles};
use crate::termination::{ConfigError, FileCause, TomlParseError};
use crate::workspace_files::STATE_FILE;

/// The table of the state file that records one index per env name.
const TABLE: &str = "env_index";

/// The index recorded for each env name of the workspace at `root`.
///
/// Nothing at the path of the state file gives an empty registry. A path that exists and cannot be read is
/// [`ConfigError::FileRead`] with the `Io` cause, and so is a file that is not UTF-8, whose cause is of the
/// kind "invalid data" and carries the decoding error. A UTF-8 text that does not parse as TOML is
/// [`ConfigError::FileRead`] with the `Toml` cause, whatever the parser refuses it for: the parser's error is
/// carried and never read.
///
/// In a text that parses, an `env_index` that is not a table gives an empty registry. A recorded integer is
/// kept as it stands, whatever its sign or size; `true` is the index 1 and `false` the index 0; an entry with
/// any other value is left out.
pub(crate) fn read(
    files: &dyn ReadFiles,
    root: &Path,
) -> Result<BTreeMap<String, i64>, ConfigError> {
    Ok(read_in_order(files, root)?.into_iter().collect())
}

/// The registry entries of the workspace at `root` in the order the state file gives them, with exactly the
/// refusals of [`read`].
pub(crate) fn read_in_order(
    files: &dyn ReadFiles,
    root: &Path,
) -> Result<Vec<(String, i64)>, ConfigError> {
    let path = root.join(STATE_FILE);
    let bytes = files.read(&path).map_err(|error| ConfigError::FileRead {
        path: path.clone(),
        cause: FileCause::Io(error),
    })?;
    Ok(parse(&path, bytes)?.1)
}

/// Why no index is allocated in the state file.
#[derive(Debug, thiserror::Error)]
pub enum AllocateError {
    /// The registry leaves no index for the name.
    #[error(transparent)]
    Index(#[from] EnvIndexError),
    /// The state file cannot be read or replaced.
    #[error(transparent)]
    State(#[from] ConfigError),
}

/// Allocates the index of `name`, as [`env_index::allocate`] decides it, in the state file of the workspace at
/// `root`, and answers the decision.
///
/// One [`WriteFiles::update`]: the registry is read, the index decided, and the file written under one lock. A
/// recorded index leaves the file unwritten. For an alias that moves, `moved` is called with its old and new
/// index before the file is written; it is called for no other answer, and the write may still fail after it.
/// The file is edited in place: every other key, entry, and comment is kept, and an `env_index` that is an
/// inline table, or no table, becomes a standard table. The comments inside the braces of an inline table are
/// not kept.
///
/// A refusal of the decision is [`AllocateError::Index`]. A file that cannot be parsed, as [`read`] parses it,
/// is [`ConfigError::FileRead`], and a failure of the update is [`ConfigError::FileWrite`]; neither changes the
/// file.
///
/// Precondition, as for [`env_index::allocate`]: `envs_per_workspace >= aliases.len() + 2`.
pub fn allocate(
    files: &dyn WriteFiles,
    root: &Path,
    name: &str,
    aliases: &[String],
    envs_per_workspace: u32,
    moved: &mut dyn FnMut(i64, i64),
) -> Result<Allocation, AllocateError> {
    update(files, root, |path, current| {
        let (text, registry) = parse(path, current.map(<[u8]>::to_vec))?;
        let allocation = env_index::allocate(name, aliases, envs_per_workspace, &registry)?;
        let index = match allocation {
            Allocation::Recorded { .. } => return Ok((allocation, None)),
            Allocation::New { index } => index,
            Allocation::Moved { from, to } => {
                moved(from, to);
                to
            }
        };
        let replacement = edit(path, &text, |registry| record(registry, name, index))?;
        Ok((allocation, Some(replacement)))
    })
}

/// Removes `name` from the registry in the state file of the workspace at `root`, and answers the index it
/// recorded, or `None`, leaving the file unwritten, when it records none for the name.
///
/// One [`WriteFiles::update`], which edits and refuses the file as [`allocate`] does. A registry left without
/// entries stays an empty table.
pub fn release(
    files: &dyn WriteFiles,
    root: &Path,
    name: &str,
) -> Result<Option<i64>, ConfigError> {
    update(files, root, |path, current| {
        let (text, registry) = parse(path, current.map(<[u8]>::to_vec))?;
        let Some(&(_, index)) = registry.iter().find(|(other, _)| other == name) else {
            return Ok((None, None));
        };
        let replacement = edit(path, &text, |registry| {
            registry.remove(name);
        })?;
        Ok((Some(index), Some(replacement)))
    })
}

/// One locked read-modify-write of the state file of the workspace at `root`. `decide` gets the path of the
/// file and its current bytes, and answers what the caller is told and the new bytes, if the file is to change.
/// A refusal of `decide` writes nothing.
fn update<T, E: From<ConfigError>>(
    files: &dyn WriteFiles,
    root: &Path,
    mut decide: impl FnMut(&Path, Option<&[u8]>) -> Result<(T, Option<Vec<u8>>), E>,
) -> Result<T, E> {
    let path = root.join(STATE_FILE);
    let mut decided = None;
    let updated = files.update(&path, &mut |current| match decide(&path, current) {
        Ok((answer, replacement)) => {
            decided = Some(Ok(answer));
            replacement
        }
        Err(error) => {
            decided = Some(Err(error));
            None
        }
    });
    let unwritten = |cause| {
        E::from(ConfigError::FileWrite {
            path: path.clone(),
            cause,
        })
    };
    updated.map_err(unwritten)?;
    // The port runs the edit before it succeeds, so only a port that breaks that contract gets here without
    // an answer.
    decided.unwrap_or_else(|| Err(unwritten(Error::other("the file was not read"))))
}

/// The text of the state file `bytes`, `None` for a missing file, and its registry entries in file order.
fn parse(path: &Path, bytes: Option<Vec<u8>>) -> Result<(String, Vec<(String, i64)>), ConfigError> {
    let file_read = |cause: FileCause| ConfigError::FileRead {
        path: path.to_path_buf(),
        cause,
    };
    let text = String::from_utf8(bytes.unwrap_or_default())
        .map_err(|error| file_read(FileCause::Io(Error::new(ErrorKind::InvalidData, error))))?;
    let document = toml::from_str::<toml::Table>(&text)
        .map_err(|error| file_read(FileCause::Toml(TomlParseError::from(error))))?;
    let Some(toml::Value::Table(recorded)) = document.get(TABLE) else {
        return Ok((text, Vec::new()));
    };
    let entries = recorded
        .iter()
        .filter_map(|(name, value)| Some((name.clone(), index_of(value)?)))
        .collect();
    Ok((text, entries))
}

/// The state file `text` with `change` applied to its registry table, which is first made a standard table
/// when it is missing, inline, or no table. A byte-order mark is kept.
fn edit(path: &Path, text: &str, change: impl FnOnce(&mut Table)) -> Result<Vec<u8>, ConfigError> {
    let (mark, text) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let mut document = text
        .parse::<DocumentMut>()
        .map_err(|error| ConfigError::FileRead {
            path: path.to_path_buf(),
            cause: FileCause::Io(Error::new(ErrorKind::InvalidData, error)),
        })?;
    let root = document.as_table_mut();
    let item = root
        .entry(TABLE)
        .or_insert_with(|| Item::Table(Table::new()));
    // The comments around a value that is replaced by a table move to the table's header.
    let mut comments = None;
    if !item.is_table() {
        let (mut table, after) = match std::mem::take(item) {
            Item::Value(value) => {
                let after = value.decor().suffix().cloned();
                match value {
                    Value::InlineTable(inline) => (inline.into_table(), after),
                    _ => (Table::new(), after),
                }
            }
            _ => (Table::new(), None),
        };
        if let Some(after) = after {
            table.decor_mut().set_suffix(after);
        }
        *item = Item::Table(table);
        if let Some(mut key) = root.key_mut(TABLE) {
            comments = key
                .leaf_decor()
                .prefix()
                .filter(|prefix| prefix.as_str() != Some(""))
                .cloned();
            key.leaf_decor_mut().clear();
        }
    }
    if let Some(table) = root.get_mut(TABLE).and_then(Item::as_table_mut) {
        if let Some(comments) = comments {
            table.decor_mut().set_prefix(comments);
        }
        change(table);
        // An empty table that is implicit or dotted would not be written at all.
        if table.is_empty() {
            table.set_implicit(false);
            table.set_dotted(false);
        }
    }
    Ok(format!("{mark}{document}").into_bytes())
}

/// Records `index` for `name` in `registry`: in the place of its entry, with the entry's comments, or last.
fn record(registry: &mut Table, name: &str, index: i64) {
    let mut value = Value::from(index);
    match registry.get_mut(name) {
        Some(Item::Value(recorded)) => {
            *value.decor_mut() = recorded.decor().clone();
            *recorded = value;
        }
        _ => {
            registry.insert(name, Item::Value(value));
        }
    }
}

/// The index a value of the registry table records, if it records one.
fn index_of(value: &toml::Value) -> Option<i64> {
    match value {
        toml::Value::Integer(index) => Some(*index),
        toml::Value::Boolean(flag) => Some(i64::from(*flag)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::string::FromUtf8Error;

    use super::*;
    use crate::files::{Edit, MemoryFiles};

    const STATE: &str = "/ws/.winter/state.toml";

    fn registry_of(state: &[u8]) -> Result<BTreeMap<String, i64>, ConfigError> {
        let files = MemoryFiles::default().with(STATE, state);
        read(&files, Path::new("/ws"))
    }

    fn entries(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
        pairs
            .iter()
            .map(|(name, index)| ((*name).to_owned(), *index))
            .collect()
    }

    #[test]
    fn every_integer_entry_is_read_as_recorded() {
        let registry = registry_of(
            b"[env_index]\nalpha = 1\nfeature-x = 14\nbelow = -3\nzero = 0\nfar = 5000000000\n",
        )
        .expect("a registry");

        assert_eq!(
            registry,
            entries(&[
                ("alpha", 1),
                ("feature-x", 14),
                ("below", -3),
                ("zero", 0),
                ("far", 5_000_000_000),
            ])
        );
    }

    fn pairs(state: &[u8]) -> Result<Vec<(String, i64)>, ConfigError> {
        let files = MemoryFiles::default().with(STATE, state);
        read_in_order(&files, Path::new("/ws"))
    }

    #[test]
    fn the_entries_come_back_in_the_order_of_the_file() {
        let registry = pairs(b"[env_index]\nzeta = 3\nalpha = 1\nskipped = \"x\"\nmid = 2\n")
            .expect("entries");

        assert_eq!(
            registry,
            vec![
                ("zeta".to_owned(), 3),
                ("alpha".to_owned(), 1),
                ("mid".to_owned(), 2)
            ]
        );
    }

    #[test]
    fn in_order_a_missing_file_is_empty_and_a_bad_file_names_itself() {
        assert!(
            read_in_order(&MemoryFiles::default(), Path::new("/ws"))
                .expect("entries")
                .is_empty()
        );
        for bytes in [&b"[env_index\n"[..], &[0xff, 0xfe][..]] {
            let error = pairs(bytes).expect_err("a refusal");
            assert!(
                matches!(&error, ConfigError::FileRead { path, .. } if path == Path::new(STATE)),
                "{error:?}"
            );
        }
    }

    /// A port over a missing state file whose every update fails after the edit.
    struct Unwritable;

    impl WriteFiles for Unwritable {
        fn symlink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn rename_new(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn exchange(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> std::io::Result<()> {
            unreachable!()
        }
        fn writable_mode(&self, _: &Path) -> std::io::Result<u32> {
            unreachable!()
        }
        fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
            unreachable!("the registry only updates its file")
        }

        fn remove(&self, _: &Path) -> std::io::Result<()> {
            unreachable!("the registry only updates its file")
        }

        fn remove_empty_dir(&self, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn update(&self, _: &Path, edit: &mut Edit<'_>) -> std::io::Result<bool> {
            edit(None);
            Err(Error::from(ErrorKind::PermissionDenied))
        }
    }

    #[test]
    fn a_failed_update_is_a_file_write_error_naming_the_state_file() {
        let write_failed = |error: &ConfigError| {
            matches!(
                error,
                ConfigError::FileWrite { path, cause }
                    if path == Path::new(STATE) && cause.kind() == ErrorKind::PermissionDenied
            )
        };

        let allocated = allocate(&Unwritable, Path::new("/ws"), "x", &[], 8, &mut |_, _| {});
        let released = release(&Unwritable, Path::new("/ws"), "x");

        assert!(
            matches!(&allocated, Err(AllocateError::State(error)) if write_failed(error)),
            "{allocated:?}"
        );
        assert!(
            matches!(&released, Err(error) if write_failed(error)),
            "{released:?}"
        );
    }

    #[test]
    fn a_missing_file_is_an_empty_registry() {
        let registry = read(&MemoryFiles::default(), Path::new("/ws")).expect("a registry");

        assert!(registry.is_empty());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_a_file_read_error_with_the_io_cause() {
        let files = MemoryFiles::default().unreadable(STATE, ErrorKind::PermissionDenied);

        let error = read(&files, Path::new("/ws")).expect_err("a refusal");

        assert!(
            matches!(
                &error,
                ConfigError::FileRead { path, cause: FileCause::Io(cause) }
                    if path == Path::new(STATE) && cause.kind() == ErrorKind::PermissionDenied
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_file_that_is_not_utf_8_is_a_file_read_error_with_an_invalid_data_cause() {
        let error = registry_of(&[0xff, 0xfe]).expect_err("a refusal");

        let ConfigError::FileRead {
            path,
            cause: FileCause::Io(cause),
        } = &error
        else {
            panic!("expected a file read error with the Io cause, got {error:?}");
        };
        assert_eq!(path, Path::new(STATE));
        assert_eq!(cause.kind(), ErrorKind::InvalidData);
        let decoding = cause
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<FromUtf8Error>())
            .expect("the decoding error");
        assert_eq!(decoding.utf8_error().valid_up_to(), 0);
    }

    #[test]
    fn a_text_that_does_not_parse_as_toml_is_a_file_read_error_with_the_toml_cause() {
        let texts: [(&str, &str); 9] = [
            ("a table header left open", "[env_index\nalpha = 1\n"),
            (
                "a syntax error before the entry asked for",
                "[env_index\nfeature-x = 15\n",
            ),
            (
                "a key given twice in the registry table",
                "[env_index]\nfeature-x = 14\nfeature-x = 15\n",
            ),
            (
                "a key given twice in an inline table",
                "env_index = { feature-x = 14, feature-x = 15 }\n",
            ),
            (
                "a key given twice above the first table header",
                "a = 1\na = 2\n\n[env_index]\nfeature-x = 15\n",
            ),
            (
                "a table header given twice",
                "[env_index]\nfeature-x = 15\n\n[env_index]\nfeature-x = 16\n",
            ),
            (
                "a child table header over a key that holds a value",
                "[env_index]\nfeature-x = 15\n\n[env_index.feature-x]\n",
            ),
            (
                "a dotted key over a key that holds a value",
                "[env_index]\na = 1\na.b = 2\n",
            ),
            (
                "a dotted key given twice",
                "[env_index]\na.b = 1\na.b = 2\n",
            ),
        ];

        for (case, text) in texts {
            let error = registry_of(text.as_bytes()).expect_err(case);

            assert!(
                matches!(
                    &error,
                    ConfigError::FileRead { path, cause: FileCause::Toml(_) }
                        if path == Path::new(STATE)
                ),
                "{case}: {error:?}"
            );
        }
    }

    #[test]
    fn a_boolean_entry_is_the_index_one_or_zero_and_any_other_non_integer_is_left_out() {
        let registry = registry_of(
            b"[env_index]\nkept = 7\ntext = \"8\"\nflag = true\nreal = 9.0\nlist = [1]\n",
        )
        .expect("a registry");

        assert_eq!(registry, entries(&[("kept", 7), ("flag", 1)]));
    }

    #[test]
    fn a_false_entry_is_the_index_zero() {
        let registry = registry_of(b"[env_index]\non = true\noff = false\n").expect("a registry");

        assert_eq!(registry, entries(&[("on", 1), ("off", 0)]));
    }

    #[test]
    fn an_env_index_that_is_not_a_table_is_an_empty_registry() {
        assert!(
            registry_of(b"env_index = 3\n")
                .expect("a registry")
                .is_empty()
        );
        assert!(registry_of(b"other = 1\n").expect("a registry").is_empty());
    }

    #[test]
    fn other_top_level_keys_do_not_reach_the_registry() {
        let registry = registry_of(b"note = 5\n\n[env_index]\nalpha = 1\n\n[more]\nbeta = 2\n")
            .expect("a registry");

        assert_eq!(registry, entries(&[("alpha", 1)]));
    }
}
