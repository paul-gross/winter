//! Edits of the text of a configuration file: addition and removal of one repository block, a standalone
//! `ref`, and the upsert of top-level keys.
//!
//! A removal, a `ref`, and an upsert locate what they change in the parsed document and edit the original text
//! there, so every byte outside the edit is kept. An addition appends the block to the parsed document and
//! serialises it, and the layout is `toml_edit`'s. No file is read or written here.

use std::fmt;
use std::ops::Range;
use std::path::PathBuf;

use toml_edit::{
    Array, ArrayOfTables, Document, DocumentMut, InlineTable, Item, Table, TomlError, Value,
};

/// The array a repository block belongs to, named as a `TARGET` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryKind {
    Project,
    Standalone,
}

impl RepositoryKind {
    /// The key of the array of tables that holds the blocks of this kind.
    pub(crate) fn array_key(self) -> &'static str {
        match self {
            Self::Project => "project_repository",
            Self::Standalone => "standalone_repository",
        }
    }
}

impl fmt::Display for RepositoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Project => "project",
            Self::Standalone => "standalone",
        })
    }
}

/// An option that only a standalone repository takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandaloneOption {
    Path,
    Prefix,
    Ref,
}

impl fmt::Display for StandaloneOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Path => "--path",
            Self::Prefix => "--prefix",
            Self::Ref => "--ref",
        })
    }
}

/// A rule of the repository catalog that an invocation violates.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("{target}: a repository is named <type>/<name>")]
    TargetShape { target: String },
    #[error("{kind}: the repository type is project or standalone")]
    UnknownKind { kind: String },
    #[error("no {kind} repository named {name}")]
    NotFound { kind: RepositoryKind, name: String },
    #[error("the {kind} repositories of {} are not written as blocks", .path.display())]
    NotArrayOfTables { kind: RepositoryKind, path: PathBuf },
    #[error("the {kind} repository {name} cannot be removed without changing other entries")]
    Entangled { kind: RepositoryKind, name: String },
    #[error("{url}: not a git URL")]
    InvalidUrl { url: String },
    #[error("--pinned applies to project repositories only")]
    PinnedStandalone,
    #[error("{option} applies to standalone repositories only")]
    StandaloneOnly { option: StandaloneOption },
    #[error("{path}: --path is relative and has no .. component")]
    UnsafePath { path: String },
    #[error("a {kind} repository with the URL {url} is declared")]
    DuplicateUrl { kind: RepositoryKind, url: String },
    #[error("a {kind} repository named {name} is declared")]
    DuplicateName { kind: RepositoryKind, name: String },
    #[error("a standalone repository at {path} is declared")]
    DuplicatePath { path: String },
}

/// The block a repository addition writes, as the arguments give it. An option is `Some` when it was given,
/// the empty string included.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NewBlock<'a> {
    pub kind: RepositoryKind,
    pub name: Option<&'a str>,
    pub url: &'a str,
    pub main_branch: Option<&'a str>,
    /// Project only.
    pub pinned: bool,
    /// Standalone only.
    pub path: Option<&'a str>,
    /// Standalone only.
    pub prefix: Option<&'a str>,
    /// Standalone only.
    pub r#ref: Option<&'a str>,
    pub git_excludes: &'a [String],
    pub cmd: &'a [String],
}

/// The key of an array of tables holds no array of tables.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NotArrayOfTables;

/// The table of a new block: each key only when its condition holds, in the order of the reference tool.
pub(crate) fn block_table(block: &NewBlock<'_>) -> Table {
    let mut table = Table::new();
    let mut put = |key: &str, value: Option<&str>| {
        if let Some(value) = value {
            table.insert(key, toml_edit::value(value));
        }
    };
    put("name", block.name);
    put("url", Some(block.url));
    put("main_branch", block.main_branch);
    if block.kind == RepositoryKind::Project {
        if block.pinned {
            table.insert("pinned", toml_edit::value(true));
        }
    } else {
        put("path", block.path);
        put("prefix", block.prefix);
        put("ref", block.r#ref);
    }
    for (key, values) in [("git_excludes", block.git_excludes), ("cmd", block.cmd)] {
        if !values.is_empty() {
            let array: Array = values.iter().map(String::as_str).collect();
            table.insert(key, toml_edit::value(array));
        }
    }
    table
}

/// `document` with the block appended to the array of its kind, which is created when absent. `document` is
/// the empty text for a file that does not exist. Fails when the key holds anything but an array of tables,
/// and when `document` does not parse.
pub(crate) fn append_repository_block(
    document: &str,
    block: &NewBlock<'_>,
) -> Result<String, NotArrayOfTables> {
    let mut parsed = document
        .parse::<DocumentMut>()
        .map_err(|_| NotArrayOfTables)?;
    let key = block.kind.array_key();
    let item = parsed
        .as_table_mut()
        .entry(key)
        .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()));
    let blocks = item.as_array_of_tables_mut().ok_or(NotArrayOfTables)?;
    blocks.push(block_table(block));
    Ok(parsed.to_string())
}

/// A text less one block, and which block that is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BlockRemoval {
    /// The text without the block.
    pub(crate) text: String,
    /// The position of the block among the blocks of its kind in the text it was taken from, from zero.
    pub(crate) index: usize,
}

/// The document without the first block of `kind` whose effective name is `name`, or `None` when no block
/// matches.
///
/// What is removed is whole lines. The main range starts at the block's own comment, the unbroken run of
/// comment lines that ends directly above its header, or at the header when it has none. It ends before the
/// own comment of the next header that is no sub-table of the block, before that header when it has none, and
/// at the end of the text when no header follows. A sub-table of the block whose header stands beyond the main
/// range is removed too, from its header line, with the comment lines above it left in place, to the same kind
/// of end. A document that does not parse has no block.
pub(crate) fn remove_repository_block(
    document: &str,
    kind: RepositoryKind,
    name: &str,
) -> Option<BlockRemoval> {
    let parsed = Document::parse(document).ok()?;
    let blocks = parsed.as_table().get(kind.array_key())?;
    let (index, block) = blocks
        .as_array_of_tables()?
        .iter()
        .enumerate()
        .find(|(_, block)| effective_name(block).as_deref() == Some(name))?;
    let header = block.span()?.start;

    let mut whole = Layout::default();
    whole.collect(parsed.as_table());
    let mut own = Layout::default();
    own.collect(block);
    own.headers.sort_unstable();
    let lines = Lines::of(document, &whole.values);
    // Where what belongs to the header at `start` ends: before the own comment of the next header that is not
    // the block's, or with the text.
    let end_after = |start: usize| {
        whole
            .headers
            .iter()
            .copied()
            .filter(|other| *other > start && !own.headers.contains(other))
            .min()
            .map_or(document.len(), |next| lines.own_comment_start(next))
    };
    let mut removed: Vec<Range<usize>> = Vec::new();
    for start in std::iter::once(header).chain(own.headers.iter().copied()) {
        if !removed.iter().any(|range| range.contains(&start)) {
            let from = if start == header {
                lines.own_comment_start(start)
            } else {
                lines.line_start(start)
            };
            removed.push(from..end_after(start));
        }
    }

    let mut rest = String::with_capacity(document.len());
    let mut kept_from = 0;
    for range in removed {
        rest.push_str(document.get(kept_from..range.start)?);
        kept_from = range.end;
    }
    rest.push_str(document.get(kept_from..)?);
    Some(BlockRemoval { text: rest, index })
}

/// Whether `edited` is `original` less the block of `kind` at `index`: both parse, every other key holds the
/// same value, and the blocks of `kind` are those of `original` in their order with the one at `index` left
/// out. The array is absent from `edited` when its only block is the one left out.
///
/// Two values are the same when they have one type and one content, tables whatever the order of their keys
/// and arrays element by element. Floats are the same when their bits are: a NaN is the same as that NaN, and
/// `-0.0` is not the same as `0.0`.
pub(crate) fn lacks_one_block(
    original: &str,
    edited: &str,
    kind: RepositoryKind,
    index: usize,
) -> bool {
    let (Ok(mut before), Ok(mut after)) = (
        toml::from_str::<toml::Table>(original),
        toml::from_str::<toml::Table>(edited),
    ) else {
        return false;
    };
    let Some(toml::Value::Array(blocks)) = before.remove(kind.array_key()) else {
        return false;
    };
    let rest = match after.remove(kind.array_key()) {
        Some(toml::Value::Array(rest)) if !rest.is_empty() => rest,
        None => Vec::new(),
        Some(_) => return false,
    };
    let kept = blocks
        .iter()
        .enumerate()
        .filter(|(position, _)| *position != index)
        .map(|(_, block)| block);
    same_table(&before, &after)
        && index < blocks.len()
        && rest.len() + 1 == blocks.len()
        && kept.zip(&rest).all(|(block, kept)| same_value(block, kept))
}

/// A text with a `ref` added to one standalone block, and which block that is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RefSet {
    /// The text with the new key.
    pub(crate) text: String,
    /// The position of the block among the standalone blocks of the text it was taken from, from zero.
    pub(crate) index: usize,
}

/// The document with `ref = "<commit>"` added to the first standalone block whose effective name is `name`,
/// or `None` when no block matches.
///
/// The line is inserted after the last key of the block's own section: after the line that ends that key's
/// value, and so before a sub-table of the block and before the comments and blank lines that precede the next
/// header. It ends with the terminator of the line it follows. When that line is the last one and has no
/// terminator, a newline is placed before the new line and the new line has none. Every other byte is kept. A
/// document that does not parse, and a repository array written inline, have no block.
pub(crate) fn set_standalone_ref(document: &str, name: &str, commit: &str) -> Option<RefSet> {
    let parsed = Document::parse(document).ok()?;
    let blocks = parsed
        .as_table()
        .get(RepositoryKind::Standalone.array_key())?;
    let (index, block) = blocks
        .as_array_of_tables()?
        .iter()
        .enumerate()
        .find(|(_, block)| effective_name(block).as_deref() == Some(name))?;

    let mut own = Vec::new();
    own_values(block, &mut own);
    let anchor = own
        .iter()
        .map(|value| value.end)
        .max()
        .or_else(|| block.span().map(|span| span.start))?;
    let line = format!("ref = {}", toml_edit::value(commit));
    let text = if document.get(anchor..)?.contains('\n') {
        let lines = Lines::of(document, &[]);
        let end = lines.line_end(anchor);
        let terminator = lines.terminator_at(end);
        splice(document, end..end, &format!("{line}{terminator}"))
    } else {
        format!("{document}\n{line}")
    };
    Some(RefSet { text, index })
}

/// The range of each value of the keys that stand in the section of `table` itself: the dotted keys are
/// part of it, a sub-table with a header of its own is not.
fn own_values(table: &Table, into: &mut Vec<Range<usize>>) {
    for (_, item) in table.iter() {
        match item {
            Item::Value(value) => into.extend(value.span()),
            Item::Table(child) if child.is_dotted() => own_values(child, into),
            _ => {}
        }
    }
}

/// Whether `edited` is `original` with `ref = "<commit>"` added to the standalone block at `index` and
/// nothing else changed: both parse, the block at `index` held no `ref`, and every key and every block is the
/// same but for that one key.
pub(crate) fn adds_one_ref(original: &str, edited: &str, index: usize, commit: &str) -> bool {
    let (Ok(mut before), Ok(after)) = (
        toml::from_str::<toml::Table>(original),
        toml::from_str::<toml::Table>(edited),
    ) else {
        return false;
    };
    let Some(toml::Value::Array(blocks)) = before.get_mut(RepositoryKind::Standalone.array_key())
    else {
        return false;
    };
    let Some(toml::Value::Table(block)) = blocks.get_mut(index) else {
        return false;
    };
    if block.contains_key("ref") {
        return false;
    }
    block.insert("ref".to_owned(), toml::Value::String(commit.to_owned()));
    same_table(&before, &after)
}

/// `document` with each key of `values` set as a top-level key, or `None` when that leaves the text as it is.
/// `document` is the empty text for a file that does not exist. Fails when `document` is not TOML.
///
/// A key that holds its value already, in whatever form, is left alone. A line is edited where it stands when
/// the new value is written on a line too: the value alone is replaced. A table or array of tables is replaced
/// where it stands, with the comments inside it, when the new value is written under a header too and the
/// headers of the old one follow one another with no other header between them; a table also needs a header of
/// its own. Any other entry of the key is removed, dotted keys, a table only the header of a sub-table implies,
/// and a table another header splits among them, and the key is placed as a new one: a line after the last key
/// above the first header, or above that header and its comment when no key stands there, and a table at the
/// end. Every byte outside the edit is kept, and an added line takes the terminator of the line before it.
///
/// A caller writes the result only once [`sets_local_keys`] holds for it.
pub fn upsert_local_keys(
    document: &str,
    values: &[(String, toml::Value)],
) -> Result<Option<String>, TomlError> {
    Document::parse(document)?;
    let mut text = document.to_owned();
    for (key, value) in values {
        text = upsert_key(&text, key, value)?;
    }
    Ok((text != document).then_some(text))
}

/// Whether `edited` parses and holds what `original` holds with each of `values` set over it, and nothing else.
pub fn sets_local_keys(original: &str, edited: &str, values: &[(String, toml::Value)]) -> bool {
    let (Ok(mut expected), Ok(after)) = (
        toml::from_str::<toml::Table>(original),
        toml::from_str::<toml::Table>(edited),
    ) else {
        return false;
    };
    for (key, value) in values {
        expected.insert(key.clone(), value.clone());
    }
    same_table(&expected, &after)
}

/// `document` with the one key set.
fn upsert_key(document: &str, key: &str, value: &toml::Value) -> Result<String, TomlError> {
    let parsed = Document::parse(document)?;
    let held = toml::from_str::<toml::Table>(document)
        .is_ok_and(|table| table.get(key).is_some_and(|held| same_value(held, value)));
    if held {
        return Ok(document.to_owned());
    }
    let mut new = item(value);
    let mut whole = Layout::default();
    whole.collect(parsed.as_table());
    whole.headers.sort_unstable();
    let lines = Lines::of(document, &whole.values);
    let Some(old) = parsed.as_table().get(key) else {
        return Ok(insert(document, &lines, &whole, key, new, "\n"));
    };
    let mut own = Layout::default();
    own.collect_item(old);
    own.headers.sort_unstable();

    match (old, &mut new) {
        (Item::Value(old), Item::Value(new)) => {
            if let Some(span) = old.span() {
                return Ok(splice(document, span, &new.to_string()));
            }
        }
        (Item::Table(table), Item::Table(_) | Item::ArrayOfTables(_))
            if !table.is_dotted() && !table.is_implicit() && whole.adjoin(&own.headers) =>
        {
            if let Item::Table(new) = &mut new {
                // The comment on the header line stays on it.
                if let Some(suffix) = table.decor().suffix().and_then(|raw| raw.span()) {
                    new.decor_mut()
                        .set_suffix(document.get(suffix).unwrap_or_default());
                }
            }
            return Ok(replace_sections(document, &lines, &whole, &own, key, new));
        }
        (Item::ArrayOfTables(_), Item::Table(_) | Item::ArrayOfTables(_))
            if whole.adjoin(&own.headers) =>
        {
            return Ok(replace_sections(document, &lines, &whole, &own, key, new));
        }
        _ => {}
    }

    // Removed from the end, so that the offsets of what is still to be removed hold.
    let first_header = whole.headers.first().copied().unwrap_or(document.len());
    let mut removed: Vec<Range<usize>> = own
        .values
        .iter()
        .filter(|value| value.start < first_header)
        .map(|value| lines.line_start(value.start)..lines.line_end(value.end))
        .chain(
            own.headers
                .iter()
                .map(|header| lines.section(&whole, *header)),
        )
        .collect();
    removed.sort_unstable_by_key(|range| range.start);
    let mut rest = document.to_owned();
    for range in removed.into_iter().rev() {
        rest = splice(&rest, range, "");
    }
    // What is left may hold no line terminator to follow, so the text before the removal gives it.
    let terminator = lines.terminator_at(document.len());
    let parsed = Document::parse(rest.as_str())?;
    let mut whole = Layout::default();
    whole.collect(parsed.as_table());
    whole.headers.sort_unstable();
    let lines = Lines::of(&rest, &whole.values);
    Ok(insert(&rest, &lines, &whole, key, new, terminator))
}

/// `document` with the adjoining sections of the headers of `own` replaced by the table or tables of `new`.
fn replace_sections(
    document: &str,
    lines: &Lines<'_>,
    whole: &Layout,
    own: &Layout,
    key: &str,
    new: Item,
) -> String {
    let (Some(first), Some(last)) = (own.headers.first(), own.headers.last()) else {
        return document.to_owned();
    };
    let range = lines.line_start(*first)..lines.section(whole, *last).end;
    let terminator = lines.terminator_at(lines.line_end(*first));
    let mut text = rendered(key, new, terminator);
    if !document
        .get(range.clone())
        .is_some_and(|old| old.ends_with('\n'))
    {
        text.truncate(text.trim_end_matches(['\r', '\n']).len());
    }
    splice(document, range, &text)
}

/// `document`, which holds no `key`, with it added: a table at the end, and any other value above the first
/// header. An added line ends with `otherwise` when `document` has no terminated line.
fn insert(
    document: &str,
    lines: &Lines<'_>,
    whole: &Layout,
    key: &str,
    new: Item,
    otherwise: &'static str,
) -> String {
    let first_header = whole.headers.first().copied();
    let last_value = whole
        .values
        .iter()
        .filter(|value| first_header.is_none_or(|header| value.start < header))
        .map(|value| value.end)
        .max();
    let is_line = new.is_value();
    let (at, above_header) = match (first_header, last_value) {
        (Some(_), Some(end)) if is_line => (lines.line_end(end), false),
        (Some(header), None) if is_line => (lines.own_comment_start(header), true),
        _ => (document.len(), false),
    };
    let terminator = if document.contains('\n') {
        lines.terminator_at(at)
    } else {
        otherwise
    };
    let before = document.get(..at).unwrap_or(document);
    let content = before.strip_prefix('\u{feff}').unwrap_or(before);

    let mut text = String::new();
    if !content.is_empty() {
        if !content.ends_with('\n') {
            text.push_str(terminator);
        }
        // A blank line parts a new table from what stands above it.
        let blank_above = content
            .strip_suffix('\n')
            .map(|rest| rest.strip_suffix('\r').unwrap_or(rest))
            .is_some_and(|rest| rest.ends_with('\n'));
        if !is_line && !blank_above {
            text.push_str(terminator);
        }
    }
    text.push_str(&rendered(key, new, terminator));
    if above_header {
        text.push_str(terminator);
    }
    splice(document, at..at, &text)
}

/// `text` with `range` replaced by `with`.
fn splice(text: &str, range: Range<usize>, with: &str) -> String {
    let mut spliced = text.to_owned();
    spliced.replace_range(range, with);
    spliced
}

/// The lines that declare `key`, each ended by `terminator`. A newline inside a value stays as it is.
fn rendered(key: &str, new: Item, terminator: &str) -> String {
    let mut document = DocumentMut::new();
    document.insert(key, new);
    let text = document.to_string();
    let mut layout = Layout::default();
    if let Ok(parsed) = Document::parse(text.as_str()) {
        layout.collect(parsed.as_table());
    }
    let mut ended = String::with_capacity(text.len());
    for (offset, character) in text.char_indices() {
        if character == '\n' && !layout.values.iter().any(|value| value.contains(&offset)) {
            ended.push_str(terminator);
        } else {
            ended.push(character);
        }
    }
    ended
}

/// The item a value is written as: a table under a header, a non-empty array of tables under a header each,
/// and any other value on the line of its key.
fn item(value: &toml::Value) -> Item {
    match value {
        toml::Value::Table(table) => Item::Table(header_table(table)),
        toml::Value::Array(array)
            if !array.is_empty() && array.iter().all(toml::Value::is_table) =>
        {
            let mut tables = ArrayOfTables::new();
            for table in array.iter().filter_map(toml::Value::as_table) {
                tables.push(header_table(table));
            }
            Item::ArrayOfTables(tables)
        }
        other => Item::Value(inline_value(other)),
    }
}

fn header_table(table: &toml::Table) -> Table {
    let mut written = Table::new();
    for (key, value) in table {
        written.insert(key, item(value));
    }
    written
}

/// A value as it stands after a `=`.
fn inline_value(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(string) => string.as_str().into(),
        toml::Value::Integer(integer) => (*integer).into(),
        toml::Value::Float(float) => (*float).into(),
        toml::Value::Boolean(boolean) => (*boolean).into(),
        toml::Value::Datetime(datetime) => (*datetime).into(),
        toml::Value::Array(array) => Value::Array(array.iter().map(inline_value).collect()),
        toml::Value::Table(table) => {
            let mut written = InlineTable::new();
            for (key, value) in table {
                written.insert(key, inline_value(value));
            }
            Value::InlineTable(written)
        }
    }
}

/// Whether two tables hold the same keys with the same values.
fn same_table(left: &toml::Table, right: &toml::Table) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .all(|(key, value)| right.get(key).is_some_and(|other| same_value(value, other)))
}

/// Whether two values are the same: equal, but for floats, which are compared by their bits.
fn same_value(left: &toml::Value, right: &toml::Value) -> bool {
    use toml::Value as V;
    match (left, right) {
        (V::Float(left), V::Float(right)) => left.to_bits() == right.to_bits(),
        (V::Array(left), V::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_value(left, right))
        }
        (V::Table(left), V::Table(right)) => same_table(left, right),
        (V::String(left), V::String(right)) => left == right,
        (V::Integer(left), V::Integer(right)) => left == right,
        (V::Boolean(left), V::Boolean(right)) => left == right,
        (V::Datetime(left), V::Datetime(right)) => left == right,
        _ => false,
    }
}

/// The name a block is matched by, or `None` for a block that never matches.
///
/// A `name` key decides alone: a string is the name as it is, an integer is its decimal digits, and a value
/// of any other type gives the block no name. Without a `name` key, a `url` that is a string and not empty
/// gives the name derived from it.
fn effective_name(block: &Table) -> Option<String> {
    match block.get("name") {
        Some(Item::Value(Value::String(name))) => Some(name.value().clone()),
        Some(Item::Value(Value::Integer(name))) => Some(name.value().to_string()),
        Some(_) => None,
        None => match block.get("url")?.as_str()? {
            "" => None,
            url => Some(name_from_url(url).to_owned()),
        },
    }
}

/// The repository name a URL ends with: what follows the last `/` or `:`, whichever is later, once every
/// trailing `/` is gone, and without one trailing `.git`.
pub(crate) fn name_from_url(url: &str) -> &str {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed
        .rsplit_once(['/', ':'])
        .map_or(trimmed, |(_, last)| last);
    last.strip_suffix(".git").unwrap_or(last)
}

/// Where the table headers and the values of a table and of everything below it start and lie.
#[derive(Default)]
struct Layout {
    /// The offset of each table header.
    headers: Vec<usize>,
    /// The range of each value of a key.
    values: Vec<Range<usize>>,
}

impl Layout {
    /// Adds what `table` holds, not the header of `table` itself.
    fn collect(&mut self, table: &Table) {
        for (_, item) in table.iter() {
            self.collect_item(item);
        }
    }

    /// Adds what the item of a key holds, its own headers included.
    fn collect_item(&mut self, item: &Item) {
        match item {
            Item::Value(value) => self.values.extend(value.span()),
            Item::Table(child) => self.collect_table(child),
            Item::ArrayOfTables(children) => {
                for child in children.iter() {
                    self.collect_table(child);
                }
            }
            Item::None => {}
        }
    }

    /// Whether `headers`, in order and some of these, which are in order too, follow one another with no other
    /// header between them.
    fn adjoin(&self, headers: &[usize]) -> bool {
        headers.first().is_some_and(|first| {
            let from = self.headers.partition_point(|header| header < first);
            self.headers
                .get(from..from + headers.len())
                .is_some_and(|run| run == headers)
        })
    }

    /// Adds `table` and what it holds. A table that dotted keys make, or that only the header of a table
    /// below it implies, has no header of its own.
    fn collect_table(&mut self, table: &Table) {
        if !table.is_dotted() && !table.is_implicit() {
            self.headers.extend(table.span().map(|span| span.start));
        }
        self.collect(table);
    }
}

/// The lines of a text, and which of them are comment lines.
struct Lines<'a> {
    text: &'a str,
    /// The offset each line starts at, in order.
    starts: Vec<usize>,
    values: &'a [Range<usize>],
}

impl<'a> Lines<'a> {
    fn of(text: &'a str, values: &'a [Range<usize>]) -> Self {
        // A byte-order mark is no part of the first line: the line starts after it, and the mark is kept.
        let first = text
            .strip_prefix('\u{feff}')
            .map_or(0, |rest| text.len() - rest.len());
        let starts = std::iter::once(first)
            .chain(text.match_indices('\n').map(|(newline, _)| newline + 1))
            .filter(|start| *start < text.len())
            .collect();
        Self {
            text,
            starts,
            values,
        }
    }

    /// Whether the line that starts at `start` is a comment line: its first character after spaces and tabs
    /// is `#`. A line that continues a value, as inside a string of several lines, is none.
    fn is_comment(&self, start: usize) -> bool {
        let inside_a_value = self
            .values
            .iter()
            .any(|value| value.start < start && start < value.end);
        !inside_a_value
            && self
                .text
                .get(start..)
                .is_some_and(|rest| rest.trim_start_matches([' ', '\t']).starts_with('#'))
    }

    /// The offset at which the line that holds `offset` starts.
    fn line_start(&self, offset: usize) -> usize {
        let line = self.starts.partition_point(|start| *start <= offset);
        self.starts
            .get(line.saturating_sub(1))
            .copied()
            .unwrap_or(offset)
    }

    /// The offset after the terminator of the line that holds `offset`, or the end of the text.
    fn line_end(&self, offset: usize) -> usize {
        self.text
            .get(offset..)
            .and_then(|rest| rest.find('\n'))
            .map_or(self.text.len(), |newline| offset + newline + 1)
    }

    /// The lines from the header at `header` through the last value before the next header.
    fn section(&self, whole: &Layout, header: usize) -> Range<usize> {
        let next = whole
            .headers
            .iter()
            .copied()
            .filter(|other| *other > header)
            .min()
            .unwrap_or(self.text.len());
        let last = whole
            .values
            .iter()
            .filter(|value| value.start > header && value.start < next)
            .map(|value| value.end)
            .max()
            .unwrap_or(header);
        self.line_start(header)..self.line_end(last)
    }

    /// The terminator a line added at `offset` takes: that of the line before it, or without one that of the
    /// first line that has one, or a newline.
    fn terminator_at(&self, offset: usize) -> &'static str {
        let before = self.text.get(..offset).unwrap_or(self.text);
        let newline = before.rfind('\n').or_else(|| self.text.find('\n'));
        match newline.and_then(|newline| self.text.get(..newline)) {
            Some(line) if line.ends_with('\r') => "\r\n",
            _ => "\n",
        }
    }

    /// The offset at which the own comment of the header at `header` starts: the start of the first line of
    /// the unbroken run of comment lines directly above the header's line, or of that line without one.
    fn own_comment_start(&self, header: usize) -> usize {
        let line = self.starts.partition_point(|start| *start <= header);
        let above = self.starts.get(..line.saturating_sub(1)).unwrap_or(&[]);
        let comments = above
            .iter()
            .rev()
            .take_while(|start| self.is_comment(**start))
            .count();
        self.starts
            .get(line.saturating_sub(1) - comments)
            .copied()
            .unwrap_or(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "\
# workspace repositories

[[project_repository]]
url = \"https://fixture.invalid/api.git\"

[[project_repository]]
name = \"docs\"
url = \"https://fixture.invalid/docs.git\"
";

    const COMMENTED: &str = "\
# workspace repositories

[[project_repository]]
url = \"https://fixture.invalid/api.git\"
# after api

# second: web
[[project_repository]]
url = \"https://fixture.invalid/web.git\"
# after web

# third: docs
[[project_repository]]
name = \"docs\"
url = \"https://fixture.invalid/docs.git\"
";

    fn project(document: &str, name: &str) -> Option<String> {
        remove_repository_block(document, RepositoryKind::Project, name).map(|removal| removal.text)
    }

    /// Whether the one block of a document with `block_keys` under a project header is matched by `name`.
    fn matches(block_keys: &str, name: &str) -> bool {
        let document = format!("[[project_repository]]\n{block_keys}\n");
        match project(&document, name) {
            Some(rest) => {
                assert_eq!(rest, "", "{block_keys}: {name}");
                true
            }
            None => false,
        }
    }

    #[test]
    fn the_kinds_display_as_a_target_names_them() {
        assert_eq!(RepositoryKind::Project.to_string(), "project");
        assert_eq!(RepositoryKind::Standalone.to_string(), "standalone");
    }

    #[test]
    fn each_error_names_the_value_at_fault() {
        let shape = CatalogError::TargetShape {
            target: "nope".to_owned(),
        };
        let unknown = CatalogError::UnknownKind {
            kind: "other".to_owned(),
        };
        let not_found = CatalogError::NotFound {
            kind: RepositoryKind::Standalone,
            name: "tools".to_owned(),
        };
        let duplicate_path = CatalogError::DuplicatePath {
            path: "vendor".to_owned(),
        };
        let entangled = CatalogError::Entangled {
            kind: RepositoryKind::Project,
            name: "api".to_owned(),
        };

        assert!(shape.to_string().contains("nope"), "{shape}");
        assert!(unknown.to_string().contains("other"), "{unknown}");
        assert_eq!(
            duplicate_path.to_string(),
            "a standalone repository at vendor is declared"
        );
        let text = entangled.to_string();
        assert!(text.contains("project") && text.contains("api"), "{text}");
        let text = not_found.to_string();
        assert!(
            text.contains("standalone") && text.contains("tools"),
            "{text}"
        );
    }

    #[test]
    fn a_middle_block_goes_with_its_own_comment_and_leaves_the_next_block_s() {
        let expected = "\
# workspace repositories

[[project_repository]]
url = \"https://fixture.invalid/api.git\"
# after api

# third: docs
[[project_repository]]
name = \"docs\"
url = \"https://fixture.invalid/docs.git\"
";

        assert_eq!(project(COMMENTED, "web").as_deref(), Some(expected));
    }

    #[test]
    fn the_last_commented_block_goes_from_its_own_comment_to_the_end_of_the_file() {
        let expected = "\
# workspace repositories

[[project_repository]]
url = \"https://fixture.invalid/api.git\"
# after api

# second: web
[[project_repository]]
url = \"https://fixture.invalid/web.git\"
# after web

";

        assert_eq!(project(COMMENTED, "docs").as_deref(), Some(expected));
    }

    #[test]
    fn the_first_commented_block_goes_with_what_follows_it_up_to_the_next_block_s_comment() {
        let expected = "\
# workspace repositories

# second: web
[[project_repository]]
url = \"https://fixture.invalid/web.git\"
# after web

# third: docs
[[project_repository]]
name = \"docs\"
url = \"https://fixture.invalid/docs.git\"
";

        assert_eq!(project(COMMENTED, "api").as_deref(), Some(expected));
    }

    #[test]
    fn the_last_plain_block_leaves_the_blank_line_that_stood_above_it() {
        let expected = "\
# workspace repositories

[[project_repository]]
url = \"https://fixture.invalid/api.git\"

";

        assert_eq!(project(PLAIN, "docs").as_deref(), Some(expected));
    }

    #[test]
    fn a_comment_run_directly_above_the_header_is_removed_with_the_block() {
        let document = "\
top = 1

# about b
# more about b
[[project_repository]]
name = \"b\"
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("top = 1\n\n[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn a_comment_run_a_blank_line_above_the_header_is_kept_with_that_blank_line() {
        let document = "\
top = 1
# not about b

[[project_repository]]
name = \"b\"
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("top = 1\n# not about b\n\n[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn comment_lines_after_the_last_key_and_above_a_blank_line_are_removed() {
        let document = "\
[[project_repository]]
name = \"b\"
# trailing
# more trailing

[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn of_two_comment_runs_after_the_last_key_the_one_above_the_next_header_is_kept() {
        let document = "\
[[project_repository]]
name = \"b\"
# trailing

# about c
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("# about c\n[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn comment_lines_between_the_last_key_and_the_next_header_are_the_next_header_s() {
        let document = "\
[[project_repository]]
name = \"b\"
# about c
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("# about c\n[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn without_comments_the_block_goes_from_its_header_to_the_next_header() {
        let document = "\
top = 1
[[project_repository]]
name = \"b\"
[other]
key = 2
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("top = 1\n[other]\nkey = 2\n")
        );
    }

    #[test]
    fn two_blank_lines_above_the_own_comment_are_both_kept() {
        let document = "\
top = 1


# about b
[[project_repository]]
name = \"b\"
";

        assert_eq!(project(document, "b").as_deref(), Some("top = 1\n\n\n"));
    }

    #[test]
    fn two_blank_lines_between_the_last_key_and_the_next_header_s_comment_are_both_removed() {
        let document = "\
[[project_repository]]
name = \"b\"


# about c
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("# about c\n[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn the_only_block_of_a_file_leaves_what_stood_above_it() {
        let document = "\
env_aliases = [\"one\"]

[[project_repository]]
url = \"https://fixture.invalid/api.git\"
";

        assert_eq!(
            project(document, "api").as_deref(),
            Some("env_aliases = [\"one\"]\n\n")
        );
    }

    #[test]
    fn a_block_is_matched_by_its_explicit_name_and_not_by_the_name_of_its_url() {
        let keys = "name = \"docs\"\nurl = \"https://fixture.invalid/manual.git\"";

        assert!(matches(keys, "docs"));
        assert!(!matches(keys, "manual"));
    }

    #[test]
    fn a_block_with_neither_name_nor_url_never_matches() {
        for name in ["", "branch", "main"] {
            assert!(!matches("branch = \"main\"", name), "{name:?}");
        }
    }

    /// Asserts that a block with only `url` is matched by `name` and by none of `others`.
    fn assert_url_name(url: &str, name: &str, others: &[&str]) {
        let keys = format!("url = \"{url}\"");

        assert!(matches(&keys, name), "{url}: {name}");
        for other in others {
            assert!(!matches(&keys, other), "{url}: {other}");
        }
    }

    #[test]
    fn a_url_that_ends_in_dot_git_gives_its_last_segment_without_it() {
        assert_url_name(
            "https://host/org/api.git",
            "api",
            &["api.git", "org/api", "org", "host", ""],
        );
    }

    #[test]
    fn a_url_that_ends_in_a_slash_gives_the_segment_before_it() {
        assert_url_name("https://host/org/api/", "api", &["", "api/", "org", "host"]);
    }

    #[test]
    fn a_url_with_only_a_colon_gives_what_follows_the_colon() {
        assert_url_name("host:api.git", "api", &["host", "host:api", "api.git", ""]);
    }

    #[test]
    fn a_url_with_a_colon_and_then_a_slash_gives_what_follows_the_slash() {
        assert_url_name(
            "git@host:org/api.git",
            "api",
            &["org/api", "org", "git@host", "api.git", ""],
        );
    }

    #[test]
    fn a_url_with_a_slash_and_then_a_colon_gives_what_follows_the_colon() {
        assert_url_name("host/a:b.git", "b", &["a:b", "a", "host", "b.git", ""]);
    }

    #[test]
    fn a_url_of_a_host_alone_gives_the_host() {
        assert_url_name("https://host/", "host", &["", "https", "//host", "host/"]);
    }

    #[test]
    fn only_one_trailing_dot_git_is_dropped() {
        assert_url_name("https://host/api.git.git", "api.git", &["api"]);
    }

    #[test]
    fn an_empty_name_is_the_name_and_the_url_is_not_consulted() {
        let keys = "name = \"\"\nurl = \"https://host/org/api.git\"";

        assert!(!matches(keys, "api"));
        assert!(matches(keys, ""));
    }

    #[test]
    fn an_integer_name_is_matched_by_its_decimal_digits() {
        assert!(matches("name = 7", "7"));
        assert!(!matches("name = 7", "07"));
        assert!(matches("name = 0x10\nurl = \"https://host/api.git\"", "16"));
        assert!(!matches(
            "name = 0x10\nurl = \"https://host/api.git\"",
            "api"
        ));
    }

    #[test]
    fn an_empty_url_without_a_name_never_matches() {
        for name in ["", "url"] {
            assert!(!matches("url = \"\"", name), "{name:?}");
        }
    }

    #[test]
    fn a_name_or_a_url_of_another_type_gives_the_block_no_name() {
        let url = "url = \"https://host/api.git\"";
        for name in ["true", "1.5", "[\"api\"]", "{ a = 1 }", "1979-05-27"] {
            let keys = format!("name = {name}\n{url}");
            for target in ["api", name, "", "a"] {
                assert!(!matches(&keys, target), "{keys}: {target}");
            }
        }
        for target in ["7", "", "url"] {
            assert!(!matches("url = 7", target), "{target}");
        }
    }

    #[test]
    fn of_two_blocks_with_one_name_only_the_first_is_removed() {
        let document = "\
[[project_repository]]
name = \"twin\"
branch = \"first\"

[[project_repository]]
name = \"twin\"
branch = \"second\"
";

        assert_eq!(
            project(document, "twin").as_deref(),
            Some("[[project_repository]]\nname = \"twin\"\nbranch = \"second\"\n")
        );
    }

    #[test]
    fn a_standalone_target_leaves_a_project_block_of_the_same_name_alone() {
        let document = "\
[[project_repository]]
name = \"tools\"

[[standalone_repository]]
name = \"tools\"
";

        assert_eq!(
            remove_repository_block(document, RepositoryKind::Standalone, "tools"),
            Some(BlockRemoval {
                text: "[[project_repository]]\nname = \"tools\"\n\n".to_owned(),
                index: 0,
            })
        );
        assert_eq!(
            project(document, "tools").as_deref(),
            Some("[[standalone_repository]]\nname = \"tools\"\n")
        );
    }

    #[test]
    fn a_file_without_a_final_newline_keeps_that() {
        let document = "\
[[project_repository]]
name = \"b\"

[[project_repository]]
name = \"c\"";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("[[project_repository]]\nname = \"c\"")
        );
        assert_eq!(
            project(document, "c").as_deref(),
            Some("[[project_repository]]\nname = \"b\"\n\n")
        );
    }

    #[test]
    fn a_comment_line_indented_with_a_tab_is_a_comment_line() {
        let document = "\
top = 1
\t# about b
 \t # more about b
[[project_repository]]
name = \"b\"
\t# about c
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("top = 1\n\t# about c\n[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn no_matching_block_is_none() {
        assert_eq!(project(COMMENTED, "nope"), None);
        assert_eq!(project(COMMENTED, ""), None);
        assert_eq!(project(COMMENTED, "Docs"), None);
        assert_eq!(
            remove_repository_block(COMMENTED, RepositoryKind::Standalone, "docs"),
            None
        );
        assert_eq!(project("", "docs"), None);
        assert_eq!(project("# nothing declared\n", "docs"), None);
    }

    #[test]
    fn a_repository_array_written_inline_holds_no_block() {
        let document = "project_repository = [{ name = \"docs\" }]\n";

        assert_eq!(project(document, "docs"), None);
    }

    #[test]
    fn a_text_that_is_not_toml_holds_no_block() {
        assert_eq!(project("[[project_repository]]\nname = \n", "docs"), None);
    }

    #[test]
    fn a_sub_table_of_the_block_is_removed_with_it() {
        let document = "\
[[project_repository]]
name = \"b\"
# about the options
[project_repository.options]
depth = 1

[[project_repository.mirror]]
url = \"https://host/mirror.git\"

# about c
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("# about c\n[[project_repository]]\nname = \"c\"\n")
        );
    }

    #[test]
    fn a_sub_table_of_the_block_before_the_range_s_end_is_not_the_next_header() {
        let document = "\
[[project_repository]]
name = \"b\"
[project_repository.options]
depth = 1
[other]
key = 2
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("[other]\nkey = 2\n")
        );
    }

    #[test]
    fn a_line_of_a_string_that_starts_with_a_hash_is_no_comment_line() {
        let document = "\
[[project_repository]]
name = \"a\"
note = \"\"\"
# inside the string of a\"\"\"
[[project_repository]]
name = \"b\"
note = \"\"\"
# inside the string of b\"\"\"
[[project_repository]]
name = \"c\"
";

        assert_eq!(
            project(document, "b").as_deref(),
            Some(
                "[[project_repository]]\nname = \"a\"\nnote = \"\"\"\n# inside the string of a\"\"\"\n\
                 [[project_repository]]\nname = \"c\"\n"
            )
        );
    }

    #[test]
    fn lines_that_end_in_a_carriage_return_are_kept_as_they_are() {
        let document = "top = 1\r\n# about b\r\n[[project_repository]]\r\nname = \"b\"\r\n\r\n\
                        # about c\r\n[[project_repository]]\r\nname = \"c\"\r\n";

        assert_eq!(
            project(document, "b").as_deref(),
            Some("top = 1\r\n# about c\r\n[[project_repository]]\r\nname = \"c\"\r\n")
        );
    }

    const API: &str = "[[project_repository]]\nurl = \"h/api.git\"\n";
    const WEB: &str = "[[project_repository]]\nurl = \"h/web.git\"\n";
    const TOOL: &str = "[tool]\nx = 1\n";
    const EXTRA: &str = "[project_repository.extra]\nk = 1\n";

    #[test]
    fn a_sub_table_of_the_block_after_another_table_is_removed_with_it() {
        let document = [API, TOOL, EXTRA, WEB].concat();

        assert_eq!(project(&document, "api"), Some([TOOL, WEB].concat()));
    }

    #[test]
    fn a_detached_sub_table_does_not_pass_to_the_block_before_the_removed_one() {
        let document = [WEB, API, TOOL, EXTRA].concat();

        assert_eq!(project(&document, "api"), Some([WEB, TOOL].concat()));
    }

    #[test]
    fn a_detached_sub_table_of_the_only_block_leaves_no_table_of_the_array_s_name() {
        let document = [API, TOOL, EXTRA].concat();

        assert_eq!(project(&document, "api").as_deref(), Some(TOOL));
    }

    #[test]
    fn two_detached_sub_tables_are_both_removed() {
        let document = [
            API,
            TOOL,
            EXTRA,
            "[other]\ny = 2\n",
            "[[project_repository.mirror]]\nurl = \"m\"\n",
            "[last]\nz = 3\n",
        ]
        .concat();

        assert_eq!(
            project(&document, "api"),
            Some([TOOL, "[other]\ny = 2\n", "[last]\nz = 3\n"].concat())
        );
    }

    #[test]
    fn a_detached_sub_table_ends_before_the_own_comment_of_the_next_block() {
        let document = [
            API,
            TOOL,
            "# above extra\n",
            EXTRA,
            "# after extra\n\n# about web\n",
            WEB,
        ]
        .concat();

        assert_eq!(
            project(&document, "api"),
            Some([TOOL, "# above extra\n", "# about web\n", WEB].concat())
        );
    }

    #[test]
    fn a_byte_order_mark_before_a_header_on_the_first_line_is_kept() {
        let document = ["\u{feff}", API, "\n", WEB].concat();

        assert_eq!(project(&document, "api"), Some(["\u{feff}", WEB].concat()));
    }

    #[test]
    fn a_comment_on_the_first_line_after_a_byte_order_mark_is_the_block_s_own() {
        let document = ["\u{feff}# about api\n", API, "\n", WEB].concat();

        assert_eq!(project(&document, "api"), Some(["\u{feff}", WEB].concat()));
    }

    #[test]
    fn characters_of_several_bytes_before_and_inside_the_block_are_counted_as_bytes() {
        let document = "\
title = \"Büro – 事務所\"

# zweites: wéb ☃
[[project_repository]]
name = \"wéb\"
note = \"雪 ❄\"

# drittes: ünï
[[project_repository]]
name = \"ünï\"
";

        assert_eq!(
            project(document, "wéb").as_deref(),
            Some(
                "title = \"Büro – 事務所\"\n\n# drittes: ünï\n[[project_repository]]\nname = \"ünï\"\n"
            )
        );
    }

    #[test]
    fn the_removal_names_the_position_of_the_block_among_those_of_its_kind() {
        let document = [API, "[[standalone_repository]]\nurl = \"h/web.git\"\n", WEB].concat();
        let index = |kind, name| {
            remove_repository_block(&document, kind, name).map(|removal| removal.index)
        };

        assert_eq!(index(RepositoryKind::Project, "api"), Some(0));
        assert_eq!(index(RepositoryKind::Project, "web"), Some(1));
        assert_eq!(index(RepositoryKind::Standalone, "web"), Some(0));
    }

    #[test]
    fn a_text_less_the_block_at_the_index_lacks_that_block() {
        let kind = RepositoryKind::Project;
        let both = [TOOL, API, WEB].concat();

        assert!(lacks_one_block(&both, &[TOOL, WEB].concat(), kind, 0));
        assert!(lacks_one_block(&both, &[TOOL, API].concat(), kind, 1));
        assert!(lacks_one_block(&[TOOL, API].concat(), TOOL, kind, 0));
        assert!(lacks_one_block(&[API, API].concat(), API, kind, 0));
        assert!(lacks_one_block(&[API, API].concat(), API, kind, 1));
    }

    #[test]
    fn a_text_less_another_block_than_the_one_at_the_index_does_not_lack_that_block() {
        let kind = RepositoryKind::Project;
        let both = [TOOL, API, WEB].concat();

        assert!(!lacks_one_block(&both, &[TOOL, WEB].concat(), kind, 1));
        assert!(!lacks_one_block(&both, &[TOOL, API].concat(), kind, 0));
        assert!(!lacks_one_block(&both, &[TOOL, WEB].concat(), kind, 2));
        assert!(!lacks_one_block(&[TOOL, API].concat(), TOOL, kind, 1));
        assert!(!lacks_one_block(&both, &[TOOL, API].concat(), kind, 5));
    }

    #[test]
    fn floats_are_the_same_by_their_bits() {
        let kind = RepositoryKind::Project;
        let with = |float: &str| format!("[tool]\nx = {float}\n{API}");
        let without = |float: &str| format!("[tool]\nx = {float}\n");

        for float in ["nan", "+nan", "-nan", "inf", "-inf", "0.0", "-0.0", "1.5"] {
            assert!(
                lacks_one_block(&with(float), &without(float), kind, 0),
                "{float}"
            );
        }
        for (before, after) in [
            ("0.0", "-0.0"),
            ("inf", "-inf"),
            ("1.5", "1.25"),
            ("1.0", "1"),
        ] {
            assert!(
                !lacks_one_block(&with(before), &without(after), kind, 0),
                "{before} {after}"
            );
        }
    }

    #[test]
    fn a_difference_inside_a_nested_table_or_array_is_a_difference() {
        let kind = RepositoryKind::Project;
        let with = |value: &str| format!("[tool]\nx = {value}\n{API}");
        let without = |value: &str| format!("[tool]\nx = {value}\n");

        for value in [
            "[1, [2.5, nan], { a = [-0.0] }]",
            "{ a = { b = [nan] } }",
            "1979-05-27T07:32:00Z",
        ] {
            assert!(
                lacks_one_block(&with(value), &without(value), kind, 0),
                "{value}"
            );
        }
        for (before, after) in [
            ("[1, 2]", "[1, 3]"),
            ("[1, 2]", "[1]"),
            ("[1]", "[1, 2]"),
            ("[[1.5, nan]]", "[[1.5, 0.0]]"),
            ("[{ a = [0.0] }]", "[{ a = [-0.0] }]"),
            ("{ a = { b = 1 } }", "{ a = { b = 2 } }"),
            ("{ a = 1 }", "{ b = 1 }"),
            ("1979-05-27", "1979-05-28"),
            ("1979-05-27T07:32:00Z", "1979-05-27T07:32:00"),
        ] {
            assert!(
                !lacks_one_block(&with(before), &without(after), kind, 0),
                "{before} {after}"
            );
        }

        let kept = |value: u8| format!("{WEB}[[project_repository.items]]\nv = {value}\n");
        assert!(lacks_one_block(
            &[API, &kept(1)].concat(),
            &kept(1),
            kind,
            0
        ));
        assert!(!lacks_one_block(
            &[API, &kept(1)].concat(),
            &kept(2),
            kind,
            0
        ));
    }

    #[test]
    fn a_text_that_differs_otherwise_does_not_lack_one_block() {
        let kind = RepositoryKind::Project;
        let both = [TOOL, API, WEB].concat();
        let cases = [
            ("the same text", both.clone()),
            ("both blocks gone", TOOL.to_owned()),
            ("another key gone", [API].concat()),
            ("another key changed", ["[tool]\nx = 2\n", WEB].concat()),
            ("another key added", [TOOL, "y = 1\n", WEB].concat()),
            ("the other block changed", [TOOL, WEB, "k = 1\n"].concat()),
            ("a block more", [TOOL, WEB, API, WEB].concat()),
            ("no TOML", [TOOL, "[[project_repository\n"].concat()),
            (
                "an empty array",
                ["project_repository = []\n", TOOL].concat(),
            ),
            ("a table of the array's name", [TOOL, EXTRA].concat()),
        ];

        for (case, edited) in cases {
            assert!(!lacks_one_block(&both, &edited, kind, 0), "{case}");
        }
        assert!(!lacks_one_block("[[project_repository\n", TOOL, kind, 0));
        assert!(!lacks_one_block(TOOL, TOOL, kind, 0), "no array before");
        assert!(
            !lacks_one_block(&both, &[TOOL, API].concat(), RepositoryKind::Standalone, 1),
            "the other array"
        );
    }

    mod addition {
        use super::*;

        fn new_block<'a>(kind: RepositoryKind, url: &'a str) -> NewBlock<'a> {
            NewBlock {
                kind,
                name: None,
                url,
                main_branch: None,
                pinned: false,
                path: None,
                prefix: None,
                r#ref: None,
                git_excludes: &[],
                cmd: &[],
            }
        }

        fn keys(table: &Table) -> Vec<&str> {
            table.iter().map(|(key, _)| key).collect()
        }

        #[test]
        fn a_bare_block_holds_the_url_only() {
            let block = new_block(RepositoryKind::Project, "u");

            assert_eq!(keys(&block_table(&block)), ["url"]);
        }

        #[test]
        fn each_project_key_appears_when_its_condition_holds_in_order() {
            let excludes = vec!["a".to_owned(), "b".to_owned()];
            let cmd = vec!["c".to_owned()];
            let block = NewBlock {
                name: Some(""),
                main_branch: Some("dev"),
                pinned: true,
                path: Some("ignored"),
                git_excludes: &excludes,
                cmd: &cmd,
                ..new_block(RepositoryKind::Project, "u")
            };

            let table = block_table(&block);

            assert_eq!(
                keys(&table),
                [
                    "name",
                    "url",
                    "main_branch",
                    "pinned",
                    "git_excludes",
                    "cmd"
                ]
            );
            assert_eq!(table["name"].as_str(), Some(""));
            assert_eq!(table["pinned"].as_bool(), Some(true));
        }

        #[test]
        fn the_standalone_keys_follow_the_shared_ones() {
            let block = NewBlock {
                name: Some("n"),
                main_branch: Some("m"),
                pinned: true,
                path: Some(""),
                prefix: Some("p"),
                r#ref: Some("r"),
                ..new_block(RepositoryKind::Standalone, "u")
            };

            assert_eq!(
                keys(&block_table(&block)),
                ["name", "url", "main_branch", "path", "prefix", "ref"]
            );
        }

        fn appended(document: &str, block: &NewBlock<'_>) -> String {
            let text = append_repository_block(document, block).expect("appended");
            let before: toml::Table = toml::from_str(document).expect("original parses");
            let mut after: toml::Table = toml::from_str(&text).expect("result parses");
            let key = block.kind.array_key();
            let Some(toml::Value::Array(blocks)) = after.remove(key) else {
                panic!("no array: {text}");
            };
            let mut expected_rest = before;
            let old = match expected_rest.remove(key) {
                Some(toml::Value::Array(old)) => old,
                _ => Vec::new(),
            };
            assert_eq!(blocks.len(), old.len() + 1, "{text}");
            assert_eq!(blocks[..old.len()], old[..]);
            assert_eq!(blocks[old.len()]["url"].as_str(), Some(block.url));
            assert_eq!(after, expected_rest, "{text}");
            text
        }

        #[test]
        fn the_block_is_appended_to_every_shape_of_file() {
            let block = new_block(RepositoryKind::Project, "u");
            for document in [
                "",
                "[[standalone_repository]]\nurl = \"s\"\n",
                PLAIN,
                "[[project_repository]]\nurl = \"a\"\n[project_repository.sub]\nx = 1\n",
            ] {
                appended(document, &block);
            }
        }

        #[test]
        fn an_array_that_is_no_array_of_tables_is_refused() {
            let block = new_block(RepositoryKind::Project, "u");
            for document in [
                "project_repository = []\n",
                "project_repository = [{ url = \"x\" }]\n",
                "project_repository = 1\n",
            ] {
                assert_eq!(
                    append_repository_block(document, &block),
                    Err(NotArrayOfTables)
                );
            }
        }

        #[test]
        fn comments_elsewhere_are_kept() {
            let document = "# top\nx = 1 # trailing\n\n# above table\n[t]\ny = 2\n";

            let text = appended(document, &new_block(RepositoryKind::Standalone, "u"));

            for kept in ["# top", "# trailing", "# above table"] {
                assert!(text.contains(kept), "{text}");
            }
        }
    }
}

#[cfg(test)]
mod set_ref_tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn set(document: &str, name: &str) -> Option<String> {
        set_standalone_ref(document, name, SHA).map(|set| set.text)
    }

    fn line() -> String {
        format!("ref = \"{SHA}\"")
    }

    #[test]
    fn the_key_follows_the_last_key_and_a_comment_of_the_next_block_stays_below() {
        let document = "[[standalone_repository]]\nname = \"a\"\nurl = \"u\" # why\n\n# next\n[[standalone_repository]]\nname = \"b\"\n";

        assert_eq!(
            set(document, "a").unwrap(),
            format!(
                "[[standalone_repository]]\nname = \"a\"\nurl = \"u\" # why\n{}\n\n# next\n[[standalone_repository]]\nname = \"b\"\n",
                line()
            )
        );
    }

    #[test]
    fn a_block_is_matched_by_the_name_of_its_url() {
        let document = "[[standalone_repository]]\nurl = \"git@h:o/tools.git\"\n";

        assert_eq!(
            set(document, "tools").unwrap(),
            format!(
                "[[standalone_repository]]\nurl = \"git@h:o/tools.git\"\n{}\n",
                line()
            )
        );
    }

    #[test]
    fn a_multi_line_value_ends_the_section_at_its_own_end() {
        let document = "[[standalone_repository]]\nname = \"a\"\ncmd = [\n  \"x\",\n]\n";

        assert_eq!(
            set(document, "a").unwrap(),
            format!(
                "[[standalone_repository]]\nname = \"a\"\ncmd = [\n  \"x\",\n]\n{}\n",
                line()
            )
        );
    }

    #[test]
    fn the_key_goes_before_a_sub_table_of_the_block() {
        let document =
            "[[standalone_repository]]\nname = \"a\"\n[standalone_repository.env]\nk = \"v\"\n";

        assert_eq!(
            set(document, "a").unwrap(),
            format!(
                "[[standalone_repository]]\nname = \"a\"\n{}\n[standalone_repository.env]\nk = \"v\"\n",
                line()
            )
        );
    }

    #[test]
    fn a_carriage_return_line_feed_file_gets_the_same_terminator() {
        let document = "[[standalone_repository]]\r\nname = \"a\"\r\n";

        assert_eq!(
            set(document, "a").unwrap(),
            format!(
                "[[standalone_repository]]\r\nname = \"a\"\r\n{}\r\n",
                line()
            )
        );
    }

    #[test]
    fn a_last_line_without_a_terminator_gets_a_newline_before_the_key() {
        let document = "[[standalone_repository]]\nname = \"a\"";

        assert_eq!(
            set(document, "a").unwrap(),
            format!("[[standalone_repository]]\nname = \"a\"\n{}", line())
        );
    }

    #[test]
    fn a_byte_order_mark_is_kept() {
        let document = "\u{feff}[[standalone_repository]]\nname = \"a\"\n";

        assert_eq!(
            set(document, "a").unwrap(),
            format!(
                "\u{feff}[[standalone_repository]]\nname = \"a\"\n{}\n",
                line()
            )
        );
    }

    #[test]
    fn no_match_an_inline_array_and_a_bad_document_give_none() {
        assert_eq!(set("[[standalone_repository]]\nname = \"a\"\n", "b"), None);
        assert_eq!(
            set("standalone_repository = [{ name = \"a\" }]\n", "a"),
            None
        );
        assert_eq!(set("= nope", "a"), None);
        assert_eq!(set("[[project_repository]]\nname = \"a\"\n", "a"), None);
    }

    #[test]
    fn the_guard_passes_one_ref_and_nothing_else() {
        let original =
            "[[standalone_repository]]\nname = \"a\"\n[[standalone_repository]]\nname = \"b\"\n";
        let edited = set_standalone_ref(original, "b", SHA).unwrap();

        assert_eq!(edited.index, 1);
        assert!(adds_one_ref(original, &edited.text, 1, SHA));
        assert!(!adds_one_ref(original, &edited.text, 0, SHA));
        assert!(!adds_one_ref(original, original, 1, SHA));
        assert!(!adds_one_ref(
            original,
            &format!("{}x = 1\n", edited.text),
            1,
            SHA
        ));
        assert!(!adds_one_ref(original, &edited.text, 1, "other"));
        assert!(!adds_one_ref(original, "= nope", 1, SHA));
    }

    #[test]
    fn the_guard_refuses_a_block_that_already_holds_a_ref() {
        let original = "[[standalone_repository]]\nname = \"a\"\nref = \"v1\"\n";
        let edited = format!("{original}{}\n", line());

        assert!(!adds_one_ref(original, &edited, 0, SHA));
    }
}

#[cfg(test)]
mod upsert_tests {
    use super::*;

    /// The pairs of a TOML text, in its order.
    fn pairs(text: &str) -> Vec<(String, toml::Value)> {
        toml::from_str::<toml::Table>(text)
            .expect("values")
            .into_iter()
            .collect()
    }

    /// The edited text, or `None` for no change, checked to hold the values of `document` with those of
    /// `values` set over them.
    fn upsert(document: &str, values: &str) -> Option<String> {
        let values = pairs(values);
        let edited = upsert_local_keys(document, &values).expect("a document");
        let after = edited.as_deref().unwrap_or(document);
        assert!(sets_local_keys(document, after, &values), "{after:?}");
        edited
    }

    #[track_caller]
    fn assert_edit(document: &str, values: &str, expected: &str) {
        assert_eq!(upsert(document, values).as_deref(), Some(expected));
    }

    const LOCAL: &str = "\
# machine local
base_port = 4000 # allotted
service_prefix = 'x'

# who commits
[git.user]
name = \"a\"
";

    #[test]
    fn an_integer_is_edited_where_it_stands_with_its_comment_and_all_else_kept() {
        assert_edit(LOCAL, "base_port = 5000", &LOCAL.replace("4000", "5000"));
    }

    #[test]
    fn a_new_scalar_goes_after_the_last_key_above_the_first_table() {
        assert_edit(
            "# top\nx = 1\n\n# t\n[t]\ny = 2\n",
            "base_port = 5000",
            "# top\nx = 1\nbase_port = 5000\n\n# t\n[t]\ny = 2\n",
        );
    }

    #[test]
    fn a_new_scalar_with_no_key_above_goes_before_the_first_table_and_its_comment() {
        for header in ["[t]", "[[t]]", "[t.u]"] {
            assert_edit(
                &format!("# file\n\n# t\n{header}\ny = 2\n"),
                "base_port = 5000",
                &format!("# file\n\nbase_port = 5000\n\n# t\n{header}\ny = 2\n"),
            );
        }
    }

    #[test]
    fn a_new_scalar_in_a_file_without_tables_goes_at_the_end() {
        assert_edit("x = 1", "y = 2", "x = 1\ny = 2\n");
        assert_edit("x = 1\n# end\n", "y = 2", "x = 1\n# end\ny = 2\n");
    }

    #[test]
    fn a_new_table_goes_at_the_end_after_one_blank_line() {
        let expected = "x = 1\n\n[git]\nname = \"n\"\n";
        for document in ["x = 1", "x = 1\n", "x = 1\n\n"] {
            assert_edit(document, "[git]\nname = 'n'", expected);
        }
    }

    #[test]
    fn a_nested_table_and_an_array_of_tables_are_written_under_headers() {
        assert_edit(
            "",
            "[git.user]\nname = 'n'\n[[mirror]]\nurl = 'u'",
            "[git]\n\n[git.user]\nname = \"n\"\n\n[[mirror]]\nurl = \"u\"\n",
        );
    }

    #[test]
    fn an_inline_table_replaced_by_a_table_is_removed_and_placed_at_the_end() {
        assert_edit(
            "# c\ngit = { name = \"a\" } # g\nx = 1\n\n[t]\ny = 2\n",
            "[git]\nname = 'b'",
            "# c\nx = 1\n\n[t]\ny = 2\n\n[git]\nname = \"b\"\n",
        );
    }

    #[test]
    fn a_table_replaced_by_a_scalar_is_removed_and_placed_above_the_first_table() {
        assert_edit(
            "x = 1\n[k]\na = 1\n# kept\n[t]\ny = 2\n",
            "k = 3",
            "x = 1\nk = 3\n# kept\n[t]\ny = 2\n",
        );
    }

    #[test]
    fn a_table_is_replaced_where_it_stands_with_its_header_comment() {
        assert_edit(
            "# above\n[git] # mine\n# inside\nname = \"a\"\n\n# next\n[t]\ny = 2\n",
            "[git]\nname = 'b'",
            "# above\n[git] # mine\nname = \"b\"\n\n# next\n[t]\ny = 2\n",
        );
    }

    #[test]
    fn a_table_is_replaced_with_the_sub_tables_that_adjoin_it() {
        assert_edit(
            "[git]\na = 1\n[git.user]\nname = \"a\"\n[t]\ny = 2\n",
            "[git]\na = 2",
            "[git]\na = 2\n[t]\ny = 2\n",
        );
    }

    #[test]
    fn an_array_of_tables_is_replaced_where_it_stands() {
        assert_edit(
            "[[m]]\nu = 1\n[[m]]\nu = 2\n[t]\ny = 2\n",
            "[[m]]\nu = 3",
            "[[m]]\nu = 3\n[t]\ny = 2\n",
        );
    }

    #[test]
    fn a_split_array_of_tables_is_removed_and_placed_at_the_end() {
        assert_edit(
            "[[m]]\nu = 1\n[t]\ny = 2\n[[m]]\nu = 2\n",
            "[[m]]\nu = 3",
            "[t]\ny = 2\n\n[[m]]\nu = 3\n",
        );
    }

    #[test]
    fn a_table_replaced_at_the_end_of_an_unterminated_file_leaves_it_unterminated() {
        assert_edit("[git]\nn = 1", "[git]\nn = 2", "[git]\nn = 2");
    }

    #[test]
    fn a_line_added_above_a_header_on_the_first_line_takes_the_terminator_of_the_file() {
        assert_edit("[t]\r\ny = 2\r\n", "x = 1", "x = 1\r\n\r\n[t]\r\ny = 2\r\n");
    }

    #[test]
    fn a_new_table_after_a_blank_line_of_a_carriage_return_file_gets_no_second_one() {
        assert_edit(
            "x = 1\r\n\r\n",
            "[git]\nn = 1",
            "x = 1\r\n\r\n[git]\r\nn = 1\r\n",
        );
    }

    #[test]
    fn dotted_keys_a_super_table_and_a_split_table_are_removed_and_placed_at_the_end() {
        let written = "[git]\nn = 2\n";
        for (document, kept) in [
            ("git.n = 1\nx = 1\ngit.e = 1\n", "x = 1\n\n"),
            ("[git.user]\nn = 1\n[t]\ny = 2\n", "[t]\ny = 2\n\n"),
            (
                "[git]\nn = 1\n[t]\ny = 2\n[git.user]\ne = 1\n",
                "[t]\ny = 2\n\n",
            ),
        ] {
            assert_edit(document, "[git]\nn = 2", &format!("{kept}{written}"));
        }
    }

    #[test]
    fn values_already_held_answer_no_document() {
        let values = "base_port = 4000\nservice_prefix = 'x'\n[git.user]\nname = 'a'";

        assert_eq!(upsert(LOCAL, values), None);
        assert_eq!(upsert("git = { n = 1 }\n", "[git]\nn = 1"), None);
        assert_eq!(upsert("", ""), None);
    }

    #[test]
    fn a_value_of_another_type_is_another_value() {
        assert_edit("x = 1\n", "x = 1.0", "x = 1.0\n");
    }

    #[test]
    fn carriage_return_line_feed_ends_every_line_held_and_added() {
        assert_edit(
            "x = 1\r\n[t]\r\ny = 2\r\n",
            "x = 3\nb = 4\n[git]\nn = 'n'",
            "x = 3\r\nb = 4\r\n[t]\r\ny = 2\r\n\r\n[git]\r\nn = \"n\"\r\n",
        );
        assert_edit(
            "[git]\r\nn = 1\r\n[t]\r\n",
            "[git]\nn = 2",
            "[git]\r\nn = 2\r\n[t]\r\n",
        );
    }

    #[test]
    fn a_key_placed_again_keeps_the_terminator_of_a_file_it_was_all_of() {
        assert_edit("[k]\r\na = 1\r\n", "k = 2", "k = 2\r\n");
    }

    #[test]
    fn mixed_line_endings_are_each_kept() {
        assert_edit(
            "a = 1\r\nb = 2\nc = 3\r\n",
            "b = 4",
            "a = 1\r\nb = 4\nc = 3\r\n",
        );
    }

    #[test]
    fn a_newline_inside_a_new_value_is_not_a_line_terminator() {
        let edited = upsert("x = 1\r\n", "s = \"a\\nb\"").expect("edited");

        assert!(edited.contains("a\nb"), "{edited:?}");
        assert!(edited.ends_with("\r\n"), "{edited:?}");
    }

    #[test]
    fn a_byte_order_mark_is_kept() {
        assert_edit("\u{feff}x = 1\n", "x = 2", "\u{feff}x = 2\n");
        assert_edit("\u{feff}[t]\n", "x = 2", "\u{feff}x = 2\n\n[t]\n");
        assert_edit("\u{feff}", "[git]\nn = 1", "\u{feff}[git]\nn = 1\n");
        assert_edit("\u{feff}k = 1\n", "[k]", "\u{feff}[k]\n");
    }

    #[test]
    fn an_empty_document_gains_the_keys_scalars_first() {
        let values = [
            (
                "git".to_owned(),
                toml::Value::Table(pairs("n = 1").into_iter().collect()),
            ),
            ("base_port".to_owned(), toml::Value::Integer(5000)),
            ("env_aliases".to_owned(), toml::Value::Array(Vec::new())),
        ];

        let edited = upsert_local_keys("", &values).expect("a document");

        assert_eq!(
            edited.as_deref(),
            Some("base_port = 5000\nenv_aliases = []\n\n[git]\nn = 1\n")
        );
    }

    #[test]
    fn a_text_that_is_not_toml_is_an_error() {
        assert!(upsert_local_keys("x = \n", &pairs("x = 1")).is_err());
        assert!(upsert_local_keys("x = \n", &[]).is_err());
    }

    #[test]
    fn the_guard_passes_the_keys_set_and_nothing_else() {
        let values = pairs("x = 2");

        assert!(sets_local_keys("x = 1\ny = 1\n", "x = 2\ny = 1\n", &values));
        assert!(!sets_local_keys("x = 1\ny = 1\n", "x = 2\n", &values));
        assert!(!sets_local_keys("x = 1\n", "x = 1\n", &values));
        assert!(!sets_local_keys("x = 1\n", "x = 2\ny = 1\n", &values));
        assert!(!sets_local_keys("x = 1\n", "= 2", &values));
    }
}
