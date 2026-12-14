//! Naming, serializing, writing, and pruning the copies of agents in the harness agent directories.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use super::{HARNESSES, PassOutcome, RetractOutcome, agents_dir};
use crate::agent_models::canonical::{
    ParseError, SourceError, agents_root, candidate_files, read_agent,
};
use crate::agent_models::native::{NativeAgent, PermissionLoss, project};
use crate::agent_models::tiers::TierTable;
use crate::agent_models::yaml::{YamlDate, YamlTimestamp, YamlValue, plain_is_string};
use crate::config_model::{Vendor, Workspace};
use crate::extensions::{Extension, ExtensionManifest};
use crate::files::{ReadFiles, WriteFiles};
use crate::init_events::{Action, Emit, InitEvent};
use crate::termination::Termination;

/// Projects every agent of the extension `e` onto the three harnesses under the workspace root, then prunes
/// the copies of `m.prefix` this pass did not write, each event with `e` as its repo.
///
/// An agent that fails to parse or render is a warning event and gets no copy, so the prune removes its
/// earlier ones; a tool restriction a harness cannot hold is a warning event and the agent is still projected.
/// No agent root prunes every owned copy. A file that cannot be read, is not UTF-8, or holds a value that
/// cannot be built, and a write that fails, end the pass `Failed` with a `RepoError` and no prune; so does an
/// `agents_dir` that is not a string. A prune that fails is `Failed`, and the later harnesses are not pruned.
/// Only a refusal of `emit` ends it otherwise.
pub(crate) fn project_agents(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    workspace: &Workspace,
    e: &Extension,
    m: &ExtensionManifest,
    emit: &mut Emit<'_>,
) -> Result<PassOutcome, Termination> {
    let failed = |emit: &mut Emit<'_>, error: String| {
        emit(InitEvent::RepoError {
            repo: e.name.clone(),
            error,
        })?;
        Ok(PassOutcome::Failed)
    };
    let report = |emit: &mut Emit<'_>, action: Action, location: String, detail: String| {
        emit(InitEvent::RepoAction {
            repo: e.name.clone(),
            location,
            action,
            detail,
        })
    };
    let root = match agents_root(files, e, m) {
        Ok(root) => root,
        Err(error) => return failed(emit, error.to_string()),
    };
    let mut live: [HashSet<String>; 3] = Default::default();
    if let Some(root) = root {
        let tiers = TierTable::build(&workspace.config.model_tiers);
        let overrides = &workspace.config.agent_model_overrides;
        for source in candidate_files(files, &root) {
            let agent = match read_agent(files, &source) {
                Ok(agent) => agent,
                Err(
                    error @ (SourceError::Read(_)
                    | SourceError::NotUtf8
                    | SourceError::Parse(ParseError::Unbuildable { .. })),
                ) => return failed(emit, at_path(&source, &error)),
                Err(SourceError::Parse(error)) => {
                    report(
                        emit,
                        Action::AgentParseWarning,
                        source.display().to_string(),
                        error.to_string(),
                    )?;
                    continue;
                }
            };
            let mut losses = Vec::new();
            let rendered = project(&agent, &tiers, overrides, &mut |loss| losses.push(loss));
            for loss in &losses {
                report(emit, Action::AgentRenderWarning, String::new(), lost(loss))?;
            }
            let natives = match rendered {
                Ok(natives) => natives,
                Err(error) => {
                    report(
                        emit,
                        Action::AgentRenderWarning,
                        source.display().to_string(),
                        error.to_string(),
                    )?;
                    continue;
                }
            };
            for native in &natives {
                let dir = workspace.root.join(agents_dir(native.vendor));
                if let Err(error) = writer.create_dir_all(&dir) {
                    return failed(emit, at_path(&dir, &error));
                }
                let name = file_name(&m.prefix, native);
                let path = dir.join(&name);
                match write(files, writer, &path, &serialize(native)) {
                    Ok(Some(action)) => {
                        report(emit, action, path.display().to_string(), String::new())?
                    }
                    Ok(None) => {}
                    Err(error) => return failed(emit, at_path(&path, &error)),
                }
                live[harness_index(native.vendor)].insert(name);
            }
        }
    }
    for vendor in HARNESSES {
        let dir = workspace.root.join(agents_dir(vendor));
        let pruned = prune(files, writer, &dir, &m.prefix, &live[harness_index(vendor)]);
        for path in &pruned.removed {
            report(
                emit,
                Action::AgentRemoved,
                path.display().to_string(),
                String::new(),
            )?;
        }
        match pruned.stopped {
            Some(PruneError::List(error)) => return failed(emit, at_path(&dir, &error)),
            Some(PruneError::Remove(path, error)) => return failed(emit, at_path(&path, &error)),
            None => {}
        }
    }
    Ok(PassOutcome::Done)
}

/// The position of `vendor` in [`HARNESSES`].
fn harness_index(vendor: Vendor) -> usize {
    match vendor {
        Vendor::Claude => 0,
        Vendor::Codex => 1,
        Vendor::Opencode => 2,
    }
}

/// The detail of a tool restriction a harness cannot hold.
fn lost(loss: &PermissionLoss) -> String {
    let (harness, key) = match loss.vendor {
        Vendor::Claude => ("claude", "tools"),
        Vendor::Codex => ("codex", "sandbox_mode"),
        Vendor::Opencode => ("opencode", "permission"),
    };
    format!(
        "agent {}: `tools` has no {harness} equivalent and is dropped; set `{harness}.{key}` to restrict it",
        loss.agent
    )
}

/// A failure at `path`, in the form `<path> — <cause>`.
fn at_path(path: &Path, cause: &dyn std::fmt::Display) -> String {
    format!("{} — {cause}", path.display())
}

/// What a write did to a copy, `None` when it left the file as it was.
pub(crate) type Written = Option<Action>;

/// Writes `bytes` to the copy at `path`, and tells what became of it.
///
/// A symbolic link, dangling included, is replaced by the file and never followed. A file with equal bytes is
/// left alone. A file that cannot be read but can be opened for writing is replaced and keeps its mode.
pub(crate) fn write(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    path: &Path,
    bytes: &[u8],
) -> io::Result<Written> {
    if files.read_link(path)?.is_some() {
        writer.replace(path, None, bytes)?;
        return Ok(Some(Action::AgentUpdated));
    }
    if files.is_dir(path) {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "a directory is at the path of the agent copy",
        ));
    }
    match files.read(path) {
        Ok(Some(current)) if current == bytes => Ok(None),
        Ok(Some(_)) => {
            writer.update(path, &mut |_| Some(bytes.to_vec()))?;
            Ok(Some(Action::AgentUpdated))
        }
        Ok(None) => {
            writer.update(path, &mut |_| Some(bytes.to_vec()))?;
            Ok(Some(Action::AgentCreated))
        }
        Err(_) => {
            let mode = writer.writable_mode(path)?;
            writer.replace(path, Some(mode), bytes)?;
            Ok(Some(Action::AgentUpdated))
        }
    }
}

/// Why a prune stopped.
#[derive(Debug)]
pub(crate) enum PruneError {
    /// The directory cannot be listed.
    List(io::Error),
    /// The entry at the path cannot be removed.
    Remove(PathBuf, io::Error),
}

/// What a prune removed, and what stopped it.
#[derive(Debug)]
pub(crate) struct Pruned {
    pub(crate) removed: Vec<PathBuf>,
    pub(crate) stopped: Option<PruneError>,
}

/// Removes from `dir` each file or symbolic link named `<prefix>-…` that is not in `live`, in the order of
/// their names. A directory is never removed, and no directory is nothing to prune.
pub(crate) fn prune(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    dir: &Path,
    prefix: &str,
    live: &HashSet<String>,
) -> Pruned {
    let mut pruned = Pruned {
        removed: Vec::new(),
        stopped: None,
    };
    if !files.is_dir(dir) {
        return pruned;
    }
    let mut names = match files.entries(dir) {
        Ok(names) => names,
        Err(error) => {
            pruned.stopped = Some(PruneError::List(error));
            return pruned;
        }
    };
    names.sort();
    let owned = format!("{prefix}-");
    for name in names {
        if !name.as_encoded_bytes().starts_with(owned.as_bytes())
            || name.to_str().is_some_and(|name| live.contains(name))
        {
            continue;
        }
        let path = dir.join(&name);
        let link = files.read_link(&path).is_ok_and(|target| target.is_some());
        if !link && !files.is_file(&path) {
            continue;
        }
        if let Err(error) = writer.remove(&path) {
            pruned.stopped = Some(PruneError::Remove(path, error));
            return pruned;
        }
        pruned.removed.push(path);
    }
    pruned
}

/// Removes every copy `prefix` owns from each harness's agent directory under `root`, each removal an
/// `AgentRemoved` of `owner`.
pub(crate) fn retract_agents(
    files: &dyn ReadFiles,
    writer: &dyn WriteFiles,
    root: &Path,
    owner: &str,
    prefix: &str,
    emit: &mut Emit<'_>,
) -> Result<RetractOutcome, Termination> {
    for vendor in HARNESSES {
        let dir = root.join(agents_dir(vendor));
        let pruned = prune(files, writer, &dir, prefix, &HashSet::new());
        for path in &pruned.removed {
            emit(InitEvent::RepoAction {
                repo: owner.to_owned(),
                location: path.display().to_string(),
                action: Action::AgentRemoved,
                detail: String::new(),
            })?;
        }
        match pruned.stopped {
            Some(PruneError::List(_)) => return Ok(RetractOutcome::Failed),
            Some(PruneError::Remove(..)) => return Ok(RetractOutcome::Stopped),
            None => {}
        }
    }
    Ok(RetractOutcome::Done)
}

/// The extension of a harness's agent copy.
pub(crate) fn suffix(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude | Vendor::Opencode => ".md",
        Vendor::Codex => ".toml",
    }
}

/// The file name of an agent's copy: `<prefix>-<name><suffix>`, the agent's resolved name and never the stem
/// of its source file.
pub(crate) fn file_name(prefix: &str, native: &NativeAgent) -> String {
    format!("{prefix}-{}{}", native.file_stem, suffix(native.vendor))
}

/// The bytes of one copy, as UTF-8.
///
/// A Claude or OpenCode copy is the fields as a block-style YAML mapping between two `---` lines, then a
/// blank line and the body when the body is not empty. A Codex copy is the fields as a TOML document; a field
/// TOML cannot hold is left out, and `native` builds no Codex agent that has one.
pub(crate) fn serialize(native: &NativeAgent) -> Vec<u8> {
    if native.vendor == Vendor::Codex {
        let mut table = toml::Table::new();
        for (key, value) in &native.fields {
            if let (YamlValue::String(key), Some(value)) = (key, toml_value(value)) {
                table.insert(key.clone(), value);
            }
        }
        return table.to_string().into_bytes();
    }
    let mut text = String::from("---\n");
    if native.fields.is_empty() {
        text.push_str("{}\n");
    }
    for (key, value) in &native.fields {
        entry(&mut text, key, value, 0);
    }
    text.push_str("---\n");
    if let Some(body) = native.body.as_deref().filter(|body| !body.is_empty()) {
        text.push('\n');
        text.push_str(body);
    }
    text.into_bytes()
}

/// The longest key, in characters as written, that the YAML reader takes without a `?` before it.
const IMPLICIT_KEY_LIMIT: usize = 1024;

fn pad(out: &mut String, indent: usize) {
    out.extend(std::iter::repeat_n(' ', indent));
}

/// One entry of a block mapping at `indent`: `key: value`, or `? key` and `: value` on two lines for a key
/// that is a collection or is too long to be read as a key otherwise.
fn entry(out: &mut String, key: &YamlValue, value: &YamlValue, indent: usize) {
    pad(out, indent);
    let implicit = inline(key)
        .filter(|text| !is_collection(key) && text.chars().count() <= IMPLICIT_KEY_LIMIT);
    match implicit {
        Some(text) => {
            out.push_str(&text);
            out.push(':');
        }
        None => {
            out.push('?');
            node(out, key, indent);
            pad(out, indent);
            out.push(':');
        }
    }
    node(out, value, indent);
}

/// What follows an indicator written at `indent`: a scalar or an empty collection on the same line, or the
/// tag of a collection and then its lines, two columns further in.
fn node(out: &mut String, value: &YamlValue, indent: usize) {
    match inline(value) {
        Some(text) => {
            out.push(' ');
            out.push_str(&text);
            out.push('\n');
        }
        None => {
            match value {
                YamlValue::Set(_) => out.push_str(" !!set"),
                YamlValue::Omap(_) => out.push_str(" !!omap"),
                YamlValue::Pairs(_) => out.push_str(" !!pairs"),
                _ => {}
            }
            out.push('\n');
            block(out, value, indent + 2);
        }
    }
}

/// The lines of a collection that has entries, at `indent`.
fn block(out: &mut String, value: &YamlValue, indent: usize) {
    match value {
        YamlValue::Sequence(items) => {
            for item in items {
                pad(out, indent);
                out.push('-');
                node(out, item, indent);
            }
        }
        YamlValue::Mapping(mapping) => {
            for (key, value) in mapping.iter() {
                entry(out, key, value, indent);
            }
        }
        YamlValue::Set(members) => {
            for member in members {
                entry(out, member, &YamlValue::Null, indent);
            }
        }
        YamlValue::Omap(pairs) | YamlValue::Pairs(pairs) => {
            for (key, value) in pairs {
                pad(out, indent);
                out.push_str("-\n");
                entry(out, key, value, indent + 2);
            }
        }
        _ => {}
    }
}

fn is_collection(value: &YamlValue) -> bool {
    matches!(
        value,
        YamlValue::Sequence(_)
            | YamlValue::Mapping(_)
            | YamlValue::Set(_)
            | YamlValue::Omap(_)
            | YamlValue::Pairs(_)
    )
}

/// The one-line form of a scalar or of an empty collection; `None` for a collection that has entries.
fn inline(value: &YamlValue) -> Option<String> {
    Some(match value {
        YamlValue::Null => "null".to_owned(),
        YamlValue::Bool(flag) => flag.to_string(),
        YamlValue::Int(int) => int.to_string(),
        YamlValue::Float(float) => float_text(*float),
        YamlValue::String(text) if is_plain(text) => text.clone(),
        YamlValue::String(text) => quoted(text),
        YamlValue::Bytes(bytes) => format!("!!binary \"{}\"", base64(bytes)),
        YamlValue::Date(date) => date_text(date),
        YamlValue::Timestamp(timestamp) => timestamp_text(timestamp),
        YamlValue::Sequence(items) if items.is_empty() => "[]".to_owned(),
        YamlValue::Mapping(mapping) if mapping.is_empty() => "{}".to_owned(),
        YamlValue::Set(members) if members.is_empty() => "!!set {}".to_owned(),
        YamlValue::Omap(pairs) if pairs.is_empty() => "!!omap []".to_owned(),
        YamlValue::Pairs(pairs) if pairs.is_empty() => "!!pairs []".to_owned(),
        _ => return None,
    })
}

/// Whether a character may stand as itself in a YAML text.
fn is_printable(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\r' | ' '..='~' | '\u{85}' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..
    )
}

/// Whether a character is written as an escape wherever it stands: one that is not printable, a line break,
/// a tab, or the byte order mark.
fn is_escaped(character: char) -> bool {
    !is_printable(character)
        || matches!(
            character,
            '\t' | '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{feff}'
        )
}

/// Whether a string is written without quotes: the reader takes the bare text for a string, and nothing in it
/// is an indicator where it stands, as a value or as a key.
fn is_plain(text: &str) -> bool {
    let (Some(first), Some(last)) = (text.chars().next(), text.chars().next_back()) else {
        return false;
    };
    !first.is_whitespace()
        && !"-?:,[]{}#&*!|>'\"%@`".contains(first)
        && !last.is_whitespace()
        && last != ':'
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.starts_with("...")
        && !text.chars().any(is_escaped)
        && plain_is_string(text)
}

/// A string between double quotes, on one line.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if !is_escaped(other) => out.push(other),
            other => {
                let code = u32::from(other);
                // Every character past U+FFFF is printable, so four digits hold the rest.
                out.push_str(&match code {
                    0..=0xff => format!("\\x{code:02X}"),
                    _ => format!("\\u{code:04X}"),
                });
            }
        }
    }
    out.push('"');
    out
}

/// A float as the YAML 1.1 float pattern has it: the shortest digits that read back to the same value, always
/// with a point, and an exponent always with its sign.
fn float_text(value: f64) -> String {
    if value.is_nan() {
        return ".nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { ".inf" } else { "-.inf" }.to_owned();
    }
    let text = format!("{value:?}");
    match text.split_once('e') {
        None => text,
        Some((mantissa, exponent)) => {
            let point = if mantissa.contains('.') { "" } else { ".0" };
            let sign = if exponent.starts_with('-') { "" } else { "+" };
            format!("{mantissa}{point}e{sign}{exponent}")
        }
    }
}

fn date_text(date: &YamlDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year, date.month, date.day)
}

fn timestamp_text(timestamp: &YamlTimestamp) -> String {
    let mut text = format!(
        "{} {:02}:{:02}:{:02}",
        date_text(&timestamp.date),
        timestamp.hour,
        timestamp.minute,
        timestamp.second
    );
    if timestamp.microsecond != 0 {
        text.push_str(&format!(".{:06}", timestamp.microsecond));
    }
    if let Some(offset) = timestamp.offset_seconds {
        let sign = if offset < 0 { '-' } else { '+' };
        let minutes = offset.unsigned_abs() / 60;
        text.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
    }
    text
}

/// Base64 with the standard alphabet and padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = chunk
            .iter()
            .fold(0u32, |group, byte| (group << 8) | u32::from(*byte))
            << (8 * (3 - chunk.len()));
        for position in 0..4 {
            if position <= chunk.len() {
                let sextet = (group >> (18 - 6 * position)) & 0x3f;
                text.push(char::from(ALPHABET[sextet as usize]));
            } else {
                text.push('=');
            }
        }
    }
    text
}

/// The TOML value of a YAML value; `None` for one TOML cannot hold: null, bytes, a set, a mapping key that is
/// no string, or an integer outside the signed 64-bit range, at any depth.
fn toml_value(value: &YamlValue) -> Option<toml::Value> {
    Some(match value {
        YamlValue::Null | YamlValue::Bytes(_) | YamlValue::Set(_) => return None,
        YamlValue::String(text) => toml::Value::String(text.clone()),
        YamlValue::Bool(flag) => toml::Value::Boolean(*flag),
        YamlValue::Float(float) => toml::Value::Float(*float),
        YamlValue::Int(int) => toml::Value::Integer(int.to_i64()?),
        YamlValue::Date(date) => toml::Value::Datetime(toml::value::Datetime {
            date: Some(toml_date(date)?),
            time: None,
            offset: None,
        }),
        YamlValue::Timestamp(timestamp) => {
            let offset = match timestamp.offset_seconds {
                None => None,
                Some(seconds) if seconds % 60 == 0 => Some(toml::value::Offset::Custom {
                    minutes: i16::try_from(seconds / 60).ok()?,
                }),
                Some(_) => return None,
            };
            toml::Value::Datetime(toml::value::Datetime {
                date: Some(toml_date(&timestamp.date)?),
                time: Some(toml::value::Time {
                    hour: timestamp.hour,
                    minute: timestamp.minute,
                    second: Some(timestamp.second),
                    nanosecond: Some(timestamp.microsecond.checked_mul(1000)?),
                }),
                offset,
            })
        }
        YamlValue::Sequence(items) => {
            toml::Value::Array(items.iter().map(toml_value).collect::<Option<_>>()?)
        }
        YamlValue::Mapping(mapping) => {
            let mut table = toml::Table::new();
            for (key, value) in mapping.iter() {
                let YamlValue::String(key) = key else {
                    return None;
                };
                table.insert(key.clone(), toml_value(value)?);
            }
            toml::Value::Table(table)
        }
        // A YAML ordered map or list of pairs is an array of two-item arrays.
        YamlValue::Omap(pairs) | YamlValue::Pairs(pairs) => toml::Value::Array(
            pairs
                .iter()
                .map(|(key, value)| {
                    Some(toml::Value::Array(vec![
                        toml_value(key)?,
                        toml_value(value)?,
                    ]))
                })
                .collect::<Option<_>>()?,
        ),
    })
}

fn toml_date(date: &YamlDate) -> Option<toml::value::Date> {
    Some(toml::value::Date {
        year: u16::try_from(date.year).ok()?,
        month: date.month,
        day: date.day,
    })
}

#[cfg(test)]
mod tests {
    use winter_workspace_test_support::{
        TempTree, mode_of, modified_of, set_mode, set_modified_to,
    };

    use super::*;
    use crate::files::{Edit, OsFiles};

    fn tree() -> TempTree {
        TempTree::new().unwrap()
    }

    fn put(path: &Path, bytes: &[u8]) {
        OsFiles.update(path, &mut |_| Some(bytes.to_vec())).unwrap();
    }

    fn read(path: &Path) -> Vec<u8> {
        OsFiles.read(path).unwrap().unwrap()
    }

    fn mkdir(path: &Path) {
        OsFiles.create_dir_all(path).unwrap();
    }

    fn link(target: &Path, at: &Path) {
        OsFiles.symlink(target, at).unwrap();
    }

    #[test]
    fn a_link_to_a_canonical_file_is_replaced_and_the_canonical_file_is_untouched() {
        let tree = tree();
        let canonical = tree.root().join("canonical.md");
        put(&canonical, ("canon").as_ref());
        let before = modified_of(&canonical);
        let dir = tree.root().join("agents");
        mkdir(&dir);
        let copy = dir.join("kit-a.md");
        link(&canonical, &copy);

        let written = write(&OsFiles, &OsFiles, &copy, b"new").unwrap();

        assert_eq!(written, Some(Action::AgentUpdated));
        assert!(!copy.is_symlink());
        assert_eq!(read(&copy), b"new");
        assert_eq!(read(&canonical), b"canon");
        assert_eq!(modified_of(&canonical), before);
    }

    #[test]
    fn a_dangling_link_is_replaced() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        link(&tree.root().join("gone"), &copy);

        assert_eq!(
            write(&OsFiles, &OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentUpdated)
        );
        assert_eq!(read(&copy), b"new");
        assert!(!copy.is_symlink());
    }

    #[test]
    fn equal_bytes_leave_the_modification_time_and_emit_nothing() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        put(&copy, ("same").as_ref());
        set_modified_to(&copy, 1_000_000);
        let before = modified_of(&copy);

        assert_eq!(write(&OsFiles, &OsFiles, &copy, b"same").unwrap(), None);
        assert_eq!(modified_of(&copy), before);
    }

    #[test]
    fn other_bytes_replace_the_file_and_it_keeps_its_mode() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        put(&copy, ("old").as_ref());
        set_mode(&copy, 0o640);

        assert_eq!(
            write(&OsFiles, &OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentUpdated)
        );
        assert_eq!(read(&copy), b"new");
        assert_eq!(mode_of(&copy), 0o640);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_replaced_and_keeps_its_mode() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        put(&copy, ("old").as_ref());
        set_mode(&copy, 0o200);
        if OsFiles.read(&copy).is_ok() {
            // Root reads whatever the mode says; the row cannot be set up.
            return;
        }

        assert_eq!(
            write(&OsFiles, &OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentUpdated)
        );
        assert_eq!(mode_of(&copy), 0o200);
        set_mode(&copy, 0o600);
        assert_eq!(read(&copy), b"new");
    }

    #[test]
    fn an_absent_file_is_created() {
        let tree = tree();
        let copy = tree.root().join("agents").join("kit-a.md");

        assert_eq!(
            write(&OsFiles, &OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentCreated)
        );
        assert_eq!(read(&copy), b"new");
    }

    #[test]
    fn a_directory_at_the_path_is_an_error_and_stays() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        mkdir(&copy);

        assert!(write(&OsFiles, &OsFiles, &copy, b"new").is_err());
        assert!(copy.is_dir());
    }

    #[test]
    fn two_writers_and_a_reader_see_only_whole_contents() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        let (first, second) = ("a".repeat(64 * 1024), "b".repeat(48 * 1024));
        write(&OsFiles, &OsFiles, &copy, first.as_bytes()).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            let writers: Vec<_> = [&first, &second]
                .into_iter()
                .map(|content| {
                    let copy = &copy;
                    scope.spawn(move || {
                        for _ in 0..200 {
                            write(&OsFiles, &OsFiles, copy, content.as_bytes()).unwrap();
                        }
                    })
                })
                .collect();
            let reader = scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let read = read(&copy);
                    assert!(read == first.as_bytes() || read == second.as_bytes());
                }
            });
            for writer in writers {
                writer.join().unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            reader.join().unwrap();
        });
    }

    fn live(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn listed(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = OsFiles
            .entries(dir)
            .unwrap()
            .into_iter()
            .map(|name| name.into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn prune_removes_owned_files_and_links_and_nothing_else() {
        let tree = tree();
        let dir = tree.root().join("agents");
        mkdir(&dir);
        let outside = tree.root().join("outside.md");
        put(&outside, ("outside").as_ref());
        for name in ["kit-a.md", "kit-b.md", "kit.md", "other-a.md"] {
            put(&dir.join(name), (name).as_ref());
        }
        link(&tree.root().join("gone"), &dir.join("kit-c.md"));
        link(&outside, &dir.join("kit-d.md"));
        mkdir(&dir.join("kit-e"));

        let pruned = prune(&OsFiles, &OsFiles, &dir, "kit", &live(&["kit-a.md"]));

        assert!(pruned.stopped.is_none());
        assert_eq!(
            pruned.removed,
            ["kit-b.md", "kit-c.md", "kit-d.md"].map(|name| dir.join(name))
        );
        assert_eq!(listed(&dir), ["kit-a.md", "kit-e", "kit.md", "other-a.md"]);
        assert_eq!(read(&outside), b"outside");
    }

    #[test]
    fn prune_of_an_absent_directory_is_no_error() {
        let tree = tree();
        let pruned = prune(
            &OsFiles,
            &OsFiles,
            &tree.root().join("none"),
            "kit",
            &live(&[]),
        );
        assert!(pruned.removed.is_empty() && pruned.stopped.is_none());
    }

    #[test]
    fn prune_follows_an_agent_directory_that_is_a_link() {
        let tree = tree();
        let real = tree.root().join("real");
        mkdir(&real);
        put(&real.join("kit-a.md"), ("a").as_ref());
        let dir = tree.root().join("agents");
        link(&real, &dir);

        let pruned = prune(&OsFiles, &OsFiles, &dir, "kit", &live(&[]));

        assert_eq!(pruned.removed, [dir.join("kit-a.md")]);
        assert!(listed(&real).is_empty());
    }

    /// Files whose removal fails under one directory.
    struct Refusing<'a> {
        under: &'a str,
    }

    impl ReadFiles for Refusing<'_> {
        fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            OsFiles.read(path)
        }
        fn is_file(&self, path: &Path) -> bool {
            OsFiles.is_file(path)
        }
        fn exists(&self, path: &Path) -> bool {
            OsFiles.exists(path)
        }
        fn missing(&self, path: &Path) -> bool {
            OsFiles.missing(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            OsFiles.is_dir(path)
        }
        fn is_executable(&self, path: &Path) -> bool {
            OsFiles.is_executable(path)
        }
        fn entries(&self, path: &Path) -> io::Result<Vec<std::ffi::OsString>> {
            OsFiles.entries(path)
        }
        fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
            OsFiles.read_link(path)
        }
    }

    impl WriteFiles for Refusing<'_> {
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            OsFiles.create_dir_all(path)
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            if path.to_string_lossy().contains(self.under) {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            OsFiles.remove(path)
        }
        fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
            OsFiles.remove_empty_dir(path)
        }
        fn update(&self, path: &Path, edit: &mut Edit<'_>) -> io::Result<bool> {
            OsFiles.update(path, edit)
        }
        fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
            OsFiles.symlink(target, link)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsFiles.rename(from, to)
        }
        fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsFiles.rename_new(from, to)
        }
        fn exchange(&self, first: &Path, second: &Path) -> io::Result<()> {
            OsFiles.exchange(first, second)
        }
        fn copy_tree(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsFiles.copy_tree(from, to)
        }
        fn replace(&self, path: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
            OsFiles.replace(path, mode, content)
        }
        fn writable_mode(&self, path: &Path) -> io::Result<u32> {
            OsFiles.writable_mode(path)
        }
    }

    fn copies(root: &Path) {
        for vendor in HARNESSES {
            let dir = root.join(agents_dir(vendor));
            mkdir(&dir);
            put(&dir.join("kit-a.md"), ("a").as_ref());
        }
    }

    fn retract(
        files: &(impl ReadFiles + WriteFiles),
        root: &Path,
    ) -> (RetractOutcome, Vec<(String, String, Action)>) {
        let mut events = Vec::new();
        let outcome = retract_agents(files, files, root, "kit", "kit", &mut |event| {
            if let InitEvent::RepoAction {
                repo,
                location,
                action,
                ..
            } = event
            {
                events.push((repo, location, action));
            }
            Ok(())
        })
        .unwrap_or_else(|_| panic!("the sink refused"));
        (outcome, events)
    }

    #[test]
    fn retraction_removes_the_copies_of_every_harness() {
        let tree = tree();
        copies(tree.root());

        let (outcome, events) = retract(&OsFiles, tree.root());

        assert!(matches!(outcome, RetractOutcome::Done));
        assert_eq!(events.len(), 3);
        for (vendor, (repo, location, action)) in HARNESSES.into_iter().zip(&events) {
            assert_eq!(repo, "kit");
            assert_eq!(
                *location,
                tree.root()
                    .join(agents_dir(vendor))
                    .join("kit-a.md")
                    .display()
                    .to_string()
            );
            assert_eq!(*action, Action::AgentRemoved);
            assert!(
                !tree
                    .root()
                    .join(agents_dir(vendor))
                    .join("kit-a.md")
                    .exists()
            );
        }
    }

    #[test]
    fn a_removal_that_fails_stops_the_retraction_and_leaves_the_later_harnesses() {
        let tree = tree();
        copies(tree.root());

        let (outcome, events) = retract(
            &Refusing {
                under: ".codex/agents",
            },
            tree.root(),
        );

        assert!(matches!(outcome, RetractOutcome::Stopped));
        assert_eq!(events.len(), 1);
        assert!(!tree.root().join(".claude/agents/kit-a.md").exists());
        assert!(tree.root().join(".codex/agents/kit-a.md").exists());
        assert!(tree.root().join(".opencode/agent/kit-a.md").exists());
    }

    #[test]
    fn a_directory_that_cannot_be_listed_fails_the_retraction_without_an_event() {
        let tree = tree();
        copies(tree.root());
        let dir = tree.root().join(".claude/agents");
        set_mode(&dir, 0o000);
        let listable = OsFiles.entries(&dir).is_ok();

        let (outcome, events) = retract(&OsFiles, tree.root());

        set_mode(&dir, 0o755);
        if listable {
            // Root lists whatever the mode says; the row cannot be set up.
            return;
        }
        assert!(matches!(outcome, RetractOutcome::Failed));
        assert!(events.is_empty());
    }

    use crate::agent_models::canonical::{self, CanonicalAgent};
    use crate::agent_models::native::{AgentError, native};
    use crate::agent_models::resolve::resolve;
    use crate::agent_models::tiers::TierTable;
    use crate::agent_models::yaml::{YamlInt, YamlMapping, read_yaml};

    fn built(source: &str, vendor: Vendor) -> NativeAgent {
        let agent = canonical::parse(source, "rev").unwrap();
        let resolution = resolve(&agent, vendor, &TierTable::build(&[]), &[]).unwrap();
        native(&agent, vendor, &resolution).1.unwrap()
    }

    fn written(native: &NativeAgent) -> String {
        String::from_utf8(serialize(native)).unwrap()
    }

    /// The text between the two markers of a copy, and what follows the closing one.
    fn split(copy: &str) -> (&str, &str) {
        let rest = copy.strip_prefix("---\n").expect("an opening marker");
        let end = rest.find("\n---\n").expect("a closing marker") + 1;
        (&rest[..end], &rest[end + 4..])
    }

    fn entries(value: &YamlValue) -> Vec<(YamlValue, YamlValue)> {
        let YamlValue::Mapping(mapping) = value else {
            panic!("no mapping: {value:?}");
        };
        mapping
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    /// The fields a Claude copy of `fields` reads back to.
    fn round_trip(fields: &[(YamlValue, YamlValue)]) -> Vec<(YamlValue, YamlValue)> {
        let copy = written(&NativeAgent {
            vendor: Vendor::Claude,
            file_stem: "review".into(),
            fields: fields.to_vec(),
            body: None,
        });
        let (frontmatter, rest) = split(&copy);
        assert_eq!(rest, "");
        match read_yaml(frontmatter) {
            Ok(value) => entries(&value),
            Err(error) => panic!("{error}:\n{frontmatter}"),
        }
    }

    fn text(value: &str) -> YamlValue {
        YamlValue::String(value.into())
    }

    fn int(value: i128) -> YamlValue {
        YamlValue::Int(value.into())
    }

    fn mapping(values: Vec<(YamlValue, YamlValue)>) -> YamlValue {
        let mut mapping = YamlMapping::new();
        for (key, value) in values {
            mapping.insert(key, value);
        }
        YamlValue::Mapping(mapping)
    }

    fn date(year: i32, month: u8, day: u8) -> YamlDate {
        YamlDate { year, month, day }
    }

    fn timestamp(microsecond: u32, offset_seconds: Option<i32>) -> YamlValue {
        YamlValue::Timestamp(YamlTimestamp {
            date: date(2001, 12, 14),
            hour: 21,
            minute: 59,
            second: 43,
            microsecond,
            offset_seconds,
        })
    }

    const SOURCE: &str = "---\nname: review\ndescription: Reviews a change\ntools: [Read, Grep]\n---\nRead the diff.\n\nThen answer.\n";

    #[test]
    fn a_copy_is_named_for_the_agent_with_the_suffix_of_its_harness() {
        assert_eq!(HARNESSES.map(suffix), [".md", ".toml", ".md"]);
        assert_eq!(
            HARNESSES.map(|vendor| file_name("kit", &built(SOURCE, vendor))),
            ["kit-review.md", "kit-review.toml", "kit-review.md"]
        );
    }

    #[test]
    fn a_claude_and_an_opencode_copy_hold_the_fields_and_then_the_body() {
        for vendor in [Vendor::Claude, Vendor::Opencode] {
            let native = built(SOURCE, vendor);
            let copy = written(&native);
            let (frontmatter, rest) = split(&copy);
            let read = read_yaml(frontmatter).unwrap();

            assert_eq!(entries(&read), native.fields, "{vendor:?}");
            assert_eq!(rest, "\nRead the diff.\n\nThen answer.\n");
            assert!(copy.ends_with("---\n\nRead the diff.\n\nThen answer.\n"));
            let YamlValue::Mapping(read) = read else {
                panic!("no mapping");
            };
            let name = read.get(&text("name"));
            let mode = read.get(&text("mode"));
            if vendor == Vendor::Claude {
                assert_eq!((name, mode), (Some(&text("review")), None));
            } else {
                assert_eq!((name, mode), (None, Some(&text("subagent"))));
            }
        }
        assert_eq!(
            written(&built(SOURCE, Vendor::Claude)),
            "---\nname: review\ndescription: Reviews a change\nmodel: sonnet\ntools:\n  - Read\n  - Grep\n---\n\nRead the diff.\n\nThen answer.\n"
        );
    }

    #[test]
    fn an_empty_body_ends_a_copy_at_its_closing_marker() {
        let source = "---\nname: review\ndescription: Reviews a change\n---\n";
        for vendor in [Vendor::Claude, Vendor::Opencode] {
            let native = built(source, vendor);
            assert_eq!(native.body.as_deref(), Some(""));
            let copy = written(&native);
            assert!(copy.ends_with("\n---\n"), "{copy}");
            assert_eq!(split(&copy).1, "");
        }
        let mut native = built(source, Vendor::Claude);
        native.body = None;
        assert_eq!(split(&written(&native)).1, "");
        native.fields.clear();
        assert_eq!(written(&native), "---\n{}\n---\n");
    }

    #[test]
    fn a_codex_copy_is_a_toml_document_that_holds_the_body_as_a_field() {
        let native = built(SOURCE, Vendor::Codex);
        let copy = written(&native);
        let table: toml::Table = toml::from_str(&copy).unwrap();

        assert_eq!(
            table.keys().collect::<Vec<_>>(),
            ["name", "description", "model", "developer_instructions"]
        );
        assert_eq!(table["name"].as_str(), Some("review"));
        assert_eq!(table["description"].as_str(), Some("Reviews a change"));
        assert!(
            table["model"]
                .as_str()
                .is_some_and(|model| !model.is_empty())
        );
        assert_eq!(
            table["developer_instructions"].as_str(),
            Some("Read the diff.\n\nThen answer.\n")
        );
        assert!(!copy.contains("---"), "{copy}");
        assert_eq!(copy, table.to_string());

        let empty = built(
            "---\nname: review\ndescription: Reviews a change\n---\n",
            Vendor::Codex,
        );
        let table: toml::Table = toml::from_str(&written(&empty)).unwrap();
        assert_eq!(
            table.keys().collect::<Vec<_>>(),
            ["name", "description", "model"]
        );
    }

    fn strings() -> Vec<String> {
        let mut strings: Vec<String> = [
            "yes",
            "on",
            "null",
            "~",
            "1.0",
            "017",
            "0x1f",
            "2024-01-01",
            ".inf",
            "Grüße",
            "first line\nsecond line\n\n  indented\n",
            "",
            " leading",
            "trailing ",
            " ",
            "a: b",
            "a #b",
            "#c",
            "- x",
            "key:",
            "...",
            "... more",
            "---",
            "--- more",
            "a---",
            "'single'",
            "\"double\"",
            "it's",
            "say \"hi\"",
            "back\\slash",
            "\\",
            "tab\there",
            "\tleading tab",
            "next\u{85}line",
            "line\u{2028}separator",
            "paragraph\u{2029}separator",
            "byte\u{feff}order",
            "\u{feff}",
            "bell\u{7}",
            "\u{0}",
            "\u{1b}[0m",
            "delete\u{7f}",
            "c1\u{9f}",
            "\u{fffe}",
            "no\u{a0}break",
            "\u{a0}",
            "carriage\rreturn",
            "<<",
            "=",
            "1_000",
            "1:30",
            "190:20:30.15",
            "Yes",
            "OFF",
            "NULL",
            "Null",
            "0b101",
            "0o17",
            "-5",
            "+5",
            "1e3",
            "1.5e+3",
            ".nan",
            "-.inf",
            "2001-12-14t21:59:43.10-05:00",
            "2001-12-14 21:59:43",
            "a:b",
            "a,b",
            "[a]",
            "{a}",
            "a [b] {c}",
            "x # y",
            "x#y",
            "a  b",
            "日本語",
            "emoji 🎉",
            "true",
            "word",
            "two words",
            "http://host/path?q=1",
            "*",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        for indicator in "-?:,[]{}#&*!|>'\"%@`".chars() {
            strings.push(indicator.to_string());
            strings.push(format!("{indicator}x"));
            strings.push(format!("{indicator} x"));
            strings.push(format!("x{indicator}"));
            strings.push(format!("x {indicator}"));
        }
        strings
    }

    #[test]
    fn every_string_reads_back_as_itself_as_a_value_and_as_a_key() {
        for string in strings() {
            let value = text(&string);
            let fields = vec![
                (value.clone(), value.clone()),
                (
                    text("in a sequence"),
                    YamlValue::Sequence(vec![value.clone(), value.clone()]),
                ),
                (
                    text("in a mapping"),
                    mapping(vec![(value.clone(), value.clone())]),
                ),
                (text("in a set"), YamlValue::Set(vec![value.clone()])),
                (
                    text("in pairs"),
                    YamlValue::Pairs(vec![(value.clone(), value.clone())]),
                ),
            ];
            assert_eq!(round_trip(&fields), fields, "{string:?}");
        }
    }

    #[test]
    fn a_string_another_type_would_claim_is_quoted_and_other_text_is_not() {
        let line = |string: &str| {
            let copy = written(&NativeAgent {
                vendor: Vendor::Opencode,
                file_stem: "review".into(),
                fields: vec![(text("k"), text(string))],
                body: None,
            });
            split(&copy).0.to_owned()
        };
        for string in [
            "yes",
            "on",
            "null",
            "~",
            "1.0",
            "017",
            "0x1f",
            "2024-01-01",
            ".inf",
            "<<",
            "=",
        ] {
            assert_eq!(line(string), format!("k: \"{string}\"\n"));
        }
        assert_eq!(line("Grüße"), "k: Grüße\n");
        assert_eq!(line("two words"), "k: two words\n");
        assert_eq!(line("a\nb"), "k: \"a\\nb\"\n");
        assert_eq!(
            line("\u{1}\u{85}\u{2028}\u{feff}\u{1f389}\u{fffe}\"\\\t\r"),
            "k: \"\\x01\\x85\\u2028\\uFEFF\u{1f389}\\uFFFE\\\"\\\\\\t\\r\"\n"
        );
    }

    #[test]
    fn a_key_too_long_as_written_is_read_back_whatever_its_length() {
        let escaped = "\u{1}".repeat(600);
        assert!(escaped.chars().count() < IMPLICIT_KEY_LIMIT);
        let mut keys = vec![
            text(&escaped),
            YamlValue::Bytes(vec![7; 900]),
            text(&"long value ".repeat(400)),
        ];
        for length in 1016..=1030 {
            keys.push(text(&"a".repeat(length)));
            keys.push(text(&"ü".repeat(length)));
            keys.push(text(&format!(" {}", "b".repeat(length))));
        }
        for key in keys {
            let fields = vec![
                (key.clone(), key.clone()),
                (
                    text("nested"),
                    mapping(vec![(
                        key.clone(),
                        YamlValue::Sequence(vec![key.clone(), int(1)]),
                    )]),
                ),
                (text("set"), YamlValue::Set(vec![key.clone()])),
                (
                    text("omap"),
                    YamlValue::Omap(vec![(key.clone(), key.clone())]),
                ),
            ];
            assert_eq!(round_trip(&fields), fields);
        }

        let copy = written(&NativeAgent {
            vendor: Vendor::Claude,
            file_stem: "review".into(),
            fields: vec![(text(&escaped), int(1))],
            body: None,
        });
        assert!(copy.starts_with("---\n? \"\\x01"), "{copy}");
        assert!(copy.ends_with("\\x01\"\n: 1\n---\n"), "{copy}");
    }

    #[test]
    fn the_values_of_an_override_block_read_back_as_they_were_written() {
        let source = concat!(
            "---\n",
            "name: review\n",
            "description: Reviews a change\n",
            "claude:\n",
            "  zero: 0\n",
            "  negative: -5\n",
            "  least: -9223372036854775808\n",
            "  most: 9223372036854775807\n",
            "  big: 123456789012345678901234567890\n",
            "  set: true\n",
            "  unset: false\n",
            "  list: [a, 1, true, [nested]]\n",
            "  table: {a: 1, b: {c: [x, y]}}\n",
            "  half: 1.5\n",
            "  large: 1.0e+20\n",
            "  small: 1.5e-7\n",
            "  minus_zero: -0.0\n",
            "  inf: .inf\n",
            "  minus_inf: -.inf\n",
            "  nan: .nan\n",
            "---\n",
        );
        let native = built(source, Vendor::Claude);
        let copy = written(&native);
        let (frontmatter, _) = split(&copy);
        let read = entries(&read_yaml(frontmatter).unwrap());

        assert_eq!(read.len(), native.fields.len());
        let float = |key: &str| match read.iter().find(|(held, _)| held == &text(key)) {
            Some((_, YamlValue::Float(float))) => *float,
            other => panic!("{key} is no float: {other:?}"),
        };
        for (read, built) in read.iter().zip(&native.fields) {
            if read.0 != text("nan") {
                assert_eq!(read, built);
            }
        }
        assert!(float("nan").is_nan());
        assert_eq!(float("half"), 1.5);
        assert_eq!(float("large"), 1e20);
        assert_eq!(float("small"), 1.5e-7);
        assert!(float("minus_zero") == 0.0 && float("minus_zero").is_sign_negative());
        assert_eq!(float("inf"), f64::INFINITY);
        assert_eq!(float("minus_inf"), f64::NEG_INFINITY);
        assert!(native.fields.contains(&(
            text("big"),
            YamlValue::Int(YamlInt::from_parts(
                false,
                vec![0x4e3f_0ad2, 0xc373_e0ee, 0x8ee9_0ff6, 1]
            ))
        )));
        for line in [
            "zero: 0\n",
            "negative: -5\n",
            "least: -9223372036854775808\n",
            "most: 9223372036854775807\n",
            "big: 123456789012345678901234567890\n",
            "set: true\n",
            "unset: false\n",
            "list:\n  - a\n  - 1\n  - true\n  -\n    - nested\n",
            "table:\n  a: 1\n  b:\n    c:\n      - x\n      - y\n",
            "half: 1.5\n",
            "large: 1.0e+20\n",
            "small: 1.5e-7\n",
            "minus_zero: -0.0\n",
            "inf: .inf\n",
            "minus_inf: -.inf\n",
            "nan: .nan\n",
        ] {
            assert!(frontmatter.contains(line), "{line:?} in:\n{frontmatter}");
        }
    }

    /// One value of every type and shape, those TOML cannot hold among them.
    fn samples() -> Vec<YamlValue> {
        let sequence = YamlValue::Sequence(vec![text("a"), int(1)]);
        let table = mapping(vec![(text("k"), text("v"))]);
        vec![
            YamlValue::Null,
            YamlValue::Bool(true),
            YamlValue::Bool(false),
            int(0),
            int(-5),
            int(i128::from(i64::MIN)),
            int(i128::from(i64::MAX)),
            int(i128::from(i64::MIN) - 1),
            int(i128::from(i64::MAX) + 1),
            int(1 << 64),
            int(-(1 << 64)),
            YamlValue::Float(1.5),
            YamlValue::Float(1e20),
            YamlValue::Float(f64::INFINITY),
            YamlValue::Float(f64::NEG_INFINITY),
            text("plain"),
            text(""),
            text("yes"),
            YamlValue::Bytes(Vec::new()),
            YamlValue::Bytes(vec![0]),
            YamlValue::Bytes(vec![0, 255]),
            YamlValue::Bytes(vec![1, 2, 3]),
            YamlValue::Bytes((0..=255).collect()),
            YamlValue::Date(date(2024, 1, 2)),
            YamlValue::Date(date(1, 1, 1)),
            YamlValue::Date(date(9999, 12, 31)),
            timestamp(0, None),
            timestamp(100_000, None),
            timestamp(0, Some(19_800)),
            timestamp(123_456, Some(19_800)),
            timestamp(0, Some(-28_800)),
            timestamp(7, Some(-28_800)),
            timestamp(0, Some(0)),
            timestamp(500_000, Some(0)),
            YamlValue::Sequence(Vec::new()),
            mapping(Vec::new()),
            YamlValue::Set(Vec::new()),
            YamlValue::Omap(Vec::new()),
            YamlValue::Pairs(Vec::new()),
            sequence.clone(),
            table.clone(),
            YamlValue::Sequence(vec![sequence.clone(), YamlValue::Sequence(Vec::new())]),
            YamlValue::Sequence(vec![table.clone(), mapping(Vec::new()), text("x")]),
            mapping(vec![
                (text("list"), sequence.clone()),
                (text("table"), table.clone()),
                (text("empty"), mapping(Vec::new())),
            ]),
            YamlValue::Set(vec![text("member"), int(3), YamlValue::Null]),
            YamlValue::Omap(vec![(text("a"), int(1)), (text("b"), text("two"))]),
            YamlValue::Pairs(vec![(text("a"), int(1)), (text("a"), int(2))]),
            YamlValue::Omap(vec![
                (sequence.clone(), text("a sequence key")),
                (table.clone(), sequence.clone()),
                (YamlValue::Sequence(Vec::new()), mapping(Vec::new())),
            ]),
            YamlValue::Pairs(vec![
                (sequence.clone(), table.clone()),
                (table.clone(), text("a mapping key")),
                (
                    YamlValue::Set(vec![text("member")]),
                    YamlValue::Omap(vec![(text("a"), int(1))]),
                ),
                (YamlValue::Null, YamlValue::Null),
            ]),
            mapping(vec![
                (YamlValue::Bool(false), text("bool")),
                (int(7), text("int")),
                (YamlValue::Null, text("null")),
                (YamlValue::Float(2.5), text("float")),
                (YamlValue::Float(f64::INFINITY), text("inf")),
                (YamlValue::Date(date(2024, 1, 2)), text("date")),
                (timestamp(100_000, Some(-18_000)), text("timestamp")),
                (YamlValue::Bytes(vec![0, 255]), text("bytes")),
                (YamlValue::Bytes(Vec::new()), text("no bytes")),
                (text(""), text("empty")),
            ]),
        ]
    }

    #[test]
    fn a_value_of_every_type_reads_back_equal() {
        let samples = samples();
        let mut fields: Vec<(YamlValue, YamlValue)> = samples
            .iter()
            .enumerate()
            .map(|(index, value)| (text(&format!("field {index}")), value.clone()))
            .collect();
        fields.push((text("together"), YamlValue::Sequence(samples.clone())));
        fields.push((
            text("under a key"),
            mapping(
                samples
                    .iter()
                    .enumerate()
                    .map(|(index, value)| (int(index as i128), value.clone()))
                    .collect(),
            ),
        ));
        fields.push((
            text("as pairs"),
            YamlValue::Pairs(
                samples
                    .iter()
                    .map(|value| (value.clone(), value.clone()))
                    .collect(),
            ),
        ));
        fields.push((YamlValue::Bool(true), YamlValue::Null));
        fields.push((YamlValue::Bytes(vec![0, 255]), int(1 << 64)));
        fields.push((YamlValue::Sequence(vec![text("a key")]), text("a value")));

        // A collection is no key of a mapping the reader builds, so the last field is read on its own.
        let last = fields.pop().unwrap();
        assert_eq!(round_trip(&fields), fields);
        let copy = written(&NativeAgent {
            vendor: Vendor::Opencode,
            file_stem: "review".into(),
            fields: vec![last],
            body: None,
        });
        assert_eq!(split(&copy).0, "?\n  - a key\n: a value\n");

        let nan = round_trip(&[(text("nan"), YamlValue::Float(f64::NAN))]);
        assert!(matches!(nan.as_slice(), [(_, YamlValue::Float(float))] if float.is_nan()));
    }

    #[test]
    fn the_typed_scalars_and_the_tagged_collections_have_one_written_form() {
        let fields = vec![
            (text("null"), YamlValue::Null),
            (
                text("bytes"),
                YamlValue::Bytes(b"any carnal pleas".to_vec()),
            ),
            (
                text("pad one"),
                YamlValue::Bytes(b"any carnal pleasu".to_vec()),
            ),
            (
                text("pad none"),
                YamlValue::Bytes(b"any carnal pleasur".to_vec()),
            ),
            (text("date"), YamlValue::Date(date(2024, 1, 2))),
            (text("naive"), timestamp(0, None)),
            (text("east"), timestamp(100_000, Some(19_800))),
            (text("west"), timestamp(0, Some(-28_800))),
            (text("utc"), timestamp(0, Some(0))),
            (text("set"), YamlValue::Set(vec![text("a"), int(1)])),
            (
                text("omap"),
                YamlValue::Omap(vec![(text("a"), int(1)), (text("b"), int(2))]),
            ),
            (
                text("pairs"),
                YamlValue::Pairs(vec![(
                    YamlValue::Sequence(vec![text("k")]),
                    mapping(vec![(text("v"), YamlValue::Sequence(Vec::new()))]),
                )]),
            ),
            (text("no set"), YamlValue::Set(Vec::new())),
            (text("no omap"), YamlValue::Omap(Vec::new())),
            (text("no pairs"), YamlValue::Pairs(Vec::new())),
        ];
        let copy = written(&NativeAgent {
            vendor: Vendor::Claude,
            file_stem: "review".into(),
            fields: fields.clone(),
            body: None,
        });
        assert_eq!(
            split(&copy).0,
            concat!(
                "\"null\": null\n",
                "bytes: !!binary \"YW55IGNhcm5hbCBwbGVhcw==\"\n",
                "pad one: !!binary \"YW55IGNhcm5hbCBwbGVhc3U=\"\n",
                "pad none: !!binary \"YW55IGNhcm5hbCBwbGVhc3Vy\"\n",
                "date: 2024-01-02\n",
                "naive: 2001-12-14 21:59:43\n",
                "east: 2001-12-14 21:59:43.100000+05:30\n",
                "west: 2001-12-14 21:59:43-08:00\n",
                "utc: 2001-12-14 21:59:43+00:00\n",
                "set: !!set\n",
                "  a: null\n",
                "  1: null\n",
                "omap: !!omap\n",
                "  -\n",
                "    a: 1\n",
                "  -\n",
                "    b: 2\n",
                "pairs: !!pairs\n",
                "  -\n",
                "    ?\n",
                "      - k\n",
                "    :\n",
                "      v: []\n",
                "no set: !!set {}\n",
                "no omap: !!omap []\n",
                "no pairs: !!pairs []\n",
            )
        );
        assert_eq!(round_trip(&fields), fields);
    }

    #[test]
    fn a_block_key_no_harness_defines_reaches_each_copy_as_written() {
        let source = concat!(
            "---\n",
            "name: review\n",
            "description: Reviews a change\n",
            "claude:\n  x-custom: v\n",
            "codex:\n  x-custom: v\n",
            "opencode:\n  x-custom: v\n",
            "---\n",
            "Read the diff.\n",
        );
        for vendor in [Vendor::Claude, Vendor::Opencode] {
            let copy = written(&built(source, vendor));
            let (frontmatter, _) = split(&copy);
            assert!(frontmatter.contains("\nx-custom: v\n"), "{frontmatter}");
            let YamlValue::Mapping(read) = read_yaml(frontmatter).unwrap() else {
                panic!("no mapping");
            };
            assert_eq!(read.get(&text("x-custom")), Some(&text("v")));
        }
        let table: toml::Table = toml::from_str(&written(&built(source, Vendor::Codex))).unwrap();
        assert_eq!(table["x-custom"].as_str(), Some("v"));
    }

    #[test]
    fn the_values_of_a_codex_block_are_the_toml_values_of_the_copy() {
        use toml::Value;
        use toml::value::{Date, Datetime, Offset, Time};

        let source = concat!(
            "---\n",
            "name: review\n",
            "description: Reviews a change\n",
            "codex:\n",
            "  text: hello\n",
            "  least: -9223372036854775808\n",
            "  most: 9223372036854775807\n",
            "  flag: true\n",
            "  ratio: 1.5\n",
            "  day: 2024-01-02\n",
            "  at: 2001-12-14t21:59:43.10-05:00\n",
            "  utc: 2001-12-14 21:59:43Z\n",
            "  local: 2001-12-14 21:59:43\n",
            "  array: [1, two, 3.5, [nested]]\n",
            "  table: {inner: {k: v}, n: 1}\n",
            "  ordered: !!omap [{a: 1}, {b: two}]\n",
            "---\n",
        );
        let copy = written(&built(source, Vendor::Codex));
        let table: toml::Table = toml::from_str(&copy).unwrap();

        let day = Date {
            year: 2001,
            month: 12,
            day: 14,
        };
        let time = |nanosecond| Time {
            hour: 21,
            minute: 59,
            second: Some(43),
            nanosecond: Some(nanosecond),
        };
        let mut inner = toml::Table::new();
        inner.insert("k".into(), Value::String("v".into()));
        let mut nested = toml::Table::new();
        nested.insert("inner".into(), Value::Table(inner));
        nested.insert("n".into(), Value::Integer(1));
        let expected = [
            ("name", Value::String("review".into())),
            ("description", Value::String("Reviews a change".into())),
            ("text", Value::String("hello".into())),
            ("least", Value::Integer(i64::MIN)),
            ("most", Value::Integer(i64::MAX)),
            ("flag", Value::Boolean(true)),
            ("ratio", Value::Float(1.5)),
            (
                "day",
                Value::Datetime(Datetime {
                    date: Some(Date {
                        year: 2024,
                        month: 1,
                        day: 2,
                    }),
                    time: None,
                    offset: None,
                }),
            ),
            (
                "at",
                Value::Datetime(Datetime {
                    date: Some(day),
                    time: Some(time(100_000_000)),
                    offset: Some(Offset::Custom { minutes: -300 }),
                }),
            ),
            (
                "utc",
                Value::Datetime(Datetime {
                    date: Some(day),
                    time: Some(time(0)),
                    offset: Some(Offset::Custom { minutes: 0 }),
                }),
            ),
            (
                "local",
                Value::Datetime(Datetime {
                    date: Some(day),
                    time: Some(time(0)),
                    offset: None,
                }),
            ),
            (
                "array",
                Value::Array(vec![
                    Value::Integer(1),
                    Value::String("two".into()),
                    Value::Float(3.5),
                    Value::Array(vec![Value::String("nested".into())]),
                ]),
            ),
            ("table", Value::Table(nested)),
            (
                "ordered",
                Value::Array(vec![
                    Value::Array(vec![Value::String("a".into()), Value::Integer(1)]),
                    Value::Array(vec![Value::String("b".into()), Value::String("two".into())]),
                ]),
            ),
        ];
        for (key, value) in &expected {
            assert_eq!(table.get(*key), Some(value), "{key} in:\n{copy}");
        }
        assert_eq!(table.len(), expected.len() + 1, "{copy}");
        assert!(table["model"].is_str());
    }

    #[test]
    fn native_refuses_for_codex_exactly_the_values_the_copy_cannot_hold() {
        let mut refused = 0;
        let mut held = 0;
        for value in samples() {
            for nested in [
                value.clone(),
                YamlValue::Sequence(vec![value.clone()]),
                mapping(vec![(text("nested"), value.clone())]),
                YamlValue::Omap(vec![(value.clone(), text("as a key"))]),
                YamlValue::Pairs(vec![(text("as a value"), value.clone())]),
            ] {
                let YamlValue::Mapping(block) = mapping(vec![(text("outer"), nested.clone())])
                else {
                    unreachable!();
                };
                let agent = CanonicalAgent {
                    name: "review".into(),
                    description: "Reviews a change".into(),
                    model_tier: "sonnet".into(),
                    tools: None,
                    body: String::new(),
                    blocks: vec![(Vendor::Codex, block)],
                };
                let resolution =
                    resolve(&agent, Vendor::Codex, &TierTable::build(&[]), &[]).unwrap();
                let (_, result) = native(&agent, Vendor::Codex, &resolution);

                match (toml_value(&nested), result) {
                    (None, Err(AgentError::CodexValue { key, .. })) => {
                        assert_eq!(key, "outer");
                        refused += 1;
                    }
                    (Some(expected), Ok(native)) => {
                        let table: toml::Table = toml::from_str(&written(&native)).unwrap();
                        assert_eq!(table.get("outer"), Some(&expected), "{nested:?}");
                        held += 1;
                    }
                    (converted, result) => {
                        panic!(
                            "{nested:?}: the copy holds {converted:?}, native answers {result:?}"
                        )
                    }
                }
            }
        }
        assert!(refused > 0 && held > 0);
    }

    #[test]
    fn a_codex_field_toml_cannot_hold_is_left_out_of_the_copy() {
        let copy = written(&NativeAgent {
            vendor: Vendor::Codex,
            file_stem: "review".into(),
            fields: vec![
                (text("name"), text("review")),
                (text("nothing"), YamlValue::Null),
                (int(1), text("no string key")),
                (text("last"), int(1)),
            ],
            body: None,
        });
        let table: toml::Table = toml::from_str(&copy).unwrap();
        assert_eq!(table.keys().collect::<Vec<_>>(), ["name", "last"]);
    }

    use crate::files::{MemoryFiles, MemoryTree, Refused};

    const REV: &str = "---\ndescription: rev\n---\nReview.\n";

    /// A workspace at `/ws` and the adopted standalone `kit`, whose agent `rev.md` holds `source`, with the
    /// files of both held in memory.
    fn kit(source: &str) -> (MemoryTree, Workspace, Extension, ExtensionManifest) {
        let root = Path::new("/ws");
        let files = MemoryTree::over(
            MemoryFiles::default()
                .with("/ws/.winter/config.toml", b"")
                .with("/ws/kit/agents/rev.md", source.as_bytes()),
        );
        let workspace = crate::config_load::load(&files, root).unwrap();
        let extension = Extension {
            name: "kit".into(),
            kind: crate::extensions::ExtensionKind::Standalone,
            membership: crate::extensions::Membership::Adopted,
            manifest: true,
            source: root.join("kit"),
            prefix: None,
            load: None,
            entry: None,
            config_dir: root.join(".winter/config/kit"),
        };
        let manifest = ExtensionManifest {
            prefix: "kit".into(),
            skills_dir: None,
            agents_dir: None,
            hooks: Vec::new(),
            legacy_service_registration: false,
            doctor: None,
            lint: Vec::new(),
            requires: Vec::new(),
            description: None,
            load: None,
            exclude_paths: Vec::new(),
            exclude_space_kinds: Vec::new(),
        };
        (files, workspace, extension, manifest)
    }

    /// The copy of `rev` for each harness under `root`.
    fn rev_copies(root: &Path) -> [PathBuf; 3] {
        [
            root.join(".claude/agents/kit-rev.md"),
            root.join(".codex/agents/kit-rev.toml"),
            root.join(".opencode/agent/kit-rev.md"),
        ]
    }

    /// The bytes of each harness's copy of the agent `source`.
    fn expected(source: &str) -> Vec<Vec<u8>> {
        let agent = canonical::parse(source, "rev").unwrap();
        crate::agent_models::native::project(&agent, &TierTable::build(&[]), &[], &mut |_| {})
            .unwrap()
            .iter()
            .map(serialize)
            .collect()
    }

    fn projected(
        files: &MemoryTree,
        workspace: &Workspace,
        extension: &Extension,
        manifest: &ExtensionManifest,
    ) -> (PassOutcome, Vec<InitEvent>) {
        let mut events = Vec::new();
        let outcome = project_agents(files, files, workspace, extension, manifest, &mut |event| {
            events.push(event);
            Ok(())
        })
        .unwrap_or_else(|_| panic!("the sink refused"));
        (outcome, events)
    }

    /// The bytes of the file at `path`.
    fn held(files: &MemoryTree, path: &Path) -> Vec<u8> {
        files
            .read(path)
            .unwrap()
            .unwrap_or_else(|| panic!("no file at {}", path.display()))
    }

    /// A stale copy `kit-old.md` in each harness's agent directory, which only a prune removes.
    fn stale(files: &MemoryTree, root: &Path) -> Vec<PathBuf> {
        HARNESSES
            .map(|vendor| {
                let path = root.join(agents_dir(vendor)).join("kit-old.md");
                files.replace(&path, None, b"old").unwrap();
                path
            })
            .to_vec()
    }

    #[test]
    fn a_first_write_that_fails_changes_no_copy_of_the_agent_and_prunes_nothing() {
        let (files, workspace, extension, manifest) = kit(REV);
        let copies = rev_copies(&workspace.root);
        for copy in &copies {
            files.replace(copy, None, b"before").unwrap();
        }
        let stale = stale(&files, &workspace.root);
        files.refuse(Refused::Writes, ".claude/agents");

        let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

        assert_eq!(outcome, PassOutcome::Failed);
        for copy in &copies {
            assert_eq!(held(&files, copy), b"before", "{}", copy.display());
        }
        assert!(stale.iter().all(|path| files.exists(path)));
        let [InitEvent::RepoError { repo, error }] = events.as_slice() else {
            panic!("one repo_error, got {events:?}");
        };
        assert_eq!(repo, "kit");
        assert!(
            error.starts_with(&format!("{} — ", copies[0].display())),
            "{error}"
        );
    }

    #[test]
    fn a_codex_write_that_fails_keeps_the_claude_copy_and_a_repeat_makes_all_current() {
        let (files, workspace, extension, manifest) = kit(REV);
        let copies = rev_copies(&workspace.root);
        files.replace(&copies[2], None, b"before").unwrap();
        let stale = stale(&files, &workspace.root);
        let expected = expected(REV);
        files.refuse(Refused::Writes, ".codex/agents");

        let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

        assert_eq!(outcome, PassOutcome::Failed);
        assert_eq!(held(&files, &copies[0]), expected[0]);
        assert!(!files.exists(&copies[1]));
        assert_eq!(held(&files, &copies[2]), b"before");
        assert!(stale.iter().all(|path| files.exists(path)));
        let [
            InitEvent::RepoAction {
                repo,
                location,
                action: Action::AgentCreated,
                ..
            },
            InitEvent::RepoError {
                repo: failed,
                error,
            },
        ] = events.as_slice()
        else {
            panic!("the Claude copy's event, then one repo_error, got {events:?}");
        };
        assert_eq!((repo.as_str(), failed.as_str()), ("kit", "kit"));
        assert_eq!(*location, copies[0].display().to_string());
        assert!(
            error.starts_with(&format!("{} — ", copies[1].display())),
            "{error}"
        );
        files.permit_all();

        let (outcome, _) = projected(&files, &workspace, &extension, &manifest);

        assert_eq!(outcome, PassOutcome::Done);
        for (copy, bytes) in copies.iter().zip(&expected) {
            assert_eq!(held(&files, copy), *bytes, "{}", copy.display());
        }
        assert!(stale.iter().all(|path| !files.exists(path)));
    }

    #[test]
    fn a_warning_skips_the_agent_and_prunes_its_earlier_copies() {
        for (source, action) in [
            (
                "---\nname: a/b\ndescription: rev\n---\n",
                Action::AgentParseWarning,
            ),
            (
                "---\ndescription: rev\nmodel: nowhere\n---\n",
                Action::AgentRenderWarning,
            ),
        ] {
            let (files, workspace, extension, manifest) = kit(REV);
            projected(&files, &workspace, &extension, &manifest);
            let agent = extension.source.join("agents/rev.md");
            files.replace(&agent, None, source.as_bytes()).unwrap();

            let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

            assert_eq!(outcome, PassOutcome::Done);
            let warned = agent.display().to_string();
            let actions: Vec<_> = events
                .iter()
                .map(|event| match event {
                    InitEvent::RepoAction {
                        location, action, ..
                    } => (*action, location.clone()),
                    other => panic!("{other:?}"),
                })
                .collect();
            let mut want = vec![(action, warned)];
            want.extend(
                rev_copies(&workspace.root)
                    .map(|copy| (Action::AgentRemoved, copy.display().to_string())),
            );
            assert_eq!(actions, want, "{source}");
        }
    }

    #[test]
    fn a_tool_restriction_a_harness_cannot_hold_is_a_warning_and_the_agent_is_projected() {
        let source = "---\ndescription: rev\ntools: [Read]\nopencode:\n  permission: {}\n---\n";
        let (files, workspace, extension, manifest) = kit(source);

        let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

        assert_eq!(outcome, PassOutcome::Done);
        let InitEvent::RepoAction {
            location,
            action: Action::AgentRenderWarning,
            detail,
            ..
        } = &events[0]
        else {
            panic!("{events:?}");
        };
        assert_eq!(location, "");
        assert!(
            detail.contains("rev") && detail.contains("`tools`") && detail.contains("codex"),
            "{detail}"
        );
        assert_eq!(events.len(), 4);
        for (copy, bytes) in rev_copies(&workspace.root).iter().zip(expected(source)) {
            assert_eq!(held(&files, copy), bytes);
        }
    }

    #[test]
    fn no_agent_root_prunes_every_owned_copy() {
        let (files, workspace, extension, manifest) = kit(REV);
        let stale = stale(&files, &workspace.root);
        files.remove(&extension.source.join("agents")).unwrap();

        let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

        assert_eq!(outcome, PassOutcome::Done);
        assert_eq!(events.len(), 3);
        assert!(stale.iter().all(|path| !files.exists(path)));
    }

    /// The action and the location of each event before the last, and the repo and the error of the last,
    /// which is a `RepoError`.
    fn ending_in_an_error(events: &[InitEvent]) -> (Vec<(Action, String)>, &str, &str) {
        let Some((InitEvent::RepoError { repo, error }, before)) = events.split_last() else {
            panic!("a repo_error last, got {events:?}");
        };
        let actions = before
            .iter()
            .map(|event| match event {
                InitEvent::RepoAction {
                    location, action, ..
                } => (*action, location.clone()),
                other => panic!("{other:?}"),
            })
            .collect();
        (actions, repo, error)
    }

    #[test]
    fn a_source_that_cannot_be_read_or_built_fails_the_pass_after_the_earlier_agents_and_prunes_nothing()
     {
        let a = "---\ndescription: a\n---\nA.\n";
        let sources: [(&str, MemoryFiles); 3] = [
            (
                "cannot read the file",
                MemoryFiles::default()
                    .failing("/ws/kit/agents/rev.md", io::ErrorKind::PermissionDenied),
            ),
            (
                "the file is not UTF-8",
                MemoryFiles::default().with("/ws/kit/agents/rev.md", b"\xff"),
            ),
            (
                "cannot be built",
                MemoryFiles::default().with(
                    "/ws/kit/agents/rev.md",
                    b"---\ndescription: rev\ncreated: 2024-02-30\n---\n",
                ),
            ),
        ];
        for (cause, held) in sources {
            let (_, workspace, extension, manifest) = kit(REV);
            let files = MemoryTree::over(
                held.with("/ws/.winter/config.toml", b"")
                    .with("/ws/kit/agents/a.md", a.as_bytes()),
            );
            let stale = stale(&files, &workspace.root);

            let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

            assert_eq!(outcome, PassOutcome::Failed, "{cause}");
            let (actions, repo, error) = ending_in_an_error(&events);
            let written: Vec<_> = HARNESSES
                .map(|vendor| {
                    workspace
                        .root
                        .join(agents_dir(vendor))
                        .join(format!("kit-a{}", suffix(vendor)))
                })
                .to_vec();
            assert_eq!(
                actions,
                written
                    .iter()
                    .map(|copy| (Action::AgentCreated, copy.display().to_string()))
                    .collect::<Vec<_>>(),
                "{cause}"
            );
            assert_eq!(repo, "kit");
            let source = extension.source.join("agents/rev.md");
            assert!(
                error.starts_with(&format!("{} — ", source.display())) && error.contains(cause),
                "{cause}: {error}"
            );
            assert!(stale.iter().all(|path| files.exists(path)), "{cause}");
        }
    }

    #[test]
    fn a_prune_removal_that_fails_names_the_copy_and_leaves_the_later_harnesses_unpruned() {
        let (files, workspace, extension, manifest) = kit(REV);
        let copies = rev_copies(&workspace.root);
        let stale = stale(&files, &workspace.root);
        files.refuse(Refused::Removals, ".codex/agents");

        let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

        assert_eq!(outcome, PassOutcome::Failed);
        let (actions, repo, error) = ending_in_an_error(&events);
        let mut want: Vec<_> = copies
            .iter()
            .map(|copy| (Action::AgentCreated, copy.display().to_string()))
            .collect();
        want.push((Action::AgentRemoved, stale[0].display().to_string()));
        assert_eq!(actions, want);
        assert_eq!(repo, "kit");
        assert!(
            error.starts_with(&format!("{} — ", stale[1].display())),
            "{error}"
        );
        assert!(!files.exists(&stale[0]));
        assert!(files.exists(&stale[1]));
        assert!(files.exists(&stale[2]));
    }

    #[test]
    fn a_harness_directory_that_cannot_be_created_names_the_directory_and_prunes_nothing() {
        let (files, workspace, extension, manifest) = kit(REV);
        let copies = rev_copies(&workspace.root);
        let stale = stale(&files, &workspace.root);
        files.refuse(Refused::Directories, ".codex/agents");

        let (outcome, events) = projected(&files, &workspace, &extension, &manifest);

        assert_eq!(outcome, PassOutcome::Failed);
        let (actions, repo, error) = ending_in_an_error(&events);
        assert_eq!(
            actions,
            [(Action::AgentCreated, copies[0].display().to_string())]
        );
        assert_eq!(repo, "kit");
        let dir = workspace.root.join(".codex/agents");
        assert!(
            error.starts_with(&format!("{} — ", dir.display())),
            "{error}"
        );
        assert!(!files.exists(&copies[1]));
        assert!(!files.exists(&copies[2]));
        assert!(stale.iter().all(|path| files.exists(path)));
    }
}
