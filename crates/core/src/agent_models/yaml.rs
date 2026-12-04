//! A YAML value as the canonical agent's frontmatter types it, and the ordered map keyed by such values, and the reader that builds them from YAML text.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::sync::LazyLock;

use fancy_regex::Regex;
use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::TScalarStyle;

/// An integer of any size, held exactly: a sign and the magnitude as little-endian 32-bit limbs with no high
/// zero limb, so zero is the empty magnitude and never negative and equal integers are equal values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlInt {
    negative: bool,
    limbs: Vec<u32>,
}

impl YamlInt {
    /// The integer of a sign and little-endian limbs; a high zero limb and the sign of zero are dropped.
    pub fn from_parts(negative: bool, mut limbs: Vec<u32>) -> YamlInt {
        while limbs.last() == Some(&0) {
            limbs.pop();
        }
        let negative = negative && !limbs.is_empty();
        YamlInt { negative, limbs }
    }

    /// Whether the integer is below zero.
    pub fn is_negative(&self) -> bool {
        self.negative
    }

    /// The magnitude as little-endian limbs.
    pub fn limbs(&self) -> &[u32] {
        &self.limbs
    }

    /// The integer a finite float with no fractional part is equal to; `None` for any other float.
    fn from_integral_float(value: f64) -> Option<YamlInt> {
        if !value.is_finite() || value.fract() != 0.0 {
            return None;
        }
        let bits = value.to_bits();
        let negative = bits >> 63 == 1;
        let exponent = ((bits >> 52) & 0x7ff) as i64;
        let fraction = bits & ((1 << 52) - 1);
        if exponent == 0 {
            // A subnormal or zero: integral only as zero.
            return Some(YamlInt::from_parts(false, Vec::new()));
        }
        let mantissa = fraction | (1 << 52);
        let shift = exponent - 1075;
        let magnitude = if shift >= 0 {
            shift_left(mantissa, shift as usize)
        } else {
            {
                // An integral float of exponent below 52 has the fraction bits clear, so none is lost.
                let whole = mantissa >> -shift;
                vec![whole as u32, (whole >> 32) as u32]
            }
        };
        Some(YamlInt::from_parts(negative, magnitude))
    }
}

impl YamlInt {
    /// The integer as a signed 64-bit value; `None` when it lies outside that range.
    pub fn to_i64(&self) -> Option<i64> {
        let magnitude = match self.limbs.as_slice() {
            [] => 0,
            [low] => i128::from(*low),
            [low, high] => i128::from(*low) | (i128::from(*high) << 32),
            _ => return None,
        };
        i64::try_from(if self.negative { -magnitude } else { magnitude }).ok()
    }
}

/// The exact decimal digits, with `-` before a negative integer.
impl fmt::Display for YamlInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const BASE: u64 = 1_000_000_000;
        let mut limbs = self.limbs.clone();
        let mut groups = Vec::new();
        while !limbs.is_empty() {
            let mut remainder = 0u64;
            for limb in limbs.iter_mut().rev() {
                let wide = (remainder << 32) | u64::from(*limb);
                *limb = (wide / BASE) as u32;
                remainder = wide % BASE;
            }
            while limbs.last() == Some(&0) {
                limbs.pop();
            }
            groups.push(remainder);
        }
        if self.negative {
            f.write_str("-")?;
        }
        match groups.pop() {
            None => f.write_str("0")?,
            Some(highest) => write!(f, "{highest}")?,
        }
        for group in groups.iter().rev() {
            write!(f, "{group:09}")?;
        }
        Ok(())
    }
}

impl From<i128> for YamlInt {
    fn from(value: i128) -> YamlInt {
        let magnitude = value.unsigned_abs();
        let limbs = (0..4).map(|i| (magnitude >> (32 * i)) as u32).collect();
        YamlInt::from_parts(value < 0, limbs)
    }
}

fn shift_left(value: u64, shift: usize) -> Vec<u32> {
    let mut limbs = vec![0u32; shift / 32];
    let wide = u128::from(value) << (shift % 32);
    limbs.extend((0..3).map(|i| (wide >> (32 * i)) as u32));
    limbs
}

/// A calendar date: year, month, and day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YamlDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

/// A date and a time of day, with the offset from UTC in seconds when the text gave one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YamlTimestamp {
    pub date: YamlDate,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub microsecond: u32,
    pub offset_seconds: Option<i32>,
}

/// A YAML value, one variant for each type the frontmatter reader gives a value.
#[derive(Debug, Clone, PartialEq)]
pub enum YamlValue {
    Null,
    Bool(bool),
    Int(YamlInt),
    Float(f64),
    String(String),
    Bytes(Vec<u8>),
    Date(YamlDate),
    Timestamp(YamlTimestamp),
    Sequence(Vec<YamlValue>),
    Mapping(YamlMapping),
    Set(Vec<YamlValue>),
    /// The key and value pairs of `!!omap`.
    Omap(Vec<(YamlValue, YamlValue)>),
    /// The key and value pairs of `!!pairs`.
    Pairs(Vec<(YamlValue, YamlValue)>),
}

/// The type of a value, as a parse error names the type it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YamlType {
    Null,
    Bool,
    Int,
    Float,
    String,
    Bytes,
    Date,
    Timestamp,
    Sequence,
    Mapping,
    Set,
    Omap,
    Pairs,
}

impl YamlValue {
    /// The type of the value.
    pub fn yaml_type(&self) -> YamlType {
        match self {
            YamlValue::Null => YamlType::Null,
            YamlValue::Bool(_) => YamlType::Bool,
            YamlValue::Int(_) => YamlType::Int,
            YamlValue::Float(_) => YamlType::Float,
            YamlValue::String(_) => YamlType::String,
            YamlValue::Bytes(_) => YamlType::Bytes,
            YamlValue::Date(_) => YamlType::Date,
            YamlValue::Timestamp(_) => YamlType::Timestamp,
            YamlValue::Sequence(_) => YamlType::Sequence,
            YamlValue::Mapping(_) => YamlType::Mapping,
            YamlValue::Set(_) => YamlType::Set,
            YamlValue::Omap(_) => YamlType::Omap,
            YamlValue::Pairs(_) => YamlType::Pairs,
        }
    }
}

/// Whether two values are one key: the numbers `true`, `1`, and `1.0` are one, an int and a float of one value
/// are one, and a float that is not a number is no key's equal, itself included.
fn same_key(left: &YamlValue, right: &YamlValue) -> bool {
    match (number(left), number(right)) {
        (Some(Number::Int(a)), Some(Number::Int(b))) => a == b,
        (Some(Number::Fraction(a)), Some(Number::Fraction(b))) => a == b,
        (Some(_), _) | (_, Some(_)) => false,
        (None, None) => left == right,
    }
}

enum Number {
    Int(YamlInt),
    Fraction(f64),
}

/// The numeric value of a bool, int, or float, an integral float as the int it equals.
fn number(value: &YamlValue) -> Option<Number> {
    match value {
        YamlValue::Bool(flag) => Some(Number::Int(YamlInt::from(i128::from(*flag)))),
        YamlValue::Int(int) => Some(Number::Int(int.clone())),
        YamlValue::Float(float) => Some(match YamlInt::from_integral_float(*float) {
            Some(int) => Number::Int(int),
            None => Number::Fraction(*float),
        }),
        _ => None,
    }
}

/// An ordered map whose keys are YAML values, not strings: `on:` is the key `true` and `1:` the key `1`.
///
/// A key inserted again keeps its first place and takes the last value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct YamlMapping {
    entries: Vec<(YamlValue, YamlValue)>,
}

impl YamlMapping {
    /// An empty mapping.
    pub fn new() -> YamlMapping {
        YamlMapping::default()
    }

    /// Sets the value of a key and returns the value it replaced; a key already present keeps its place and its
    /// first spelling.
    pub fn insert(&mut self, key: YamlValue, value: YamlValue) -> Option<YamlValue> {
        match self
            .entries
            .iter_mut()
            .find(|(held, _)| same_key(held, &key))
        {
            Some((_, held)) => Some(std::mem::replace(held, value)),
            None => {
                self.entries.push((key, value));
                None
            }
        }
    }

    /// The value of a key.
    pub fn get(&self, key: &YamlValue) -> Option<&YamlValue> {
        self.entries
            .iter()
            .find(|(held, _)| same_key(held, key))
            .map(|(_, value)| value)
    }

    /// The entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&YamlValue, &YamlValue)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    /// How many entries the mapping holds.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the mapping holds no entry.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Why a text is no YAML value the reader builds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum YamlError {
    /// The text is no document `safe_load` builds: a syntax error, with the library's message, a tag its constructor
    /// does not know, a key Python cannot hash, `<<` where nothing merges, or a value that contains itself.
    #[error("{0}")]
    Refused(String),
    /// A scalar its type cannot be built from: a date out of range, or `!!int x`.
    #[error("{0}")]
    Unbuildable(String),
}

/// Reads the one document of `text` as PyYAML 6.0's `safe_load` reads it: the implicit resolvers of its
/// `yaml/resolver.py` type each plain scalar, and its safe constructors build each value. An empty text is null.
pub fn read_yaml(text: &str) -> Result<YamlValue, YamlError> {
    match compose(text)? {
        None => Ok(YamlValue::Null),
        Some(root) => Constructor::new().construct(&root, false, 0),
    }
}

/// How deep a document nests before it is refused; the reference runs out of recursion well past any agent file.
const MAX_DEPTH: usize = 200;

/// How many values and merged entries one read builds before it is refused: an alias is the value it names, so a
/// chain of aliases grows exponentially where Python shares one object.
const MAX_BUILT: usize = 1_000_000;

const STR: &str = "tag:yaml.org,2002:str";
const NULL: &str = "tag:yaml.org,2002:null";
const BOOL: &str = "tag:yaml.org,2002:bool";
const INT: &str = "tag:yaml.org,2002:int";
const FLOAT: &str = "tag:yaml.org,2002:float";
const MERGE: &str = "tag:yaml.org,2002:merge";
const TIMESTAMP: &str = "tag:yaml.org,2002:timestamp";
const VALUE: &str = "tag:yaml.org,2002:value";
const SEQ: &str = "tag:yaml.org,2002:seq";
const MAP: &str = "tag:yaml.org,2002:map";

fn refused(message: impl Into<String>) -> YamlError {
    YamlError::Refused(message.into())
}

fn unbuildable(message: impl Into<String>) -> YamlError {
    YamlError::Unbuildable(message.into())
}

/// A node of the composed document, before any type is resolved.
enum Node {
    Scalar {
        text: String,
        style: TScalarStyle,
        tag: Option<String>,
    },
    Sequence {
        items: Vec<Rc<Node>>,
        tag: Option<String>,
    },
    Mapping {
        pairs: Vec<NodePair>,
        tag: Option<String>,
    },
}

/// A key node and the value node it maps to.
type NodePair = (Rc<Node>, Rc<Node>);

/// A collection whose end the event stream has not yet reached.
enum Frame {
    Sequence {
        anchor: usize,
        tag: Option<String>,
        items: Vec<Rc<Node>>,
    },
    Mapping {
        anchor: usize,
        tag: Option<String>,
        pairs: Vec<NodePair>,
        key: Option<Rc<Node>>,
    },
}

fn tag_text(tag: Option<Tag>) -> Option<String> {
    tag.map(|tag| format!("{}{}", tag.handle, tag.suffix))
}

/// The root node of the one document of `text`; `None` when it holds no document.
fn compose(text: &str) -> Result<Option<Rc<Node>>, YamlError> {
    let mut parser = Parser::new_from_str(text);
    let mut stack: Vec<Frame> = Vec::new();
    let mut anchors: HashMap<usize, Rc<Node>> = HashMap::new();
    let mut open: HashSet<usize> = HashSet::new();
    let mut root: Option<Rc<Node>> = None;
    let mut documents = 0;
    loop {
        let (event, _) = parser.next_token().map_err(|e| refused(e.to_string()))?;
        let finished = match event {
            Event::Nothing | Event::StreamStart | Event::DocumentEnd => None,
            Event::StreamEnd => return Ok(root),
            Event::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return Err(refused("expected a single document in the stream"));
                }
                None
            }
            Event::Alias(id) => match anchors.get(&id) {
                Some(node) => Some(node.clone()),
                None if open.contains(&id) => {
                    return Err(refused(
                        "an alias inside the node its anchor names makes a value that contains itself",
                    ));
                }
                None => return Err(refused("found undefined alias")),
            },
            Event::Scalar(text, style, anchor, tag) => {
                let node = Rc::new(Node::Scalar {
                    text,
                    style,
                    tag: tag_text(tag),
                });
                register(&mut anchors, anchor, &node);
                Some(node)
            }
            Event::SequenceStart(anchor, tag) => {
                begin(&mut open, stack.len(), anchor)?;
                stack.push(Frame::Sequence {
                    anchor,
                    tag: tag_text(tag),
                    items: Vec::new(),
                });
                None
            }
            Event::MappingStart(anchor, tag) => {
                begin(&mut open, stack.len(), anchor)?;
                stack.push(Frame::Mapping {
                    anchor,
                    tag: tag_text(tag),
                    pairs: Vec::new(),
                    key: None,
                });
                None
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let (anchor, node) = match stack.pop() {
                    Some(Frame::Sequence { anchor, tag, items }) => {
                        (anchor, Node::Sequence { items, tag })
                    }
                    Some(Frame::Mapping {
                        anchor, tag, pairs, ..
                    }) => (anchor, Node::Mapping { pairs, tag }),
                    None => return Err(refused("an end of a collection with none open")),
                };
                open.remove(&anchor);
                let node = Rc::new(node);
                register(&mut anchors, anchor, &node);
                Some(node)
            }
        };
        let Some(node) = finished else { continue };
        match stack.last_mut() {
            None => root = Some(node),
            Some(Frame::Sequence { items, .. }) => items.push(node),
            Some(Frame::Mapping { pairs, key, .. }) => match key.take() {
                Some(key) => pairs.push((key, node)),
                None => *key = Some(node),
            },
        }
    }
}

fn register(anchors: &mut HashMap<usize, Rc<Node>>, anchor: usize, node: &Rc<Node>) {
    if anchor != 0 {
        anchors.insert(anchor, node.clone());
    }
}

fn begin(open: &mut HashSet<usize>, depth: usize, anchor: usize) -> Result<(), YamlError> {
    if depth >= MAX_DEPTH {
        return Err(refused("the document nests too deeply"));
    }
    if anchor != 0 {
        open.insert(anchor);
    }
    Ok(())
}

/// How PyYAML's resolver types a plain scalar: the tag of the first implicit resolver, in the order `resolver.py`
/// registers them, whose pattern matches the whole text; a string when none does.
fn implicit_tag(text: &str) -> &'static str {
    static RESOLVERS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
        let pattern = |tag, pattern: &str| {
            (
                tag,
                Regex::new(pattern).expect("a resolver pattern is a valid regex"),
            )
        };
        vec![
            pattern(
                BOOL,
                "^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$",
            ),
            pattern(
                FLOAT,
                r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$",
            ),
            pattern(
                INT,
                r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$",
            ),
            pattern(MERGE, "^(?:<<)$"),
            pattern(NULL, "^(?:~|null|Null|NULL|)$"),
            pattern(
                TIMESTAMP,
                r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$",
            ),
            pattern(VALUE, "^(?:=)$"),
        ]
    });
    RESOLVERS
        .iter()
        .find(|(_, regex)| regex.is_match(text).unwrap_or(false))
        .map_or(STR, |(tag, _)| tag)
}

/// Whether a plain scalar of this text reads back as a string: no implicit resolver types it as anything else.
pub(crate) fn plain_is_string(text: &str) -> bool {
    implicit_tag(text) == STR
}

/// What kind of node a constructor was handed, as its error names it.
fn kind(node: &Node) -> &'static str {
    match node {
        Node::Scalar { .. } => "a scalar",
        Node::Sequence { .. } => "a sequence",
        Node::Mapping { .. } => "a mapping",
    }
}

/// The tag a node carries once PyYAML's composer has resolved it. A tag of `!` and a plain scalar with none are
/// resolved by their text; a quoted or block scalar with none is a string.
fn effective_tag(node: &Node) -> String {
    match node {
        Node::Scalar { text, style, tag } => match tag.as_deref() {
            None if *style == TScalarStyle::Plain => implicit_tag(text).to_string(),
            None => STR.to_string(),
            Some("!") => implicit_tag(text).to_string(),
            Some(tag) => tag.to_string(),
        },
        Node::Sequence { tag, .. } => explicit_or(tag, SEQ),
        Node::Mapping { tag, .. } => explicit_or(tag, MAP),
    }
}

fn explicit_or(tag: &Option<String>, default: &str) -> String {
    match tag.as_deref() {
        None | Some("!") => default.to_string(),
        Some(tag) => tag.to_string(),
    }
}

struct Constructor {
    budget: usize,
}

impl Constructor {
    fn new() -> Constructor {
        Constructor { budget: MAX_BUILT }
    }

    fn spend(&mut self, count: usize) -> Result<(), YamlError> {
        match self.budget.checked_sub(count) {
            Some(left) => {
                self.budget = left;
                Ok(())
            }
            None => Err(refused(
                "the aliases of the document expand to too many values",
            )),
        }
    }

    /// The value of a node. A `key` is a mapping key, where a `=` is the string `=`, as `safe_load` flattens it.
    fn construct(&mut self, node: &Node, key: bool, depth: usize) -> Result<YamlValue, YamlError> {
        self.spend(1)?;
        if depth > MAX_DEPTH {
            return Err(refused("the document nests too deeply"));
        }
        let tag = effective_tag(node);
        let tag = if key && tag == VALUE { STR } else { &tag };
        match tag {
            NULL => {
                scalar_text(node, tag)?;
                Ok(YamlValue::Null)
            }
            BOOL => construct_bool(scalar_text(node, tag)?),
            INT => construct_int(scalar_text(node, tag)?),
            FLOAT => construct_float(scalar_text(node, tag)?),
            STR => Ok(YamlValue::String(scalar_text(node, tag)?.to_string())),
            TIMESTAMP => construct_timestamp(scalar_text(node, tag)?),
            "tag:yaml.org,2002:binary" => construct_binary(scalar_text(node, tag)?),
            SEQ => Ok(YamlValue::Sequence(self.values(node, depth)?)),
            MAP => Ok(YamlValue::Mapping(self.mapping(node, depth)?)),
            "tag:yaml.org,2002:set" => {
                let mapping = self.mapping(node, depth)?;
                Ok(YamlValue::Set(
                    mapping.iter().map(|(key, _)| key.clone()).collect(),
                ))
            }
            "tag:yaml.org,2002:omap" => Ok(YamlValue::Omap(self.pairs(node, depth)?)),
            "tag:yaml.org,2002:pairs" => Ok(YamlValue::Pairs(self.pairs(node, depth)?)),
            other => Err(refused(format!(
                "could not determine a constructor for the tag '{other}'"
            ))),
        }
    }

    fn values(&mut self, node: &Node, depth: usize) -> Result<Vec<YamlValue>, YamlError> {
        let Node::Sequence { items, .. } = node else {
            return Err(refused(format!(
                "expected a sequence node, but found {}",
                kind(node)
            )));
        };
        items
            .iter()
            .map(|item| self.construct(item, false, depth + 1))
            .collect()
    }

    /// The pairs of `!!omap` or `!!pairs`: a sequence of mappings of one entry each.
    fn pairs(
        &mut self,
        node: &Node,
        depth: usize,
    ) -> Result<Vec<(YamlValue, YamlValue)>, YamlError> {
        let Node::Sequence { items, .. } = node else {
            return Err(refused(format!(
                "expected a sequence node, but found {}",
                kind(node)
            )));
        };
        let mut pairs = Vec::new();
        for item in items {
            let Node::Mapping { pairs: entry, .. } = &**item else {
                return Err(refused(format!(
                    "expected a mapping of length 1, but found {}",
                    kind(item)
                )));
            };
            let [(key, value)] = entry.as_slice() else {
                return Err(refused("expected a single mapping item"));
            };
            let key = self.construct(key, false, depth + 2)?;
            let value = self.construct(value, false, depth + 2)?;
            pairs.push((key, value));
        }
        Ok(pairs)
    }

    fn mapping(&mut self, node: &Node, depth: usize) -> Result<YamlMapping, YamlError> {
        let Node::Mapping { pairs, .. } = node else {
            return Err(refused(format!(
                "expected a mapping node, but found {}",
                kind(node)
            )));
        };
        let mut mapping = YamlMapping::new();
        for (key, value) in self.flatten(pairs, depth)? {
            let key = self.construct(&key, true, depth + 1)?;
            if is_unhashable(&key) {
                return Err(refused("found unhashable key"));
            }
            let value = self.construct(&value, false, depth + 1)?;
            mapping.insert(key, value);
        }
        Ok(mapping)
    }

    /// The entries of a mapping with its `<<` keys replaced by the entries they merge, which come first, so an entry
    /// the mapping writes itself wins; of two merged mappings of a sequence, the earlier wins.
    fn flatten(&mut self, pairs: &[NodePair], depth: usize) -> Result<Vec<NodePair>, YamlError> {
        if depth > MAX_DEPTH {
            return Err(refused("the document nests too deeply"));
        }
        let mut merged = Vec::new();
        let mut own = Vec::new();
        for (key, value) in pairs {
            if effective_tag(key) != MERGE {
                own.push((key.clone(), value.clone()));
                continue;
            }
            match &**value {
                Node::Mapping { pairs, .. } => merged.extend(self.flatten(pairs, depth + 1)?),
                Node::Sequence { items, .. } => {
                    let mut maps = Vec::new();
                    for item in items {
                        let Node::Mapping { pairs, .. } = &**item else {
                            return Err(refused(format!(
                                "expected a mapping node for merging, but found {}",
                                kind(item)
                            )));
                        };
                        maps.push(self.flatten(pairs, depth + 1)?);
                    }
                    for entries in maps.into_iter().rev() {
                        merged.extend(entries);
                    }
                }
                scalar => {
                    return Err(refused(format!(
                        "expected a mapping or list of mappings for merging, but found {}",
                        kind(scalar)
                    )));
                }
            }
            self.spend(merged.len())?;
        }
        merged.extend(own);
        Ok(merged)
    }
}

/// Whether Python cannot hash the value: a list, a dict, or a set.
fn is_unhashable(value: &YamlValue) -> bool {
    matches!(
        value,
        YamlValue::Sequence(_)
            | YamlValue::Mapping(_)
            | YamlValue::Set(_)
            | YamlValue::Omap(_)
            | YamlValue::Pairs(_)
    )
}

/// The text of a scalar node, for a constructor that takes only a scalar.
fn scalar_text<'a>(node: &'a Node, tag: &str) -> Result<&'a str, YamlError> {
    match node {
        Node::Scalar { text, .. } => Ok(text),
        other => Err(refused(format!(
            "expected a scalar node for the tag '{tag}', but found {}",
            kind(other)
        ))),
    }
}

fn construct_bool(text: &str) -> Result<YamlValue, YamlError> {
    match text.to_lowercase().as_str() {
        "yes" | "true" | "on" => Ok(YamlValue::Bool(true)),
        "no" | "false" | "off" => Ok(YamlValue::Bool(false)),
        _ => Err(unbuildable(format!("'{text}' is no bool"))),
    }
}

/// Multiplies the little-endian limbs by a small factor and adds a small term.
fn mul_add(limbs: &mut Vec<u32>, factor: u32, term: u32) {
    let mut carry = u64::from(term);
    for limb in limbs.iter_mut() {
        let wide = u64::from(*limb) * u64::from(factor) + carry;
        *limb = wide as u32;
        carry = wide >> 32;
    }
    if carry != 0 {
        limbs.push(carry as u32);
    }
}

/// Adds two magnitudes.
fn add(left: &[u32], right: &[u32]) -> Vec<u32> {
    let mut sum = Vec::with_capacity(left.len().max(right.len()) + 1);
    let mut carry = 0u64;
    for i in 0..left.len().max(right.len()) {
        let wide =
            u64::from(*left.get(i).unwrap_or(&0)) + u64::from(*right.get(i).unwrap_or(&0)) + carry;
        sum.push(wide as u32);
        carry = wide >> 32;
    }
    if carry != 0 {
        sum.push(carry as u32);
    }
    sum
}

/// Python's `int(text, radix)` for a radix of 2, 8, 10, or 16: surrounding white space, a sign, the radix's own
/// prefix, and then digits, with no underscore, as the callers drop those first.
fn python_int(text: &str, radix: u32) -> Option<YamlInt> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let prefix = match radix {
        2 => Some('b'),
        8 => Some('o'),
        16 => Some('x'),
        _ => None,
    };
    let digits = match (prefix, digits.as_bytes()) {
        (Some(letter), [b'0', second, ..]) if second.eq_ignore_ascii_case(&(letter as u8)) => {
            &digits[2..]
        }
        _ => digits,
    };
    if digits.is_empty() {
        return None;
    }
    let mut limbs = Vec::new();
    for digit in digits.chars() {
        mul_add(&mut limbs, radix, digit.to_digit(radix)?);
    }
    Some(YamlInt::from_parts(negative, limbs))
}

/// `SafeConstructor.construct_yaml_int`.
fn construct_int(text: &str) -> Result<YamlValue, YamlError> {
    let unreadable = || unbuildable(format!("'{text}' is no int"));
    let text = text.replace('_', "");
    let (negative, value) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(&text)),
    };
    let magnitude = if value.is_empty() {
        return Err(unreadable());
    } else if value == "0" {
        YamlInt::from(0)
    } else if let Some(digits) = value.strip_prefix("0b") {
        python_int(digits, 2).ok_or_else(unreadable)?
    } else if let Some(digits) = value.strip_prefix("0x") {
        python_int(digits, 16).ok_or_else(unreadable)?
    } else if value.starts_with('0') {
        python_int(value, 8).ok_or_else(unreadable)?
    } else if value.contains(':') {
        let mut limbs: Vec<u32> = Vec::new();
        for part in value.split(':') {
            let digit = python_int(part, 10).ok_or_else(unreadable)?;
            if digit.is_negative() {
                return Err(unreadable());
            }
            mul_add(&mut limbs, 60, 0);
            limbs = add(&limbs, digit.limbs());
        }
        YamlInt::from_parts(false, limbs)
    } else {
        python_int(value, 10).ok_or_else(unreadable)?
    };
    Ok(YamlValue::Int(YamlInt::from_parts(
        negative != magnitude.is_negative(),
        magnitude.limbs().to_vec(),
    )))
}

/// `SafeConstructor.construct_yaml_float`.
fn construct_float(text: &str) -> Result<YamlValue, YamlError> {
    let unreadable = || unbuildable(format!("'{text}' is no float"));
    let text = text.replace('_', "").to_lowercase();
    let (negative, value) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(&text)),
    };
    let sign = if negative { -1.0 } else { 1.0 };
    let parse = |part: &str| part.trim().parse::<f64>().map_err(|_| unreadable());
    if value.is_empty() {
        return Err(unreadable());
    }
    if value == ".inf" {
        return Ok(YamlValue::Float(sign * f64::INFINITY));
    }
    if value == ".nan" {
        return Ok(YamlValue::Float(f64::NAN));
    }
    if value.contains(':') {
        let mut total = 0.0;
        for part in value.split(':') {
            total = total * 60.0 + parse(part)?;
        }
        return Ok(YamlValue::Float(sign * total));
    }
    Ok(YamlValue::Float(sign * parse(value)?))
}

static TIMESTAMP_PARTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?<year>[0-9][0-9][0-9][0-9])-(?<month>[0-9][0-9]?)-(?<day>[0-9][0-9]?)",
        r"(?:(?:[Tt]|[ \t]+)(?<hour>[0-9][0-9]?):(?<minute>[0-9][0-9]):(?<second>[0-9][0-9])",
        r"(?:\.(?<fraction>[0-9]*))?",
        r"(?:[ \t]*(?<tz>Z|(?<tz_sign>[-+])(?<tz_hour>[0-9][0-9]?)(?::(?<tz_minute>[0-9][0-9]))?))?)?\n?$"
    ))
    .expect("the timestamp pattern is a valid regex")
});

/// `SafeConstructor.construct_yaml_timestamp`: a date, or a date and time held as Python's `datetime` holds it.
fn construct_timestamp(text: &str) -> Result<YamlValue, YamlError> {
    let unreadable = || unbuildable(format!("'{text}' is no timestamp"));
    let parts = TIMESTAMP_PARTS
        .captures(text)
        .ok()
        .flatten()
        .ok_or_else(unreadable)?;
    let number = |name: &str| -> i64 {
        parts
            .name(name)
            .map_or(0, |found| found.as_str().parse().unwrap_or(0))
    };
    let (year, month, day) = (number("year"), number("month"), number("day"));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    if !(1..=9999).contains(&year) || day < 1 || day > month_days {
        return Err(unbuildable(format!("'{text}' is a date out of range")));
    }
    let date = YamlDate {
        year: year as i32,
        month: month as u8,
        day: day as u8,
    };
    if parts.name("hour").is_none() {
        return Ok(YamlValue::Date(date));
    }
    let (hour, minute, second) = (number("hour"), number("minute"), number("second"));
    if hour > 23 || minute > 59 || second > 59 {
        return Err(unbuildable(format!("'{text}' is a time out of range")));
    }
    let microsecond = parts.name("fraction").map_or(0, |found| {
        let digits: String = found.as_str().chars().take(6).collect();
        format!("{digits:0<6}").parse().unwrap_or(0)
    });
    let offset_seconds = if parts.name("tz_sign").is_some() {
        let minutes = number("tz_hour") * 60 + number("tz_minute");
        if minutes >= 24 * 60 {
            return Err(unbuildable(format!("'{text}' has an offset out of range")));
        }
        let negative = parts
            .name("tz_sign")
            .is_some_and(|sign| sign.as_str() == "-");
        Some((if negative { -minutes } else { minutes } * 60) as i32)
    } else {
        parts.name("tz").map(|_| 0)
    };
    Ok(YamlValue::Timestamp(YamlTimestamp {
        date,
        hour: hour as u8,
        minute: minute as u8,
        second: second as u8,
        microsecond,
        offset_seconds,
    }))
}

/// `SafeConstructor.construct_yaml_binary`: `base64.decodebytes` of the text as ASCII.
fn construct_binary(text: &str) -> Result<YamlValue, YamlError> {
    if !text.is_ascii() {
        return Err(refused("failed to convert base64 data into ascii"));
    }
    let mut bytes = Vec::new();
    let mut accumulated = 0u32;
    let mut position = 0;
    let mut padding = 0;
    for byte in text.bytes() {
        if byte == b'=' {
            // A pad sequence ends the data; a stray one is skipped.
            if position >= 2 {
                padding += 1;
                if position + padding >= 4 {
                    return Ok(YamlValue::Bytes(bytes));
                }
            }
            continue;
        }
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        padding = 0;
        accumulated = (accumulated << 6) | u32::from(sextet);
        position += 1;
        match position {
            1 => {}
            2 => bytes.push((accumulated >> 4) as u8),
            3 => bytes.push((accumulated >> 2) as u8),
            _ => {
                bytes.push(accumulated as u8);
                position = 0;
                accumulated = 0;
            }
        }
    }
    if position != 0 {
        return Err(refused("failed to decode base64 data: incorrect padding"));
    }
    Ok(YamlValue::Bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(value: i128) -> YamlValue {
        YamlValue::Int(YamlInt::from(value))
    }

    fn text(value: &str) -> YamlValue {
        YamlValue::String(value.to_string())
    }

    fn entries(mapping: &YamlMapping) -> Vec<(YamlValue, YamlValue)> {
        mapping
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    #[test]
    fn true_one_and_one_point_zero_are_one_key() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Bool(true), text("a"));
        mapping.insert(int(1), text("b"));
        mapping.insert(YamlValue::Float(1.0), text("c"));
        assert_eq!(entries(&mapping), vec![(YamlValue::Bool(true), text("c"))]);
    }

    #[test]
    fn false_zero_and_zero_point_zero_are_one_key() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Bool(false), text("a"));
        mapping.insert(int(0), text("b"));
        mapping.insert(YamlValue::Float(0.0), text("c"));
        mapping.insert(YamlValue::Float(-0.0), text("d"));
        assert_eq!(entries(&mapping), vec![(YamlValue::Bool(false), text("d"))]);
    }

    #[test]
    fn a_string_and_an_int_are_two_keys() {
        let mut mapping = YamlMapping::new();
        mapping.insert(text("1"), text("a"));
        mapping.insert(int(1), text("b"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn an_int_displays_its_exact_decimal_digits() {
        for value in [
            0,
            1,
            -1,
            i128::from(i64::MIN),
            i128::from(i64::MAX),
            1 << 64,
            -(1 << 64),
            999_999_999,
            1_000_000_000,
            1_000_000_000_000_000_000,
        ] {
            assert_eq!(YamlInt::from(value).to_string(), value.to_string());
        }
        // 123456789012345678901234567890 as little-endian 32-bit limbs.
        let big = YamlInt::from_parts(false, vec![0x4e3f_0ad2, 0xc373_e0ee, 0x8ee9_0ff6, 1, 0]);
        assert_eq!(big.to_string(), "123456789012345678901234567890");
        let negative = YamlInt::from_parts(true, big.limbs().to_vec());
        assert_eq!(negative.to_string(), "-123456789012345678901234567890");
    }

    #[test]
    fn to_i64_holds_the_signed_64_bit_range_and_nothing_past_it() {
        let (min, max) = (i128::from(i64::MIN), i128::from(i64::MAX));
        assert_eq!(YamlInt::from(0).to_i64(), Some(0));
        assert_eq!(YamlInt::from(-7).to_i64(), Some(-7));
        assert_eq!(YamlInt::from(min).to_i64(), Some(i64::MIN));
        assert_eq!(YamlInt::from(max).to_i64(), Some(i64::MAX));
        assert_eq!(YamlInt::from(min - 1).to_i64(), None);
        assert_eq!(YamlInt::from(max + 1).to_i64(), None);
        assert_eq!(YamlInt::from(1 << 64).to_i64(), None);
        assert_eq!(YamlInt::from(-(1 << 64)).to_i64(), None);
    }

    #[test]
    fn a_plain_text_is_a_string_only_when_no_resolver_types_it() {
        for typed in ["yes", "1.0", "017", "<<", "null", "", "2024-01-01", "="] {
            assert!(!plain_is_string(typed), "{typed:?}");
        }
        for word in ["word", "Grüße", "1.0.0", "nulls"] {
            assert!(plain_is_string(word), "{word:?}");
        }
    }

    #[test]
    fn distinct_keys_keep_their_insertion_order() {
        let mut mapping = YamlMapping::new();
        for (key, value) in [("b", 1), ("a", 2), ("c", 3)] {
            mapping.insert(text(key), int(value));
        }
        mapping.insert(text("a"), int(9));
        let keys: Vec<_> = mapping.iter().map(|(key, _)| key.clone()).collect();
        assert_eq!(keys, vec![text("b"), text("a"), text("c")]);
        assert_eq!(mapping.get(&text("a")), Some(&int(9)));
    }

    #[test]
    fn a_big_int_and_the_float_of_its_value_are_one_key() {
        let two_64 = 1i128 << 64;
        let mut mapping = YamlMapping::new();
        mapping.insert(int(two_64), text("a"));
        mapping.insert(YamlValue::Float(18446744073709551616.0), text("b"));
        assert_eq!(mapping.len(), 1);
        mapping.insert(int(two_64 + 1), text("c"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn a_huge_float_equals_its_exact_int() {
        let mut mapping = YamlMapping::new();
        mapping.insert(int(1i128 << 100), text("a"));
        mapping.insert(YamlValue::Float(2f64.powi(100)), text("b"));
        mapping.insert(YamlValue::Float(-(2f64.powi(100))), text("c"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn a_fractional_float_is_no_int() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Float(1.5), text("a"));
        mapping.insert(YamlValue::Float(1.5), text("b"));
        mapping.insert(int(1), text("c"));
        assert_eq!(mapping.len(), 2);
        assert_eq!(mapping.get(&YamlValue::Float(1.5)), Some(&text("b")));
    }

    #[test]
    fn a_nan_is_no_keys_equal() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Float(f64::NAN), text("a"));
        mapping.insert(YamlValue::Float(f64::NAN), text("b"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn yaml_type_is_distinct_for_each_variant() {
        let date = YamlDate {
            year: 2024,
            month: 1,
            day: 1,
        };
        let values = [
            YamlValue::Null,
            YamlValue::Bool(true),
            int(1),
            YamlValue::Float(1.0),
            text("a"),
            YamlValue::Bytes(vec![1]),
            YamlValue::Date(date),
            YamlValue::Timestamp(YamlTimestamp {
                date,
                hour: 0,
                minute: 0,
                second: 0,
                microsecond: 0,
                offset_seconds: None,
            }),
            YamlValue::Sequence(Vec::new()),
            YamlValue::Mapping(YamlMapping::new()),
            YamlValue::Set(Vec::new()),
            YamlValue::Omap(Vec::new()),
            YamlValue::Pairs(Vec::new()),
        ];
        let types: Vec<YamlType> = values.iter().map(YamlValue::yaml_type).collect();
        for (i, left) in types.iter().enumerate() {
            for right in &types[i + 1..] {
                assert_ne!(left, right);
            }
        }
        assert_eq!(types.len(), 13);
    }

    fn read(text: &str) -> YamlValue {
        read_yaml(text).unwrap_or_else(|error| panic!("{text:?} is an error: {error:?}"))
    }

    fn unbuildable_text(text: &str) {
        assert!(
            matches!(read_yaml(text), Err(YamlError::Unbuildable(_))),
            "{text:?} -> {:?}",
            read_yaml(text)
        );
    }

    fn refused_text(text: &str) {
        assert!(
            matches!(read_yaml(text), Err(YamlError::Refused(_))),
            "{text:?} -> {:?}",
            read_yaml(text)
        );
    }

    fn big(text: &str) -> YamlValue {
        let mut limbs: Vec<u32> = Vec::new();
        for digit in text.chars() {
            mul_add(&mut limbs, 10, digit.to_digit(10).unwrap());
        }
        YamlValue::Int(YamlInt::from_parts(false, limbs))
    }

    fn map(entries: Vec<(YamlValue, YamlValue)>) -> YamlValue {
        let mut mapping = YamlMapping::new();
        for (key, value) in entries {
            mapping.insert(key, value);
        }
        YamlValue::Mapping(mapping)
    }

    #[test]
    fn each_bool_spelling_is_a_bool() {
        let spellings = [
            ("yes", true),
            ("Yes", true),
            ("YES", true),
            ("no", false),
            ("No", false),
            ("NO", false),
            ("true", true),
            ("True", true),
            ("TRUE", true),
            ("false", false),
            ("False", false),
            ("FALSE", false),
            ("on", true),
            ("On", true),
            ("ON", true),
            ("off", false),
            ("Off", false),
            ("OFF", false),
        ];
        for (spelling, value) in spellings {
            assert_eq!(read(spelling), YamlValue::Bool(value), "{spelling}");
        }
        assert_eq!(read("\"yes\""), text("yes"));
        assert_eq!(read("'yes'"), text("yes"));
        assert_eq!(read("yEs"), text("yEs"));
    }

    #[test]
    fn the_null_spellings_and_an_empty_value_are_null() {
        for spelling in ["~", "null", "Null", "NULL", "", "  \n", "# only a comment"] {
            assert_eq!(read(spelling), YamlValue::Null, "{spelling:?}");
        }
        assert_eq!(read("a:"), map(vec![(text("a"), YamlValue::Null)]));
        assert_eq!(read("a: ''"), map(vec![(text("a"), text(""))]));
    }

    #[test]
    fn ints_read_in_each_base() {
        assert_eq!(read("0b11"), int(3));
        assert_eq!(read("017"), int(15));
        assert_eq!(read("0x1f"), int(31));
        assert_eq!(read("1_000"), int(1000));
        assert_eq!(read("190:20:30"), int(685230));
        assert_eq!(read("-12"), int(-12));
        assert_eq!(read("+12"), int(12));
        assert_eq!(read("0"), int(0));
        assert_eq!(read("-0"), int(0));
        assert_eq!(read("0o17"), text("0o17"));
        assert_eq!(read("08"), text("08"));
    }

    #[test]
    fn an_int_is_held_exactly_whatever_its_size() {
        assert_eq!(
            read("123456789012345678901234567890"),
            big("123456789012345678901234567890")
        );
        assert_eq!(read("0x1ffffffffffffffffffff"), int((1i128 << 81) - 1));
        assert_eq!(read("-123456789012345678901234567890"), {
            let YamlValue::Int(int) = big("123456789012345678901234567890") else {
                unreachable!()
            };
            YamlValue::Int(YamlInt::from_parts(true, int.limbs().to_vec()))
        });
    }

    #[test]
    fn floats_need_a_dot() {
        assert_eq!(read("1.0e+3"), YamlValue::Float(1000.0));
        assert_eq!(read("-1.5"), YamlValue::Float(-1.5));
        assert_eq!(read("1_0.5"), YamlValue::Float(10.5));
        assert_eq!(read("1:30.5"), YamlValue::Float(90.5));
        assert_eq!(read(".inf"), YamlValue::Float(f64::INFINITY));
        assert_eq!(read("-.inf"), YamlValue::Float(f64::NEG_INFINITY));
        assert!(matches!(read(".nan"), YamlValue::Float(value) if value.is_nan()));
        assert_eq!(read("1e3"), text("1e3"));
    }

    #[test]
    fn a_date_and_a_timestamp_are_typed() {
        let date = YamlDate {
            year: 2024,
            month: 1,
            day: 1,
        };
        assert_eq!(read("2024-01-01"), YamlValue::Date(date));
        assert_eq!(
            read("2024-01-01 10:00:00"),
            YamlValue::Timestamp(YamlTimestamp {
                date,
                hour: 10,
                minute: 0,
                second: 0,
                microsecond: 0,
                offset_seconds: None,
            })
        );
        assert_eq!(
            read("2024-01-01T10:20:30.5-05:30"),
            YamlValue::Timestamp(YamlTimestamp {
                date,
                hour: 10,
                minute: 20,
                second: 30,
                microsecond: 500_000,
                offset_seconds: Some(-(5 * 3600 + 30 * 60)),
            })
        );
        assert!(matches!(
            read("2024-01-01 10:00:00 Z"),
            YamlValue::Timestamp(YamlTimestamp {
                offset_seconds: Some(0),
                ..
            })
        ));
        assert_eq!(read("2024-1-1"), text("2024-1-1"));
    }

    #[test]
    fn a_value_scalar_is_refused() {
        refused_text("=");
        refused_text("a: =");
        assert_eq!(read("= : x"), map(vec![(text("="), text("x"))]));
    }

    #[test]
    fn a_scalar_its_type_cannot_be_built_from_is_unbuildable() {
        for spelling in [
            "2024-02-30",
            "0000-01-01",
            "2024-01-01 25:00:00",
            "!!int x",
            "!!float x",
            "!!bool x",
            "!!timestamp x",
            "!!int ''",
            "0b_",
        ] {
            unbuildable_text(spelling);
        }
        assert_eq!(read("2024-02-29"), read("2024-02-29"));
        unbuildable_text("2023-02-29");
    }

    #[test]
    fn a_merge_key_merges_a_mapping_in() {
        let merged = read("base: &base {a: 1, b: 2}\nderived:\n  <<: *base\n  c: 3\n");
        let derived = map(vec![
            (text("a"), int(1)),
            (text("b"), int(2)),
            (text("c"), int(3)),
        ]);
        let expected = map(vec![
            (
                text("base"),
                map(vec![(text("a"), int(1)), (text("b"), int(2))]),
            ),
            (text("derived"), derived),
        ]);
        assert_eq!(merged, expected);
    }

    #[test]
    fn a_key_the_mapping_writes_wins_over_a_merged_one() {
        let merged = read("base: &base {a: 1, b: 2}\nderived:\n  a: 9\n  <<: *base\n");
        let YamlValue::Mapping(top) = merged else {
            panic!("not a mapping")
        };
        assert_eq!(
            top.get(&text("derived")),
            Some(&map(vec![(text("a"), int(9)), (text("b"), int(2))]))
        );
    }

    #[test]
    fn a_sequence_of_merges_lets_the_earlier_mapping_win() {
        let merged = read("a: &a {x: 1}\nb: &b {x: 2, y: 3}\nc:\n  <<: [*a, *b]\n");
        let YamlValue::Mapping(top) = merged else {
            panic!("not a mapping")
        };
        assert_eq!(
            top.get(&text("c")),
            Some(&map(vec![(text("x"), int(1)), (text("y"), int(3))]))
        );
    }

    #[test]
    fn a_merge_of_no_mapping_is_refused() {
        refused_text("key: <<");
        refused_text("a:\n  <<: 1\n");
        refused_text("a:\n  <<: [1]\n");
        assert_eq!(read("'<<': 1"), map(vec![(text("<<"), int(1))]));
    }

    #[test]
    fn the_explicit_standard_tags_build_their_types() {
        assert_eq!(read("!!binary QQ=="), YamlValue::Bytes(b"A".to_vec()));
        assert_eq!(read("!!binary QUJD"), YamlValue::Bytes(b"ABC".to_vec()));
        assert_eq!(read("!!binary QUI="), YamlValue::Bytes(b"AB".to_vec()));
        assert_eq!(
            read("!!set {a, b: 1}"),
            YamlValue::Set(vec![text("a"), text("b")])
        );
        assert_eq!(
            read("!!omap [a: 1, b: 2]"),
            YamlValue::Omap(vec![(text("a"), int(1)), (text("b"), int(2))])
        );
        assert_eq!(
            read("!!pairs [a: 1, a: 2]"),
            YamlValue::Pairs(vec![(text("a"), int(1)), (text("a"), int(2))])
        );
        assert_eq!(read("!!str 1"), text("1"));
        assert_eq!(read("!!int \"3\""), int(3));
        assert_eq!(read("!!float 1"), YamlValue::Float(1.0));
        assert_eq!(read("!!bool TrUe"), YamlValue::Bool(true));
        assert_eq!(read("!!null x"), YamlValue::Null);
        assert_eq!(read("!!seq [1]"), YamlValue::Sequence(vec![int(1)]));
        assert_eq!(read("!!map {a: 1}"), map(vec![(text("a"), int(1))]));
        assert!(matches!(
            read("!!timestamp 2024-1-2"),
            YamlValue::Date(YamlDate {
                year: 2024,
                month: 1,
                day: 2
            })
        ));
    }

    #[test]
    fn binary_decodes_as_decodebytes_does() {
        assert_eq!(read("!!binary \"QQ==@\""), YamlValue::Bytes(b"A".to_vec()));
        assert_eq!(
            read("!!binary \"Q Q\\n==\""),
            YamlValue::Bytes(b"A".to_vec())
        );
        refused_text("!!binary \"Q\"");
        refused_text("!!binary \"QQ\"");
        refused_text("!!binary \"é\"");
        refused_text("!!binary [a]");
    }

    #[test]
    fn a_tag_safe_load_does_not_know_is_refused() {
        refused_text("!custom x");
        refused_text("!!python/name:os.system x");
        refused_text("!!python/object:os.system {}");
        refused_text("!!str [a]");
        refused_text("!!seq x");
        refused_text("!!map [a]");
        refused_text("!!omap [a]");
        refused_text("!!omap [{a: 1, b: 2}]");
    }

    #[test]
    fn a_syntax_error_is_refused_with_the_librarys_message() {
        let text = "a: [1, 2";
        let library = Parser::new_from_str(text)
            .load(&mut Sink, false)
            .expect_err("the library refuses it");
        assert_eq!(
            read_yaml(text),
            Err(YamlError::Refused(library.to_string()))
        );
    }

    struct Sink;

    impl yaml_rust2::parser::MarkedEventReceiver for Sink {
        fn on_event(&mut self, _: Event, _: yaml_rust2::scanner::Marker) {}
    }

    #[test]
    fn true_one_and_one_point_zero_read_as_one_entry() {
        assert_eq!(
            read("{true: a, 1: b, 1.0: c}"),
            map(vec![(YamlValue::Bool(true), text("c"))])
        );
        assert_eq!(read("on: x"), map(vec![(YamlValue::Bool(true), text("x"))]));
    }

    #[test]
    fn a_repeated_key_keeps_its_last_value() {
        assert_eq!(
            read("a: 1\nb: 2\na: 3"),
            map(vec![(text("a"), int(3)), (text("b"), int(2))])
        );
    }

    #[test]
    fn an_alias_is_the_value_it_names() {
        assert_eq!(
            read("a: &x [1, 2]\nb: *x"),
            map(vec![
                (text("a"), YamlValue::Sequence(vec![int(1), int(2)])),
                (text("b"), YamlValue::Sequence(vec![int(1), int(2)])),
            ])
        );
    }

    #[test]
    fn a_value_that_contains_itself_is_refused() {
        refused_text("a: &x [1, *x]");
        refused_text("&x {a: *x}");
        refused_text("a: &x\n  <<: *x\n");
    }

    #[test]
    fn a_sequence_or_a_mapping_cannot_be_a_key() {
        refused_text("? [a]\n: 1");
        refused_text("? {a: 1}\n: 1");
        refused_text("{[a]: 1}");
        refused_text("? !!set {a}\n: 1");
    }

    #[test]
    fn a_second_document_is_refused() {
        refused_text("a: 1\n---\nb: 2\n");
        assert_eq!(read("---\na: 1\n"), map(vec![(text("a"), int(1))]));
    }

    #[test]
    fn a_billion_laughs_is_refused_not_built() {
        let mut text = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x]\n");
        for level in 1..12 {
            let previous = level - 1;
            let refs = vec![format!("*a{previous}"); 9].join(", ");
            text.push_str(&format!("a{level}: &a{level} [{refs}]\n"));
        }
        refused_text(&text);
    }

    #[test]
    fn a_deeply_nested_document_is_refused() {
        refused_text(&"[".repeat(5000));
        refused_text(&format!("{}{}", "[".repeat(1000), "]".repeat(1000)));
    }

    #[test]
    fn a_frontmatter_reads_as_a_mapping_of_typed_values() {
        let value = read("name: reviewer\ntools: [Read, Grep]\nmodel: sonnet\nretries: 3\n");
        assert_eq!(
            value,
            map(vec![
                (text("name"), text("reviewer")),
                (
                    text("tools"),
                    YamlValue::Sequence(vec![text("Read"), text("Grep")])
                ),
                (text("model"), text("sonnet")),
                (text("retries"), int(3)),
            ])
        );
    }
}
