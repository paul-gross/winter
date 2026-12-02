//! The canonical agent record an agent file is read into.

use super::yaml::{YamlError, YamlMapping, YamlType, YamlValue, read_yaml};
use crate::config_model::Vendor;

/// An agent as its canonical file declares it.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalAgent {
    /// The identity: `<prefix>-<name>` names every installed copy.
    pub name: String,
    pub description: String,
    /// A label, checked against the tier table only when resolved.
    pub model_tier: String,
    pub tools: Option<Tools>,
    pub body: String,
    /// The `claude:`, `codex:`, and `opencode:` blocks as written, key order kept.
    pub blocks: Vec<(Vendor, YamlMapping)>,
}

/// The tools an agent is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tools {
    /// `"*"`.
    All,
    /// A list of strings, possibly empty.
    List(Vec<String>),
}

/// Why the text of an agent file is no canonical agent; the first failure, in the order of the fields.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("the file does not start with `---`")]
    NoFrontmatter,
    #[error("the frontmatter has no closing `---` line")]
    Unclosed,
    #[error("the frontmatter is not YAML: {message}")]
    Yaml { message: String },
    #[error("the frontmatter holds a value that cannot be built: {message}")]
    Unbuildable { message: String },
    #[error("the frontmatter is not a mapping, found {found:?}")]
    NotMapping { found: YamlType },
    #[error("`name` must be a string, found {found:?}")]
    NameType { found: YamlType },
    #[error("`name` {name:?} is not safe to use in a file name")]
    NameUnsafe { name: String },
    #[error("`description` is missing or empty")]
    DescriptionMissing,
    #[error("`description` must be a string, found {found:?}")]
    DescriptionType { found: YamlType },
    #[error("`model` must be a string, found {found:?}")]
    ModelType { found: YamlType },
    #[error("`model` is empty")]
    ModelEmpty,
    #[error("`tools` must be \"*\" or a list of strings, found {found:?}")]
    ToolsType { found: YamlType },
    #[error("`tools` must list strings only, found an item of type {found:?}")]
    ToolsItem { found: YamlType },
    #[error("`{}` must be a mapping, found {found:?}", vendor_key(*vendor))]
    BlockNotMapping { vendor: Vendor, found: YamlType },
}

fn vendor_key(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "claude",
        Vendor::Codex => "codex",
        Vendor::Opencode => "opencode",
    }
}

/// Reads the text of one agent file, whose file name stem is `stem`, into a canonical agent.
pub fn parse(text: &str, stem: &str) -> Result<CanonicalAgent, ParseError> {
    if !text.starts_with("---") {
        return Err(ParseError::NoFrontmatter);
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let closing = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_matches(is_python_space) == "---")
        .map(|(index, _)| index)
        .ok_or(ParseError::Unclosed)?;
    let frontmatter = lines[1..closing].join("\n");
    let body = lines[closing + 1..].join("\n");
    let body = body.trim_start_matches('\n').to_string();

    let root = read_yaml(&frontmatter).map_err(|error| match error {
        YamlError::Refused(message) => ParseError::Yaml { message },
        YamlError::Unbuildable(message) => ParseError::Unbuildable { message },
    })?;
    let YamlValue::Mapping(top) = root else {
        return Err(ParseError::NotMapping {
            found: root.yaml_type(),
        });
    };
    let field = |key: &str| top.get(&YamlValue::String(key.to_string()));

    let name = match field("name") {
        None => stem.to_string(),
        Some(value) if is_false(value) => stem.to_string(),
        Some(YamlValue::String(name)) => name.clone(),
        Some(other) => {
            return Err(ParseError::NameType {
                found: other.yaml_type(),
            });
        }
    };
    if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err(ParseError::NameUnsafe { name });
    }

    let description = match field("description") {
        None => return Err(ParseError::DescriptionMissing),
        Some(value) if is_false(value) => return Err(ParseError::DescriptionMissing),
        Some(YamlValue::String(description)) => description.clone(),
        Some(other) => {
            return Err(ParseError::DescriptionType {
                found: other.yaml_type(),
            });
        }
    };

    let model_tier = match field("model") {
        None | Some(YamlValue::Null) => "sonnet".to_string(),
        Some(YamlValue::String(model)) if model.is_empty() => return Err(ParseError::ModelEmpty),
        Some(YamlValue::String(model)) => model.clone(),
        Some(other) => {
            return Err(ParseError::ModelType {
                found: other.yaml_type(),
            });
        }
    };

    let tools = match field("tools") {
        None | Some(YamlValue::Null) => None,
        Some(YamlValue::String(all)) if all == "*" => Some(Tools::All),
        Some(YamlValue::Sequence(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    YamlValue::String(name) => names.push(name.clone()),
                    other => {
                        return Err(ParseError::ToolsItem {
                            found: other.yaml_type(),
                        });
                    }
                }
            }
            Some(Tools::List(names))
        }
        Some(other) => {
            return Err(ParseError::ToolsType {
                found: other.yaml_type(),
            });
        }
    };

    let mut blocks = Vec::new();
    for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
        match field(vendor_key(vendor)) {
            None => {}
            Some(YamlValue::Mapping(block)) => blocks.push((vendor, block.clone())),
            Some(other) => {
                return Err(ParseError::BlockNotMapping {
                    vendor,
                    found: other.yaml_type(),
                });
            }
        }
    }

    Ok(CanonicalAgent {
        name,
        description,
        model_tier,
        tools,
        body,
        blocks,
    })
}

/// Whether Python's `str.strip` strips the character: Unicode white space and the separators U+001C to U+001F.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

/// Whether Python reads the value as false: null, `false`, a zero number, or an empty string, byte string,
/// sequence, mapping, or set.
fn is_false(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null => true,
        YamlValue::Bool(flag) => !flag,
        YamlValue::Int(int) => int.limbs().is_empty(),
        YamlValue::Float(float) => *float == 0.0,
        YamlValue::String(text) => text.is_empty(),
        YamlValue::Bytes(bytes) => bytes.is_empty(),
        YamlValue::Sequence(items) | YamlValue::Set(items) => items.is_empty(),
        YamlValue::Omap(pairs) | YamlValue::Pairs(pairs) => pairs.is_empty(),
        YamlValue::Mapping(mapping) => mapping.is_empty(),
        YamlValue::Date(_) | YamlValue::Timestamp(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(frontmatter: &str) -> String {
        format!("---\n{frontmatter}\n---\nbody\n")
    }

    fn ok(frontmatter: &str) -> CanonicalAgent {
        parse(&file(frontmatter), "stem").unwrap()
    }

    fn err(frontmatter: &str) -> ParseError {
        parse(&file(frontmatter), "stem").unwrap_err()
    }

    #[test]
    fn a_full_file_reads_into_each_field() {
        let agent = ok(
            "name: a\ndescription: d\nmodel: opus\ntools: [Read, Grep]\nextra: 1\nclaude:\n  z: 1\n  a: 2\n  on: x\ncodex: {}\nopencode: {k: v}",
        );
        assert_eq!(agent.name, "a");
        assert_eq!(agent.description, "d");
        assert_eq!(agent.model_tier, "opus");
        assert_eq!(
            agent.tools,
            Some(Tools::List(vec!["Read".into(), "Grep".into()]))
        );
        assert_eq!(agent.body, "body\n");
        let vendors: Vec<Vendor> = agent.blocks.iter().map(|(v, _)| *v).collect();
        assert_eq!(vendors, [Vendor::Claude, Vendor::Codex, Vendor::Opencode]);
        let keys: Vec<&YamlValue> = agent.blocks[0].1.iter().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            [
                &YamlValue::String("z".into()),
                &YamlValue::String("a".into()),
                &YamlValue::Bool(true),
            ]
        );
        assert_eq!(
            agent.blocks[0].1.get(&YamlValue::Bool(true)),
            Some(&YamlValue::String("x".into()))
        );
    }

    #[test]
    fn an_unknown_top_level_key_changes_nothing() {
        assert_eq!(ok("description: d\nzzz: 1"), ok("description: d"));
    }

    #[test]
    fn the_frame_is_found_as_the_rules_give_it() {
        assert_eq!(parse("a: 1\n---\n", "s"), Err(ParseError::NoFrontmatter));
        assert_eq!(parse("", "s"), Err(ParseError::NoFrontmatter));
        let agent = parse(
            "---x ignored\ndescription: d\n  ---  \n\n\nbody\n\nmore\n",
            "s",
        )
        .unwrap();
        assert_eq!(agent.body, "body\n\nmore\n");
        assert_eq!(
            parse("---\ndescription: d\n", "s"),
            Err(ParseError::Unclosed)
        );
        assert_eq!(parse("---", "s"), Err(ParseError::Unclosed));
        let padded = "---\ndescription: d\n\u{1c}---\u{1f}\nbody";
        assert_eq!(parse(padded, "s").unwrap().body, "body");
    }

    #[test]
    fn the_top_level_must_be_a_mapping() {
        assert_eq!(
            parse("---\n---\n", "s"),
            Err(ParseError::NotMapping {
                found: YamlType::Null
            })
        );
        assert_eq!(
            err("- a"),
            ParseError::NotMapping {
                found: YamlType::Sequence
            }
        );
    }

    #[test]
    fn name_falls_back_to_the_stem_on_a_false_value() {
        for falsy in [
            "",
            "name:",
            "name: null",
            "name: \"\"",
            "name: 0",
            "name: 0.0",
            "name: false",
            "name: no",
            "name: []",
            "name: {}",
        ] {
            let frontmatter = format!("description: d\n{falsy}");
            assert_eq!(ok(&frontmatter).name, "stem", "{falsy}");
        }
        assert_eq!(
            err("name: 5\ndescription: d"),
            ParseError::NameType {
                found: YamlType::Int
            }
        );
    }

    #[test]
    fn an_unsafe_name_is_refused() {
        for bad in ["a/b", "'a\\b'", ".", ".."] {
            let frontmatter = format!("name: {bad}\ndescription: d");
            assert!(
                matches!(err(&frontmatter), ParseError::NameUnsafe { .. }),
                "{bad}"
            );
        }
        assert_eq!(
            parse(&file("description: d"), ".."),
            Err(ParseError::NameUnsafe { name: "..".into() })
        );
    }

    #[test]
    fn description_is_required_and_a_string() {
        assert_eq!(err("name: a"), ParseError::DescriptionMissing);
        assert_eq!(err("description: \"\""), ParseError::DescriptionMissing);
        assert_eq!(
            err("description: 5"),
            ParseError::DescriptionType {
                found: YamlType::Int
            }
        );
    }

    #[test]
    fn model_defaults_and_refuses() {
        assert_eq!(ok("description: d").model_tier, "sonnet");
        assert_eq!(ok("description: d\nmodel:").model_tier, "sonnet");
        assert_eq!(
            err("description: d\nmodel: false"),
            ParseError::ModelType {
                found: YamlType::Bool
            }
        );
        assert_eq!(
            err("description: d\nmodel: 0"),
            ParseError::ModelType {
                found: YamlType::Int
            }
        );
        assert_eq!(err("description: d\nmodel: \"\""), ParseError::ModelEmpty);
        assert_eq!(ok("description: d\nmodel: mystery").model_tier, "mystery");
    }

    #[test]
    fn tools_read_as_the_rows_give() {
        assert_eq!(ok("description: d").tools, None);
        assert_eq!(ok("description: d\ntools:").tools, None);
        assert_eq!(ok("description: d\ntools: \"*\"").tools, Some(Tools::All));
        assert_eq!(
            ok("description: d\ntools: []").tools,
            Some(Tools::List(vec![]))
        );
        assert_eq!(
            err("description: d\ntools: [Read, 3]"),
            ParseError::ToolsItem {
                found: YamlType::Int
            }
        );
        assert_eq!(
            err("description: d\ntools: Read, Grep"),
            ParseError::ToolsType {
                found: YamlType::String
            }
        );
    }

    #[test]
    fn a_block_must_be_a_mapping() {
        assert_eq!(
            err("description: d\ncodex:"),
            ParseError::BlockNotMapping {
                vendor: Vendor::Codex,
                found: YamlType::Null
            }
        );
        assert_eq!(
            err("description: d\nclaude: 3"),
            ParseError::BlockNotMapping {
                vendor: Vendor::Claude,
                found: YamlType::Int
            }
        );
    }

    #[test]
    fn the_first_failure_in_row_order_is_the_error() {
        assert_eq!(
            err("name: 5"),
            ParseError::NameType {
                found: YamlType::Int
            }
        );
    }

    #[test]
    fn yaml_failures_carry_the_reader_message() {
        let bad = "a: [";
        let YamlError::Refused(message) = read_yaml(bad).unwrap_err() else {
            panic!("expected a refusal");
        };
        assert_eq!(err(bad), ParseError::Yaml { message });
        let bad = "created: 2024-02-30";
        let YamlError::Unbuildable(message) = read_yaml(bad).unwrap_err() else {
            panic!("expected unbuildable");
        };
        assert_eq!(err(bad), ParseError::Unbuildable { message });
    }
}
