//! Read-only declarations from an extension checkout's `winter-ext.toml`.

use std::path::{Component, Path};

use toml::{Table, Value};

use super::Extension;
use crate::config_model::{LoadMode, config_value, is_empty_form, value_type};
use crate::files::ReadFiles;
use crate::termination::{ConfigValue, FileCause, TomlParseError, ValueType};

/// The declarations shared by extension readers, without executing any declared program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionManifest {
    pub prefix: String,
    /// A declared string, or the unvalidated value for readers that use this path.
    /// `None` selects `skills`, then `.claude/skills`.
    pub skills_dir: Option<Result<String, ConfigValue>>,
    /// As for `skills_dir`; defaults to `agents`, then `.claude/agents`.
    pub agents_dir: Option<Result<String, ConfigValue>>,
    /// String-valued hooks in file order, including empty strings and unknown names.
    pub hooks: Vec<(String, String)>,
    pub doctor: Option<String>,
    /// Non-empty script paths only; lint ignore declarations belong to their reader.
    pub lint: Vec<String>,
    pub requires: Vec<String>,
    pub description: Option<String>,
    pub load: Option<LoadMode>,
    /// Reserved for excludes declarations; currently empty.
    pub exclude_paths: Vec<String>,
    /// Reserved for excludes declarations; currently empty.
    pub exclude_space_kinds: Vec<String>,
}

/// Why an extension manifest could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// The rendered configuration file cause, retaining equality for repository messages.
    #[error("cannot read winter-ext.toml: {cause}")]
    File { cause: String },
    #[error("load must be eager or lazy, not {value}")]
    Load { value: ConfigValue },
    #[error("hooks must be a table, found {found}")]
    HooksNotTable { found: ValueType },
    #[error("{key} must stay within the extension checkout, not {value:?}")]
    SourceDirEscape { key: SourceDirKey, value: String },
    #[error("prefix must be a non-empty name other than . or .. with no / or \\, not {value}")]
    PrefixInvalid { value: ConfigValue },
    #[error("{key}")]
    RemovedKey { key: RemovedManifestKey },
}

/// A manifest key superseded by built-in services or workspace provisioning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RemovedManifestKey {
    #[error(
        "[provides] is no longer read: service providers are built in; the extension's repository entry can be removed"
    )]
    Provides,
    #[error(
        "[implements] is no longer read: service providers are built in; the extension's repository entry can be removed"
    )]
    Implements,
    #[error(
        "orchestrate_services is no longer read: service providers are built in; the extension's repository entry can be removed"
    )]
    OrchestrateServices,
    #[error(
        "[[service]] is no longer read: service providers are built in; the extension's repository entry can be removed"
    )]
    Service,
    #[error(
        "[provision] is no longer read: provisioning is declared in the workspace configuration's [provision] table"
    )]
    Provision,
}

/// The source-directory declaration that escapes its checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SourceDirKey {
    #[error("skills_dir")]
    SkillsDir,
    #[error("agents_dir")]
    AgentsDir,
}

/// Read the current manifest, or use an empty declaration when `present` is false.
///
/// An absent declaration reads nothing. A declared file that has disappeared is a file error.
/// Validation stops at the first failure: file, prefix, skill root, agent root, hooks, removed
/// keys, then load mode. Non-string source roots are retained for the readers that use them.
/// This call writes nothing, starts no program, and caches nothing between calls.
pub fn load(
    files: &dyn ReadFiles,
    extension: &Extension,
    present: bool,
) -> Result<ExtensionManifest, ManifestError> {
    let table = if present {
        read(files, &extension.source.join("winter-ext.toml"))?
    } else {
        Table::new()
    };
    let prefix = prefix(&table, extension)?;
    let skills_dir = source_dir(
        files,
        &extension.source,
        table.get("skills_dir"),
        SourceDirKey::SkillsDir,
    )?;
    let agents_dir = source_dir(
        files,
        &extension.source,
        table.get("agents_dir"),
        SourceDirKey::AgentsDir,
    )?;
    let hooks = hooks(table.get("hooks"))?;
    for (name, key) in [
        ("provides", RemovedManifestKey::Provides),
        ("implements", RemovedManifestKey::Implements),
        (
            "orchestrate_services",
            RemovedManifestKey::OrchestrateServices,
        ),
        ("service", RemovedManifestKey::Service),
        ("provision", RemovedManifestKey::Provision),
    ] {
        if table.contains_key(name) {
            return Err(ManifestError::RemovedKey { key });
        }
    }
    let load = match table.get("load") {
        None => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(value)) if value == "eager" => Some(LoadMode::Eager),
        Some(Value::String(value)) if value == "lazy" => Some(LoadMode::Lazy),
        Some(value) => {
            return Err(ManifestError::Load {
                value: config_value(value),
            });
        }
    };
    Ok(ExtensionManifest {
        prefix,
        skills_dir,
        agents_dir,
        hooks,
        doctor: nonempty_string(table.get("doctor")),
        lint: lint(table.get("lint")),
        requires: string_items(table.get("requires")),
        description: nonempty_string(table.get("description")),
        load,
        exclude_paths: Vec::new(),
        exclude_space_kinds: Vec::new(),
    })
}

/// Whether two prefixes coincide or one extends the other after a hyphen.
pub fn overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('-'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('-'))
}

fn read(files: &dyn ReadFiles, path: &Path) -> Result<Table, ManifestError> {
    let failure = |cause: FileCause| ManifestError::File {
        cause: cause.to_string(),
    };
    let bytes = files
        .read(path)
        .map_err(|error| failure(FileCause::Io(error)))?
        .ok_or_else(|| failure(FileCause::Io(std::io::ErrorKind::NotFound.into())))?;
    toml::from_slice(&bytes).map_err(|error| failure(FileCause::Toml(TomlParseError::from(error))))
}

fn prefix(table: &Table, extension: &Extension) -> Result<String, ManifestError> {
    let value = extension
        .prefix
        .as_ref()
        .filter(|prefix| !prefix.is_empty())
        .map(|prefix| Value::String(prefix.clone()))
        .or_else(|| {
            table
                .get("prefix")
                .filter(|value| !is_empty_form(value))
                .cloned()
        })
        .or_else(|| {
            table
                .get("name")
                .filter(|value| !is_empty_form(value))
                .cloned()
        })
        .unwrap_or_else(|| Value::String(extension.name.clone()));
    match &value {
        Value::String(text)
            if !text.is_empty() && text != "." && text != ".." && !text.contains(['/', '\\']) =>
        {
            Ok(text.clone())
        }
        _ => Err(ManifestError::PrefixInvalid {
            value: config_value(&value),
        }),
    }
}

fn source_dir(
    files: &dyn ReadFiles,
    source: &Path,
    value: Option<&Value>,
    key: SourceDirKey,
) -> Result<Option<Result<String, ConfigValue>>, ManifestError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Value::String(text) = value else {
        return Ok(Some(Err(config_value(value))));
    };
    let path = Path::new(text);
    if path.is_absolute()
        || path.components().any(|part| part == Component::ParentDir)
        || !files
            .resolve(&source.join(path))
            .starts_with(files.resolve(source))
    {
        return Err(ManifestError::SourceDirEscape {
            key,
            value: text.clone(),
        });
    }
    Ok(Some(Ok(text.clone())))
}

fn hooks(value: Option<&Value>) -> Result<Vec<(String, String)>, ManifestError> {
    match value {
        Some(Value::Table(table)) => Ok(table
            .iter()
            .filter_map(|(name, value)| {
                value
                    .as_str()
                    .map(|script| (name.clone(), script.to_owned()))
            })
            .collect()),
        Some(value) if !is_empty_form(value) => Err(ManifestError::HooksNotTable {
            found: value_type(value),
        }),
        _ => Ok(Vec::new()),
    }
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn string_items(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| nonempty_string(Some(value)))
        .collect()
}

fn lint(value: Option<&Value>) -> Vec<String> {
    let value = match value {
        Some(Value::Table(table)) => table.get("scripts"),
        other => other,
    };
    match value {
        Some(Value::String(_)) => nonempty_string(value).into_iter().collect(),
        _ => string_items(value),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::config_model::LoadMode;
    use crate::extensions::{Extension, ExtensionKind, Membership};
    use crate::files::{MemoryFiles, ReadFiles};
    use crate::termination::{ConfigValue, ValueType};

    const MANIFEST: &str = "/checkout/winter-ext.toml";

    fn extension() -> Extension {
        Extension {
            name: "catalog".into(),
            kind: ExtensionKind::Standalone,
            membership: Membership::Adopted,
            manifest: true,
            source: "/checkout".into(),
            prefix: None,
            load: None,
            entry: None,
            config_dir: "/config".into(),
        }
    }

    fn read(text: &str) -> Result<ExtensionManifest, ManifestError> {
        load(
            &MemoryFiles::default().with(MANIFEST, text.as_bytes()),
            &extension(),
            true,
        )
    }

    fn string(value: &str) -> ConfigValue {
        ConfigValue {
            text: format!("{value:?}"),
            found: ValueType::String,
        }
    }

    fn defaults(manifest: &ExtensionManifest, prefix: &str) {
        assert_eq!(manifest.prefix, prefix);
        assert_eq!(manifest.skills_dir, None);
        assert_eq!(manifest.agents_dir, None);
        assert_eq!(manifest.doctor, None);
        assert_eq!(manifest.description, None);
        assert_eq!(manifest.load, None);
        assert!(manifest.hooks.is_empty());
        assert!(manifest.lint.is_empty());
        assert!(manifest.requires.is_empty());
        assert!(manifest.exclude_paths.is_empty());
        assert!(manifest.exclude_space_kinds.is_empty());
    }

    struct CountingFiles {
        files: MemoryFiles,
        reads: AtomicUsize,
    }

    impl ReadFiles for CountingFiles {
        fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.files.read(path)
        }
        fn is_file(&self, path: &Path) -> bool {
            self.files.is_file(path)
        }
        fn exists(&self, path: &Path) -> bool {
            self.files.exists(path)
        }
        fn missing(&self, path: &Path) -> bool {
            self.files.missing(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            self.files.is_dir(path)
        }
        fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
            self.files.entries(path)
        }
        fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
            self.files.read_link(path)
        }
    }

    #[test]
    fn absent_manifest_reads_nothing_and_has_empty_file_defaults() {
        let files = CountingFiles {
            files: MemoryFiles::default().with(MANIFEST, b"invalid ["),
            reads: AtomicUsize::new(0),
        };
        defaults(&load(&files, &extension(), false).unwrap(), "catalog");
        assert_eq!(files.reads.load(Ordering::Relaxed), 0);
        defaults(&read("").unwrap(), "catalog");
    }

    #[test]
    fn absent_and_empty_manifests_use_workspace_prefix() {
        let mut entry = extension();
        entry.prefix = Some("workspace".into());
        let files = MemoryFiles::default().with(MANIFEST, b"");
        for present in [false, true] {
            defaults(&load(&files, &entry, present).unwrap(), "workspace");
        }
    }

    #[test]
    fn missing_manifest_is_a_file_error() {
        assert_eq!(
            load(&MemoryFiles::default(), &extension(), true),
            Err(ManifestError::File {
                cause: FileCause::Io(io::ErrorKind::NotFound.into()).to_string(),
            })
        );
    }

    #[test]
    fn directory_manifest_is_a_file_error() {
        assert_eq!(
            load(&MemoryFiles::default().dir(MANIFEST), &extension(), true),
            Err(ManifestError::File {
                cause: FileCause::Io(io::ErrorKind::IsADirectory.into()).to_string(),
            })
        );
    }

    #[test]
    fn unreadable_manifest_is_a_file_error() {
        let files = MemoryFiles::default().failing(MANIFEST, io::ErrorKind::PermissionDenied);
        assert_eq!(
            load(&files, &extension(), true),
            Err(ManifestError::File {
                cause: FileCause::Io(io::ErrorKind::PermissionDenied.into()).to_string(),
            })
        );
    }

    #[test]
    fn invalid_toml_is_a_file_error_before_prefix_validation() {
        let mut entry = extension();
        entry.prefix = Some("a/b".into());
        let files = MemoryFiles::default().with(MANIFEST, b"name = [");
        let parse_error = toml::from_str::<Table>("name = [").unwrap_err();
        assert_eq!(
            load(&files, &entry, true),
            Err(ManifestError::File {
                cause: FileCause::Toml(TomlParseError::from(parse_error)).to_string(),
            })
        );
    }

    #[test]
    fn description_keeps_only_nonempty_strings() {
        for value in ["\"\"", "3", "[]"] {
            assert_eq!(
                read(&format!("description = {value}")).unwrap().description,
                None
            );
        }
        assert_eq!(
            read("description = 'About'")
                .unwrap()
                .description
                .as_deref(),
            Some("About")
        );
    }

    #[test]
    fn doctor_keeps_only_nonempty_strings() {
        for value in ["\"\"", "3", "[]"] {
            assert_eq!(read(&format!("doctor = {value}")).unwrap().doctor, None);
        }
        assert_eq!(
            read("doctor = 'check.sh'").unwrap().doctor.as_deref(),
            Some("check.sh")
        );
    }

    #[test]
    fn lint_string_is_one_script() {
        assert_eq!(read("lint = 'a.sh'").unwrap().lint, ["a.sh"]);
    }

    #[test]
    fn lint_array_drops_empty_and_nonstring_items() {
        assert_eq!(read("lint = ['a.sh', '', 3]").unwrap().lint, ["a.sh"]);
    }

    #[test]
    fn lint_table_reads_scripts_and_ignores_ignore_declarations() {
        assert_eq!(
            read("[lint]\nscripts = ['b.sh']\n[lint.ignore]\npaths = ['x']")
                .unwrap()
                .lint,
            ["b.sh"]
        );
    }

    #[test]
    fn other_lint_shapes_have_no_scripts() {
        for text in ["lint = 3", "lint = ''", "[lint]\nscripts = 3", "[lint]"] {
            assert!(read(text).unwrap().lint.is_empty(), "{text}");
        }
    }

    #[test]
    fn requires_ignores_nonarrays_and_filters_array_items() {
        assert!(read("requires = 'x'").unwrap().requires.is_empty());
        assert_eq!(read("requires = ['a', '', 1]").unwrap().requires, ["a"]);
    }

    #[test]
    fn load_accepts_eager_lazy_and_empty() {
        for (text, expected) in [
            ("'eager'", Some(LoadMode::Eager)),
            ("'lazy'", Some(LoadMode::Lazy)),
            ("''", None),
        ] {
            assert_eq!(read(&format!("load = {text}")).unwrap().load, expected);
        }
    }

    #[test]
    fn invalid_load_retains_the_declared_value() {
        for (text, value) in [
            ("'none'", string("none")),
            ("'never'", string("never")),
            (
                "1",
                ConfigValue {
                    text: "1".into(),
                    found: ValueType::Integer,
                },
            ),
        ] {
            assert_eq!(
                read(&format!("load = {text}")).unwrap_err(),
                ManifestError::Load { value }
            );
        }
    }

    #[test]
    fn source_directories_retain_nonstring_values_without_error() {
        let manifest = read("skills_dir = 3\nagents_dir = false").unwrap();
        assert_eq!(
            manifest.skills_dir,
            Some(Err(ConfigValue {
                text: "3".into(),
                found: ValueType::Integer
            }))
        );
        assert_eq!(
            manifest.agents_dir,
            Some(Err(ConfigValue {
                text: "false".into(),
                found: ValueType::Boolean
            }))
        );
    }

    #[test]
    fn source_directories_keep_relative_and_empty_strings() {
        for value in ["sub/skills", ""] {
            let manifest =
                read(&format!("skills_dir = '{value}'\nagents_dir = '{value}'")).unwrap();
            assert_eq!(manifest.skills_dir, Some(Ok(value.into())));
            assert_eq!(manifest.agents_dir, Some(Ok(value.into())));
        }
    }

    #[test]
    fn hooks_keep_strings_in_file_order_including_empty_and_unknown_keys() {
        let manifest = read("[hooks]\non_workspace_reconcile = 'last.sh'\non_other = 'x.sh'\non_env_init = ''\non_env_destroy = 3").unwrap();
        assert_eq!(
            manifest.hooks,
            vec![
                ("on_workspace_reconcile".into(), "last.sh".into()),
                ("on_other".into(), "x.sh".into()),
                ("on_env_init".into(), "".into()),
            ]
        );
    }

    #[test]
    fn falsy_hooks_are_no_hooks() {
        for value in ["false", "''", "0", "0.0", "[]", "{}"] {
            assert!(
                read(&format!("hooks = {value}")).unwrap().hooks.is_empty(),
                "{value}"
            );
        }
    }

    #[test]
    fn truthy_nontable_hooks_report_their_type() {
        for (value, found) in [
            ("'x'", ValueType::String),
            ("1", ValueType::Integer),
            ("true", ValueType::Boolean),
            ("[1]", ValueType::Array),
        ] {
            assert_eq!(
                read(&format!("hooks = {value}")).unwrap_err(),
                ManifestError::HooksNotTable { found }
            );
        }
    }

    #[test]
    fn each_prefix_resolution_step_wins_over_the_next() {
        let mut entry = extension();
        entry.prefix = Some("workspace".into());
        let files = MemoryFiles::default().with(MANIFEST, b"prefix = 'manifest'\nname = 'name'");
        assert_eq!(load(&files, &entry, true).unwrap().prefix, "workspace");
        entry.prefix = Some(String::new());
        assert_eq!(load(&files, &entry, true).unwrap().prefix, "manifest");
        assert_eq!(read("name = 'name'").unwrap().prefix, "name");
        assert_eq!(read("").unwrap().prefix, "catalog");
    }

    #[test]
    fn falsy_manifest_prefixes_fall_through_to_name() {
        for value in ["''", "0", "0.0", "false", "[]", "{}"] {
            assert_eq!(
                read(&format!("prefix = {value}\nname = 'name'"))
                    .unwrap()
                    .prefix,
                "name",
                "{value}"
            );
        }
    }

    #[test]
    fn falsy_manifest_names_fall_through_to_catalog() {
        for value in ["''", "0", "0.0", "false", "[]", "{}"] {
            assert_eq!(
                read(&format!("name = {value}")).unwrap().prefix,
                "catalog",
                "{value}"
            );
        }
    }

    #[test]
    fn reached_truthy_nonstring_prefix_or_name_is_invalid() {
        for (text, value) in [
            (
                "prefix = 3",
                ConfigValue {
                    text: "3".into(),
                    found: ValueType::Integer,
                },
            ),
            (
                "name = true",
                ConfigValue {
                    text: "true".into(),
                    found: ValueType::Boolean,
                },
            ),
        ] {
            assert_eq!(
                read(text).unwrap_err(),
                ManifestError::PrefixInvalid { value }
            );
        }
    }

    #[test]
    fn unreached_nonstring_prefix_values_are_not_validated() {
        assert_eq!(read("prefix = 'ok'\nname = true").unwrap().prefix, "ok");
        let mut entry = extension();
        entry.prefix = Some("workspace".into());
        let files = MemoryFiles::default().with(MANIFEST, b"prefix = 3\nname = true");
        assert_eq!(load(&files, &entry, true).unwrap().prefix, "workspace");
    }

    #[test]
    fn unsafe_resolved_prefixes_are_invalid() {
        for value in ["a/b", r"a\b", ".", ".."] {
            assert_eq!(
                read(&format!("prefix = '{value}'")).unwrap_err(),
                ManifestError::PrefixInvalid {
                    value: config_value(&Value::String(value.to_owned()))
                }
            );
        }
    }

    #[test]
    fn absent_manifest_still_validates_workspace_prefix() {
        let mut entry = extension();
        entry.prefix = Some("a/b".into());
        assert_eq!(
            load(&MemoryFiles::default(), &entry, false).unwrap_err(),
            ManifestError::PrefixInvalid {
                value: string("a/b")
            }
        );
    }

    #[test]
    fn empty_resolved_catalog_prefix_is_invalid() {
        let mut entry = extension();
        entry.name.clear();
        assert_eq!(
            load(&MemoryFiles::default(), &entry, false).unwrap_err(),
            ManifestError::PrefixInvalid { value: string("") }
        );
    }

    #[test]
    fn standalone_checkout_path_does_not_replace_catalog_name() {
        let mut entry = extension();
        entry.source = "/elsewhere".into();
        let files = MemoryFiles::default().with("/elsewhere/winter-ext.toml", b"");
        assert_eq!(load(&files, &entry, true).unwrap().prefix, "catalog");
    }

    #[test]
    fn overlap_requires_equality_or_a_hyphen_boundary_in_either_order() {
        for (a, b, expected) in [
            ("kit", "kit", true),
            ("kit", "kit-x", true),
            ("kit", "kit-", true),
            ("kit", "kitx", false),
            ("kit-x", "kit-y", false),
        ] {
            assert_eq!(overlap(a, b), expected, "{a}/{b}");
            assert_eq!(overlap(b, a), expected, "{b}/{a}");
        }
    }

    #[test]
    fn skills_directory_rejects_absolute_and_parent_segments() {
        for value in ["/abs", "a/../b", ".."] {
            assert_eq!(
                read(&format!("skills_dir = '{value}'")).unwrap_err(),
                ManifestError::SourceDirEscape {
                    key: SourceDirKey::SkillsDir,
                    value: value.into()
                }
            );
        }
    }

    #[test]
    fn agents_directory_rejects_absolute_paths() {
        assert_eq!(
            read("agents_dir = '/abs'").unwrap_err(),
            ManifestError::SourceDirEscape {
                key: SourceDirKey::AgentsDir,
                value: "/abs".into()
            }
        );
    }

    #[test]
    fn source_directory_link_outside_checkout_is_rejected() {
        let files = MemoryFiles::default()
            .with(MANIFEST, b"skills_dir = 'linked/skills'")
            .link("/checkout/linked", "/outside");
        assert_eq!(
            load(&files, &extension(), true).unwrap_err(),
            ManifestError::SourceDirEscape {
                key: SourceDirKey::SkillsDir,
                value: "linked/skills".into()
            }
        );
    }

    #[test]
    fn source_directory_link_inside_checkout_is_accepted() {
        let files = MemoryFiles::default()
            .with(MANIFEST, b"skills_dir = 'linked/skills'")
            .link("/checkout/linked", "internal");
        assert_eq!(
            load(&files, &extension(), true).unwrap().skills_dir,
            Some(Ok("linked/skills".into()))
        );
    }

    #[test]
    fn source_checkout_is_resolved_before_containment_is_checked() {
        let mut entry = extension();
        entry.source = "/alias".into();
        let files = MemoryFiles::default()
            .with(MANIFEST, b"skills_dir = 'skills'")
            .link("/alias", "/checkout");
        assert_eq!(
            load(&files, &entry, true).unwrap().skills_dir,
            Some(Ok("skills".into()))
        );
    }

    #[test]
    fn each_removed_key_is_rejected_even_when_false() {
        for (text, key) in [
            ("[provides]", RemovedManifestKey::Provides),
            ("provides = false", RemovedManifestKey::Provides),
            ("[implements]", RemovedManifestKey::Implements),
            (
                "orchestrate_services = false",
                RemovedManifestKey::OrchestrateServices,
            ),
            ("[[service]]", RemovedManifestKey::Service),
            ("[provision]", RemovedManifestKey::Provision),
        ] {
            assert_eq!(
                read(text).unwrap_err(),
                ManifestError::RemovedKey { key },
                "{text}"
            );
        }
    }

    #[test]
    fn removed_keys_have_fixed_precedence_not_file_order() {
        for (text, key) in [
            ("[[service]]\n[provides]", RemovedManifestKey::Provides),
            ("[provision]\n[[service]]", RemovedManifestKey::Service),
            ("[implements]\n[provides]", RemovedManifestKey::Provides),
            (
                "orchestrate_services = false\n[implements]",
                RemovedManifestKey::Implements,
            ),
            (
                "orchestrate_services = false\n[[service]]",
                RemovedManifestKey::OrchestrateServices,
            ),
        ] {
            assert_eq!(
                read(text).unwrap_err(),
                ManifestError::RemovedKey { key },
                "{text}"
            );
        }
    }

    #[test]
    fn unknown_top_level_and_hook_keys_are_accepted() {
        let manifest = read("colour = 1\n[hooks]\non_other = 'x.sh'").unwrap();
        assert_eq!(manifest.hooks, vec![("on_other".into(), "x.sh".into())]);
    }

    #[test]
    fn excludes_are_not_read_in_this_slice() {
        let manifest = read("excludes = 3").unwrap();
        assert!(manifest.exclude_paths.is_empty());
        assert!(manifest.exclude_space_kinds.is_empty());
    }

    #[test]
    fn prefix_failure_precedes_source_directory_failure() {
        assert_eq!(
            read("prefix = '.'\nskills_dir = '/abs'").unwrap_err(),
            ManifestError::PrefixInvalid { value: string(".") }
        );
    }

    #[test]
    fn skills_directory_failure_precedes_agents_directory_failure() {
        assert_eq!(
            read("agents_dir = '/agents'\nskills_dir = '/skills'").unwrap_err(),
            ManifestError::SourceDirEscape {
                key: SourceDirKey::SkillsDir,
                value: "/skills".into()
            }
        );
    }

    #[test]
    fn source_directory_failure_precedes_hooks_failure() {
        assert_eq!(
            read("hooks = true\nagents_dir = '/abs'").unwrap_err(),
            ManifestError::SourceDirEscape {
                key: SourceDirKey::AgentsDir,
                value: "/abs".into()
            }
        );
    }

    #[test]
    fn hooks_failure_precedes_removed_key_failure() {
        assert_eq!(
            read("provides = false\nhooks = true").unwrap_err(),
            ManifestError::HooksNotTable {
                found: ValueType::Boolean
            }
        );
    }

    #[test]
    fn removed_key_failure_precedes_load_failure() {
        assert_eq!(
            read("load = 'never'\nprovision = false").unwrap_err(),
            ManifestError::RemovedKey {
                key: RemovedManifestKey::Provision
            }
        );
    }

    #[test]
    fn removed_key_messages_explain_the_replacement() {
        for key in [
            RemovedManifestKey::Provides,
            RemovedManifestKey::Implements,
            RemovedManifestKey::OrchestrateServices,
            RemovedManifestKey::Service,
        ] {
            let message = ManifestError::RemovedKey { key }.to_string();
            assert!(message.contains("built in"), "{message}");
            assert!(message.contains("entry"), "{message}");
            assert!(message.contains("removed"), "{message}");
        }
        let message = ManifestError::RemovedKey {
            key: RemovedManifestKey::Provision,
        }
        .to_string();
        assert!(message.contains("workspace"), "{message}");
        assert!(message.contains("[provision]"), "{message}");
    }

    #[test]
    fn each_load_reads_current_content_without_caching() {
        let files = MemoryFiles::default().with(MANIFEST, b"description = 'first'");
        assert_eq!(
            load(&files, &extension(), true)
                .unwrap()
                .description
                .as_deref(),
            Some("first")
        );
        let files = files.with(MANIFEST, b"description = 'second'");
        assert_eq!(
            load(&files, &extension(), true)
                .unwrap()
                .description
                .as_deref(),
            Some("second")
        );
    }
}
