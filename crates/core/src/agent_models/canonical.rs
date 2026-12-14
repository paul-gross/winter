//! The canonical agent record an agent file is read into.

use std::path::{Path, PathBuf};

use super::yaml::{YamlError, YamlMapping, YamlType, YamlValue, read_yaml};
use crate::config_model::{AdoptExtensions, Vendor};
use crate::extensions::{
    Contribution, Extension, ExtensionManifest, ManifestError, adopts,
    load_dashboard_agent_manifest, load_manifest,
};
use crate::files::ReadFiles;
use crate::termination::ValueType;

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

/// An agent read from an extension, with where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct KnownAgent {
    pub extension: String,
    pub prefix: String,
    pub source: PathBuf,
    pub agent: CanonicalAgent,
}

/// Why an agent file could not be read into a canonical agent.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("cannot read the file: {0}")]
    Read(std::io::Error),
    #[error("the file is not UTF-8")]
    NotUtf8,
    #[error("{0}")]
    Parse(ParseError),
}

/// An extension's `agents_dir` that is declared but is no string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("agents_dir of {extension} must be a string, found {found}")]
pub struct AgentsDirType {
    pub extension: String,
    pub found: ValueType,
}

/// An extension-level failure that is no agent file's, reported by the walk, which skips the extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Uncaught {
    HooksNotTable { extension: String },
    AgentsDir(AgentsDirType),
}

/// The directory of the extension's agent files: the manifest's `agents_dir` as declared, else `agents` then
/// `.claude/agents`, the first that is a directory under the source; `None` when none is.
pub fn agents_root(
    files: &dyn ReadFiles,
    extension: &Extension,
    manifest: &ExtensionManifest,
) -> Result<Option<PathBuf>, AgentsDirType> {
    let candidates: Vec<&str> = match &manifest.agents_dir {
        Some(Ok(declared)) => vec![declared.as_str()],
        Some(Err(value)) => {
            return Err(AgentsDirType {
                extension: extension.name.clone(),
                found: value.found,
            });
        }
        None => vec!["agents", ".claude/agents"],
    };
    Ok(candidates
        .into_iter()
        .map(|candidate| extension.source.join(candidate))
        .find(|path| files.is_dir(path)))
}

/// The agent files of `root`, sorted by name: the files, links followed, whose name ends `.md` and is not
/// `README.md`. Nothing beneath a subdirectory; a directory that cannot be listed gives none.
pub fn candidate_files(files: &dyn ReadFiles, root: &Path) -> Vec<PathBuf> {
    let Ok(mut names) = files.entries(root) else {
        return Vec::new();
    };
    names.sort();
    names
        .into_iter()
        .filter(|name| {
            let text = name.to_string_lossy();
            text.ends_with(".md") && text != "README.md"
        })
        .map(|name| root.join(name))
        .filter(|path| files.is_file(path))
        .collect()
}

/// Reads the agent file at `path`: its text decoded as UTF-8 with line ends as `\n`, then [`parse`] with the
/// file name stem.
pub fn read_agent(files: &dyn ReadFiles, path: &Path) -> Result<CanonicalAgent, SourceError> {
    let bytes = match files.read(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Err(SourceError::Read(std::io::Error::from(
                std::io::ErrorKind::NotFound,
            )));
        }
        Err(error) => return Err(SourceError::Read(error)),
    };
    let text = String::from_utf8(bytes).map_err(|_| SourceError::NotUtf8)?;
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    parse(&text, &stem).map_err(SourceError::Parse)
}

/// Every agent of the extensions `mode` lets contribute agents, in walk order and undeduplicated.
///
/// An extension whose manifest `hooks` is no table, or whose `agents_dir` is no string, reaches `on_uncaught`
/// and is skipped; another manifest failure skips it silently; a file that cannot be read reaches
/// `on_unreadable` with the extension's name and the path, and the walk goes on.
pub fn known_agents(
    files: &dyn ReadFiles,
    extensions: &[&Extension],
    mode: AdoptExtensions,
    on_unreadable: &mut dyn FnMut(&str, &Path, &SourceError),
    on_uncaught: &mut dyn FnMut(&Uncaught),
) -> Vec<KnownAgent> {
    walk_agents(files, extensions, mode, on_unreadable, on_uncaught, None)
}

/// Only the dashboard supplies a legacy-manifest reporter. Adoption and agent discovery
/// are identical to the strict walk, including checks on the source directories.
pub(super) fn walk_agents(
    files: &dyn ReadFiles,
    extensions: &[&Extension],
    mode: AdoptExtensions,
    on_unreadable: &mut dyn FnMut(&str, &Path, &SourceError),
    on_uncaught: &mut dyn FnMut(&Uncaught),
    mut dashboard_legacy: Option<&mut dyn FnMut(&str)>,
) -> Vec<KnownAgent> {
    let mut known = Vec::new();
    for extension in extensions {
        if !adopts(mode, extension, Contribution::Agents) {
            continue;
        }
        let loaded = match dashboard_legacy.as_deref_mut() {
            Some(notify) => load_dashboard_agent_manifest(files, extension, notify),
            None => load_manifest(files, extension, extension.manifest),
        };
        let manifest = match loaded {
            Ok(manifest) => manifest,
            Err(ManifestError::HooksNotTable { .. }) => {
                on_uncaught(&Uncaught::HooksNotTable {
                    extension: extension.name.clone(),
                });
                continue;
            }
            Err(_) => continue,
        };
        let root = match agents_root(files, extension, &manifest) {
            Ok(Some(root)) => root,
            Ok(None) => continue,
            Err(cause) => {
                on_uncaught(&Uncaught::AgentsDir(cause));
                continue;
            }
        };
        for path in candidate_files(files, &root) {
            match read_agent(files, &path) {
                Ok(agent) => known.push(KnownAgent {
                    extension: extension.name.clone(),
                    prefix: manifest.prefix.clone(),
                    source: path,
                    agent,
                }),
                Err(cause) => on_unreadable(&extension.name, &path, &cause),
            }
        }
    }
    known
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

    mod known {
        use super::*;
        use crate::extensions::{ExtensionKind, Membership};
        use crate::files::MemoryFiles;
        use crate::termination::ConfigValue;

        fn extension(name: &str, manifest: bool) -> Extension {
            Extension {
                name: name.into(),
                kind: ExtensionKind::Standalone,
                membership: Membership::Adopted,
                manifest,
                source: format!("/ws/{name}").into(),
                prefix: None,
                load: None,
                entry: None,
                config_dir: PathBuf::new(),
            }
        }

        fn manifest(agents_dir: Option<Result<String, ConfigValue>>) -> ExtensionManifest {
            ExtensionManifest {
                prefix: "p".into(),
                skills_dir: None,
                agents_dir,
                hooks: vec![],
                doctor: None,
                lint: vec![],
                requires: vec![],
                description: None,
                load: None,
                exclude_paths: vec![],
                exclude_space_kinds: vec![],
            }
        }

        const AGENT: &[u8] = b"---\ndescription: d\n---\nbody\n";

        #[test]
        fn the_root_is_the_first_default_directory() {
            let e = extension("x", true);
            let both = MemoryFiles::default()
                .dir("/ws/x/agents")
                .dir("/ws/x/.claude/agents");
            assert_eq!(
                agents_root(&both, &e, &manifest(None)),
                Ok(Some("/ws/x/agents".into()))
            );
            let claude = MemoryFiles::default().dir("/ws/x/.claude/agents");
            assert_eq!(
                agents_root(&claude, &e, &manifest(None)),
                Ok(Some("/ws/x/.claude/agents".into()))
            );
            let none = MemoryFiles::default().dir("/ws/x");
            assert_eq!(agents_root(&none, &e, &manifest(None)), Ok(None));
        }

        #[test]
        fn a_declared_directory_leaves_the_defaults_unread() {
            let e = extension("x", true);
            let files = MemoryFiles::default()
                .dir("/ws/x/agents")
                .dir("/ws/x/custom");
            assert_eq!(
                agents_root(&files, &e, &manifest(Some(Ok("custom".into())))),
                Ok(Some("/ws/x/custom".into()))
            );
            let files = MemoryFiles::default().dir("/ws/x/agents");
            assert_eq!(
                agents_root(&files, &e, &manifest(Some(Ok("custom".into())))),
                Ok(None)
            );
        }

        #[test]
        fn a_link_to_a_directory_is_followed() {
            let e = extension("x", true);
            let files = MemoryFiles::default()
                .dir("/ws/x/real")
                .link("/ws/x/agents", "real");
            assert_eq!(
                agents_root(&files, &e, &manifest(None)),
                Ok(Some("/ws/x/agents".into()))
            );
        }

        #[test]
        fn an_agents_dir_that_is_no_string_is_a_type_error() {
            let e = extension("x", true);
            let value = ConfigValue {
                text: "3".into(),
                found: ValueType::Integer,
            };
            assert_eq!(
                agents_root(&MemoryFiles::default(), &e, &manifest(Some(Err(value)))),
                Err(AgentsDirType {
                    extension: "x".into(),
                    found: ValueType::Integer
                })
            );
        }

        #[test]
        fn candidates_are_the_markdown_files_sorted() {
            let files = MemoryFiles::default()
                .with("/r/b.md", b"")
                .with("/r/a.md", b"")
                .with("/r/README.md", b"")
                .with("/r/notes.txt", b"")
                .with("/r/X.MD", b"")
                .with("/r/sub/c.md", b"")
                .with("/r/target.txt", b"")
                .link("/r/l.md", "target.txt");
            let names: Vec<PathBuf> = ["a.md", "b.md", "l.md"]
                .iter()
                .map(|n| Path::new("/r").join(n))
                .collect();
            assert_eq!(candidate_files(&files, Path::new("/r")), names);
        }

        #[test]
        fn an_unlistable_directory_has_no_candidates() {
            let files =
                MemoryFiles::default().failing_dir("/r", std::io::ErrorKind::PermissionDenied);
            assert!(candidate_files(&files, Path::new("/r")).is_empty());
        }

        #[test]
        fn the_stem_is_the_name_without_its_last_extension() {
            for (file, stem) in [
                ("app-runner.md", "app-runner"),
                ("a.b.md", "a.b"),
                (".md", ".md"),
            ] {
                let files = MemoryFiles::default().with(&format!("/r/{file}"), AGENT);
                let agent = read_agent(&files, &Path::new("/r").join(file)).unwrap();
                assert_eq!(agent.name, stem);
            }
        }

        #[test]
        fn line_ends_read_as_newlines() {
            let files = MemoryFiles::default().with(
                "/r/a.md",
                b"---\r\ndescription: d\r\n---\r\none\rtwo\r\nthree",
            );
            let agent = read_agent(&files, Path::new("/r/a.md")).unwrap();
            assert_eq!(agent.body, "one\ntwo\nthree");
        }

        #[test]
        fn unreadable_files_are_source_errors() {
            let files = MemoryFiles::default()
                .with("/r/bin.md", b"---\n\xff\n---\n")
                .with("/r/plain.md", b"no frontmatter");
            assert!(matches!(
                read_agent(&files, Path::new("/r/bin.md")),
                Err(SourceError::NotUtf8)
            ));
            assert!(matches!(
                read_agent(&files, Path::new("/r/plain.md")),
                Err(SourceError::Parse(ParseError::NoFrontmatter))
            ));
            assert!(matches!(
                read_agent(&files, Path::new("/r/missing.md")),
                Err(SourceError::Read(_))
            ));
        }

        type Unreadable = Vec<(String, PathBuf, String)>;

        fn walk(
            files: &MemoryFiles,
            extensions: &[&Extension],
            mode: AdoptExtensions,
        ) -> (Vec<KnownAgent>, Unreadable, Vec<Uncaught>) {
            let mut unreadable = Vec::new();
            let mut uncaught = Vec::new();
            let agents = known_agents(
                files,
                extensions,
                mode,
                &mut |e, p, c| unreadable.push((e.to_string(), p.to_path_buf(), c.to_string())),
                &mut |u| uncaught.push(u.clone()),
            );
            (agents, unreadable, uncaught)
        }

        #[test]
        fn adoption_decides_who_is_walked() {
            let with = extension("with", true);
            let without = extension("without", false);
            let files = MemoryFiles::default()
                .with("/ws/with/winter-ext.toml", b"prefix = 'w'")
                .with("/ws/with/agents/a.md", AGENT)
                .with("/ws/without/agents/b.md", AGENT);
            let set = [&with, &without];
            let (none, ..) = walk(&files, &set, AdoptExtensions::None);
            assert!(none.is_empty());
            let (winter, ..) = walk(&files, &set, AdoptExtensions::Winter);
            assert_eq!(winter.len(), 1);
            assert_eq!(winter[0].extension, "with");
            assert_eq!(winter[0].prefix, "w");
            assert_eq!(winter[0].source, Path::new("/ws/with/agents/a.md"));
            assert_eq!(winter[0].agent.name, "a");
        }

        #[test]
        fn extension_failures_skip_the_extension_only() {
            let hooks = extension("hooks", true);
            let dir = extension("dir", true);
            let broken = extension("broken", true);
            let fine = extension("fine", true);
            let files = MemoryFiles::default()
                .with("/ws/hooks/winter-ext.toml", b"hooks = true")
                .with("/ws/hooks/agents/a.md", AGENT)
                .with("/ws/dir/winter-ext.toml", b"agents_dir = 3")
                .with("/ws/broken/winter-ext.toml", b"provides = false")
                .with("/ws/broken/agents/a.md", AGENT)
                .with("/ws/fine/winter-ext.toml", b"")
                .with("/ws/fine/agents/a.md", AGENT);
            let (agents, unreadable, uncaught) = walk(
                &files,
                &[&hooks, &dir, &broken, &fine],
                AdoptExtensions::Winter,
            );
            assert_eq!(agents.len(), 1);
            assert_eq!(agents[0].extension, "fine");
            assert!(unreadable.is_empty());
            assert_eq!(
                uncaught,
                [
                    Uncaught::HooksNotTable {
                        extension: "hooks".into()
                    },
                    Uncaught::AgentsDir(AgentsDirType {
                        extension: "dir".into(),
                        found: ValueType::Integer
                    }),
                ]
            );
        }

        #[test]
        fn a_failing_file_is_reported_and_the_next_is_read() {
            let e = extension("x", true);
            let files = MemoryFiles::default()
                .with("/ws/x/winter-ext.toml", b"")
                .with("/ws/x/agents/a.md", b"no frontmatter")
                .with("/ws/x/agents/b.md", b"---\n\xff\n---\n")
                .with("/ws/x/agents/c.md", AGENT);
            let (agents, unreadable, uncaught) = walk(&files, &[&e], AdoptExtensions::Winter);
            assert_eq!(agents.len(), 1);
            assert!(uncaught.is_empty());
            let paths: Vec<&PathBuf> = unreadable.iter().map(|(_, p, _)| p).collect();
            assert_eq!(
                paths,
                [
                    Path::new("/ws/x/agents/a.md"),
                    Path::new("/ws/x/agents/b.md")
                ]
            );
            assert!(unreadable.iter().all(|(name, ..)| name == "x"));
        }

        #[test]
        fn repeated_names_are_not_deduplicated() {
            let one = extension("one", true);
            let two = extension("two", true);
            let named = b"---\nname: alpha\ndescription: d\n---\n";
            let files = MemoryFiles::default()
                .with("/ws/one/winter-ext.toml", b"")
                .with("/ws/one/agents/a.md", named)
                .with("/ws/one/agents/b.md", named)
                .with("/ws/two/winter-ext.toml", b"")
                .with("/ws/two/agents/c.md", named);
            let (agents, ..) = walk(&files, &[&one, &two], AdoptExtensions::Winter);
            let order: Vec<(&str, &str)> = agents
                .iter()
                .map(|a| (a.extension.as_str(), a.agent.name.as_str()))
                .collect();
            assert_eq!(
                order,
                [("one", "alpha"), ("one", "alpha"), ("two", "alpha")]
            );
        }
    }
}
