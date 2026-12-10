//! The provision check: every fault of the workspace's `[provision]` table, where `provision::parse_handlers`
//! stops at the first.
//!
//! No extension manifest is read, so every row is the workspace's own.

use std::collections::BTreeSet;

use toml::Value;

use crate::checks::{CheckStatus, ProbeResult};
use crate::config_model::{ProjectRepository, RawTable, config_value, value_type};
use crate::provision::{CHAIN, ENTRY_KEYS, HandlerScope, SCOPES, commands};
use crate::termination::{CommandFault, CommandField, ProvisionEntryError};

/// What the table holds: how many entries it declares, and every fault of it, in the order they are found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Lenient {
    /// The elements of every sub-target array, faulty or not.
    pub entries: usize,
    pub faults: Vec<ProvisionEntryError>,
}

/// Walks `table` in document order and collects every fault of it. `projects` are the declared project
/// repositories; a `project` of an entry is the explicit `name` of one of them.
///
/// No fault stops its entry. Per entry, in order: unknown keys; `scope` absent, then invalid; `apply`, then each
/// present `destroy`, `reset`, and `clean`; `required_services` under `dependency`; `project`; `name`.
/// A name is taken as seen in its scope whatever other faults its entry has. `RequiredServicesType` is never
/// produced: a `required_services` of another type than an array of strings is no fault of a check that
/// reads no service.
pub(super) fn lenient(table: &RawTable, projects: &[ProjectRepository]) -> Lenient {
    let declared: BTreeSet<&str> = projects
        .iter()
        .filter(|project| project.explicit_name)
        .map(|project| project.common.name.as_str())
        .collect();
    let mut out = Lenient {
        entries: 0,
        faults: Vec::new(),
    };
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for (key, value) in &table.0 {
        if !CHAIN.iter().any(|stage| stage.to_string() == *key) {
            out.faults
                .push(ProvisionEntryError::UnknownSubtarget { key: key.clone() });
            continue;
        }
        let Value::Array(elements) = value else {
            out.faults.push(ProvisionEntryError::NotTableList {
                key: key.clone(),
                found: value_type(value),
            });
            continue;
        };
        for (index, element) in elements.iter().enumerate() {
            out.entries += 1;
            let Value::Table(entry) = element else {
                out.faults.push(ProvisionEntryError::NotTable {
                    key: key.clone(),
                    index,
                    found: value_type(element),
                });
                continue;
            };
            entry_faults(key, index, entry, &declared, &mut seen, &mut out.faults);
        }
    }
    out
}

fn entry_faults(
    key: &str,
    index: usize,
    entry: &toml::Table,
    declared: &BTreeSet<&str>,
    seen: &mut BTreeSet<(String, String)>,
    faults: &mut Vec<ProvisionEntryError>,
) {
    let key_owned = || key.to_owned();

    let mut unknown: Vec<String> = entry
        .keys()
        .filter(|field| !ENTRY_KEYS.contains(&field.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        faults.push(ProvisionEntryError::UnknownKeys {
            key: key_owned(),
            index,
            keys: unknown,
        });
    }

    let scope = match entry.get("scope") {
        None => {
            faults.push(ProvisionEntryError::MissingScope {
                key: key_owned(),
                index,
            });
            None
        }
        Some(value) => {
            let found = SCOPES
                .into_iter()
                .find(|candidate| value.as_str() == Some(candidate.to_string().as_str()));
            if found.is_none() {
                faults.push(ProvisionEntryError::InvalidScope {
                    key: key_owned(),
                    index,
                    value: config_value(value),
                });
            }
            found
        }
    };

    for field in [
        CommandField::Apply,
        CommandField::Destroy,
        CommandField::Reset,
        CommandField::Clean,
    ] {
        let fault = match entry.get(&field.to_string()) {
            None if field == CommandField::Apply => Some(CommandFault::Missing),
            None => None,
            Some(value) => commands(value).err(),
        };
        if let Some(fault) = fault {
            faults.push(ProvisionEntryError::Command {
                key: key_owned(),
                index,
                field,
                fault,
            });
        }
    }

    if key == "dependency" && entry.contains_key("required_services") {
        faults.push(ProvisionEntryError::RequiredServicesNotAllowed {
            key: key_owned(),
            index,
        });
    }

    if let Some(value) = entry.get("project") {
        if let Some(scope) = scope
            && scope != HandlerScope::Environment
        {
            faults.push(ProvisionEntryError::ProjectNotAllowed {
                key: key_owned(),
                index,
                scope: scope.to_string(),
            });
        }
        match value.as_str().filter(|project| !project.is_empty()) {
            None => faults.push(ProvisionEntryError::ProjectType {
                key: key_owned(),
                index,
            }),
            Some(project) if !declared.contains(project) => {
                faults.push(ProvisionEntryError::ProjectUnknown {
                    key: key_owned(),
                    index,
                    project: project.to_owned(),
                    declared: declared.iter().map(|&name| name.to_owned()).collect(),
                });
            }
            Some(_) => {}
        }
    }

    if let Some(value) = entry.get("name") {
        match value.as_str().filter(|name| !name.is_empty()) {
            None => faults.push(ProvisionEntryError::NameType {
                key: key_owned(),
                index,
            }),
            Some(name) => {
                if let Some(scope) = scope
                    && !seen.insert((scope.to_string(), name.to_owned()))
                {
                    faults.push(ProvisionEntryError::NameDuplicate {
                        key: key_owned(),
                        index,
                        name: name.to_owned(),
                        scope: scope.to_string(),
                    });
                }
            }
        }
    }
}

/// The rows of the `[provision]` table: none for an empty table, one `fail` per fault in order, and otherwise
/// one `pass` counting the entries. No row has a remediation.
pub(super) fn provision(table: &RawTable, projects: &[ProjectRepository]) -> Vec<ProbeResult> {
    if table.0.is_empty() {
        return Vec::new();
    }
    let found = lenient(table, projects);
    let row = |status, message: String| ProbeResult {
        source: "provision".to_owned(),
        name: "provision manifest: project".to_owned(),
        status,
        message,
        remediation: None,
    };
    if found.faults.is_empty() {
        return vec![row(
            CheckStatus::Pass,
            format!("{} provision handler(s) valid", found.entries),
        )];
    }
    found
        .faults
        .iter()
        .map(|fault| row(CheckStatus::Fail, fault.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{lenient, provision};
    use crate::checks::CheckStatus;
    use crate::config_load;
    use crate::config_model::{ProjectRepository, RawTable};
    use crate::files::MemoryFiles;
    use crate::provision::parse_handlers;
    use crate::termination::{CommandFault, CommandField, ProvisionEntryError as E, ValueType};

    fn load(config: &str) -> (RawTable, Vec<ProjectRepository>) {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", config.as_bytes());
        let workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
        (
            workspace.config.provision,
            workspace.config.project_repositories,
        )
    }

    fn faults(config: &str) -> Vec<E> {
        let (table, projects) = load(config);
        lenient(&table, &projects).faults
    }

    const PROJECTS: &str = "[[project_repository]]\nname = \"web\"\nurl = \"https://x.invalid/web.git\"\n\
        [[project_repository]]\nname = \"api\"\nurl = \"https://x.invalid/api.git\"\n";

    fn key(k: &str) -> String {
        k.to_owned()
    }

    #[test]
    fn an_unknown_sub_target_and_a_value_that_is_not_an_array() {
        let found = faults("[provision]\nseeds = []\ndata = \"x\"\n");
        assert_eq!(found.len(), 2);
        assert!(matches!(&found[0], E::UnknownSubtarget { key } if key == "seeds"));
        assert!(matches!(&found[1], E::NotTableList { key, .. } if key == "data"));
    }

    #[test]
    fn an_element_that_is_not_a_table_is_counted_and_faulted() {
        let (table, projects) = load("[provision]\ndata = [1]\n");
        let found = lenient(&table, &projects);
        assert_eq!(found.entries, 1);
        assert!(matches!(&found.faults[..], [E::NotTable { index: 0, .. }]));
    }

    #[test]
    fn unknown_keys_are_sorted() {
        let found = faults(
            "[provision]\ndata = [{ scope = \"workspace\", apply = \"a\", zed = 1, alp = 2 }]\n",
        );
        assert_eq!(
            found,
            [E::UnknownKeys {
                key: key("data"),
                index: 0,
                keys: vec![key("alp"), key("zed")]
            }]
        );
    }

    #[test]
    fn a_missing_apply_and_each_present_command_fault() {
        let found = faults(
            "[provision]\ndata = [{ scope = \"workspace\", destroy = \"\", reset = [], clean = [true] }]\n",
        );
        let command = |field, fault| E::Command {
            key: key("data"),
            index: 0,
            field,
            fault,
        };
        assert_eq!(
            found.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                command(CommandField::Apply, CommandFault::Missing),
                command(CommandField::Destroy, CommandFault::EmptyString),
                command(CommandField::Reset, CommandFault::EmptyList),
                command(
                    CommandField::Clean,
                    CommandFault::ItemNotString {
                        item: 0,
                        found: ValueType::Boolean
                    }
                ),
            ]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn an_unknown_key_a_missing_scope_and_a_bad_apply_are_all_reported_where_parse_handlers_stops_at_one()
     {
        let config = "[provision]\ndata = [{ extra = 1, apply = [1] }]\n";
        let found = faults(config);
        assert!(matches!(found[0], E::UnknownKeys { .. }));
        assert!(matches!(found[1], E::MissingScope { .. }));
        assert!(matches!(
            found[2],
            E::Command {
                field: CommandField::Apply,
                fault: CommandFault::ItemNotString { .. },
                ..
            }
        ));
        assert_eq!(found.len(), 3);
        let (table, projects) = load(config);
        assert!(matches!(
            parse_handlers(&table, &projects),
            Err(E::UnknownKeys { .. })
        ));
    }

    #[test]
    fn an_array_scope_is_invalid_and_the_other_rows_still_run() {
        let found = faults(
            "[provision]\ndata = [{ scope = [\"workspace\"], apply = \"a\", name = \"\" }]\n",
        );
        assert!(matches!(&found[0], E::InvalidScope { value, .. }
            if value.to_string().contains("array")));
        assert!(matches!(found[1], E::NameType { .. }));
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn a_name_is_a_duplicate_across_sub_targets_of_one_scope_also_after_another_fault() {
        let found = faults(
            "[provision]\ndependency = [{ scope = \"workspace\", name = \"db\" }]\n\
             resource = [{ scope = \"workspace\", apply = \"a\", name = \"db\" }]\n",
        );
        assert!(matches!(found[0], E::Command { .. }));
        assert_eq!(
            found[1],
            E::NameDuplicate {
                key: key("resource"),
                index: 0,
                name: key("db"),
                scope: key("workspace")
            }
        );
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn the_same_name_in_another_scope_is_no_duplicate() {
        let found = faults(
            "[provision]\ndependency = [{ scope = \"workspace\", apply = \"a\", name = \"db\" }]\n\
             resource = [{ scope = \"feature-worktree\", apply = \"a\", name = \"db\" }]\n",
        );
        assert!(found.is_empty());
    }

    #[test]
    fn required_services_is_not_allowed_under_dependency_whatever_its_type_and_never_faults_elsewhere()
     {
        let found = faults(
            "[provision]\ndependency = [{ scope = \"workspace\", apply = \"a\", required_services = 3 }]\n\
             resource = [{ scope = \"workspace\", apply = \"a\", required_services = 3 }]\n",
        );
        assert_eq!(
            found,
            [E::RequiredServicesNotAllowed {
                key: key("dependency"),
                index: 0
            }]
        );
    }

    #[test]
    fn project_is_refused_under_another_scope_and_when_it_names_no_declared_project() {
        let found = faults(&format!(
            "{PROJECTS}[provision]\ndata = [\
             {{ scope = \"workspace\", apply = \"a\", project = \"web\" }},\
             {{ scope = \"feature-environment\", apply = \"a\", project = \"docs\" }},\
             {{ scope = \"feature-environment\", apply = \"a\", project = 1 }},\
             {{ scope = \"feature-environment\", apply = \"a\", project = \"api\" }},\
             {{ scope = \"workspace\", apply = \"a\", project = \"ghost\" }}]\n"
        ));
        assert_eq!(
            found,
            [
                E::ProjectNotAllowed {
                    key: key("data"),
                    index: 0,
                    scope: key("workspace")
                },
                E::ProjectUnknown {
                    key: key("data"),
                    index: 1,
                    project: key("docs"),
                    declared: vec![key("api"), key("web")]
                },
                E::ProjectType {
                    key: key("data"),
                    index: 2
                },
                E::ProjectNotAllowed {
                    key: key("data"),
                    index: 4,
                    scope: key("workspace")
                },
                E::ProjectUnknown {
                    key: key("data"),
                    index: 4,
                    project: key("ghost"),
                    declared: vec![key("api"), key("web")]
                },
            ]
        );
    }

    #[test]
    fn an_empty_table_gives_no_row() {
        let (table, projects) = load("[provision]\n");
        assert!(provision(&table, &projects).is_empty());
        let (table, projects) = load("");
        assert!(provision(&table, &projects).is_empty());
    }

    #[test]
    fn empty_sub_targets_and_valid_entries_give_one_pass_with_the_count() {
        let (table, projects) = load("[provision]\ndependency = []\n");
        let rows = provision(&table, &projects);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, CheckStatus::Pass);
        assert_eq!(rows[0].message, "0 provision handler(s) valid");

        let (table, projects) = load(
            "[provision]\ndependency = [{ scope = \"workspace\", apply = \"a\" }]\n\
             data = [{ scope = \"workspace\", apply = [\"b\"] }]\n",
        );
        let rows = provision(&table, &projects);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message, "2 provision handler(s) valid");
        assert_eq!(rows[0].name, "provision manifest: project");
    }

    #[test]
    fn each_fault_is_a_fail_row_in_order_with_its_text_and_no_remediation() {
        let (table, projects) = load(
            "[provision]\nseeds = []\ndata = \"x\"\nresource = [{ scope = \"workspace\", apply = \"a\", zz = 1 }]\n",
        );
        let found = lenient(&table, &projects).faults;
        let rows = provision(&table, &projects);
        assert_eq!(rows.len(), 3);
        for (row, fault) in rows.iter().zip(&found) {
            assert_eq!(row.status, CheckStatus::Fail);
            assert_eq!(row.message, fault.to_string());
            assert_eq!(row.remediation, None);
            assert_eq!(row.name, "provision manifest: project");
        }
    }
}
