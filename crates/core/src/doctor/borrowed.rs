//! The results the providers own, read as doctor results.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use crate::agent_models::canonical::{
    AgentsDirType, KnownAgent, SourceError, Uncaught, known_agents,
};
use crate::checks::{CheckStatus, ProbeResult};
use crate::config_model::{AdoptExtensions, Vendor, Workspace};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::extensions::ExtensionSet;
use crate::files::ReadFiles;
use crate::harness::drift::{AgentDrift, DriftError, agent_drift};
use crate::logging::Level;
use crate::services::dispatch::DispatchPorts;
use crate::services::{self, SourcedCheck};

const AGENTS: &str = "agents";
const COPIES_REMEDIATION: &str = "Run `winter ws init` to sync agent copies.";
const TIER_REMEDIATION: &str = "Fix the model tier in the agent's frontmatter or add the missing tier/vendor mapping in [model_tiers].";
const NAMES_REMEDIATION: &str =
    "Rename the agent in one of the conflicting extensions to avoid Claude name collision.";
const OVERRIDES_REMEDIATION: &str = "Remove or correct the [agent_model_overrides] entries in .winter/config.toml or config.local.toml that reference unknown agent names.";

/// A failure the walk of the known agents kept for an `agent source` row.
enum Kept {
    NotUtf8(DriftError),
    AgentsDir(AgentsDirType),
}

/// One result per check of `services::doctor_checks`, in the order it returns them: the source, name, status,
/// and remediation as given, and a message that is `None` read as `""`.
pub(super) fn providers(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
) -> Vec<ProbeResult> {
    services::doctor_checks(ports, diagnostics)
        .into_iter()
        .map(result)
        .collect()
}

/// The agent rows, in order: each harness's copies and tiers, the name uniqueness, the override targets, and
/// the sources the walk could not read. No row, and no walk, when `adopt_extensions` is `none`.
pub(super) fn agents(
    files: &dyn ReadFiles,
    workspace: &Workspace,
    set: &ExtensionSet,
    diagnostics: &mut Diagnostics<'_>,
) -> Vec<ProbeResult> {
    if workspace.config.adopt_extensions == AdoptExtensions::None {
        return Vec::new();
    }
    let kept = RefCell::new(Vec::new());
    let known = known_agents(
        files,
        &set.extensions.iter().collect::<Vec<_>>(),
        workspace.config.adopt_extensions,
        &mut |extension, path, cause| {
            if matches!(cause, SourceError::NotUtf8) {
                kept.borrow_mut()
                    .push(Kept::NotUtf8(DriftError::AgentNotUtf8 {
                        extension: extension.to_owned(),
                        path: path.to_owned(),
                    }));
                return;
            }
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            let message = format!(
                "agent copy inspector: {extension} — could not read or parse {file}: {cause}"
            );
            diagnostics::record(
                diagnostics.err,
                diagnostics.log,
                &Record {
                    level: Level::Warning,
                    origin: "doctor",
                    message: &message,
                    only_when_switched: false,
                },
            );
        },
        &mut |uncaught| {
            if let Uncaught::AgentsDir(cause) = uncaught {
                kept.borrow_mut().push(Kept::AgentsDir(cause.clone()));
            }
        },
    );
    let kept = kept.into_inner();
    let mut rows = Vec::new();
    for drift in agent_drift(files, workspace, set, &known) {
        rows.extend(drift_rows(&drift));
    }
    rows.push(uniqueness(&known));
    rows.extend(override_targets(workspace, &known));
    for kept in kept {
        let (extension, status, message) = match kept {
            Kept::NotUtf8(error) => {
                let DriftError::AgentNotUtf8 { extension, .. } = &error else {
                    continue;
                };
                (extension.clone(), CheckStatus::Warn, error.to_string())
            }
            Kept::AgentsDir(error) => (
                error.extension.clone(),
                CheckStatus::Fail,
                error.to_string(),
            ),
        };
        rows.push(agent_row(
            format!("agent source: {extension}"),
            status,
            message,
            None,
        ));
    }
    rows
}

fn agent_row(
    name: String,
    status: CheckStatus,
    message: String,
    remediation: Option<&str>,
) -> ProbeResult {
    ProbeResult {
        source: AGENTS.to_owned(),
        name,
        status,
        message,
        remediation: remediation.map(str::to_owned),
    }
}

/// The label of a harness in a row name.
fn harness(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "claude-code",
        Vendor::Codex => "codex",
        Vendor::Opencode => "opencode",
    }
}

fn drift_rows(drift: &AgentDrift) -> Vec<ProbeResult> {
    let label = harness(drift.vendor);
    let mut rows = Vec::new();
    rows.push(if drift.issues.is_empty() {
        agent_row(
            format!("agent copies: {label}"),
            CheckStatus::Pass,
            format!("{} agent(s) in sync", drift.expected),
            None,
        )
    } else {
        let message: Vec<_> = drift.issues.iter().map(ToString::to_string).collect();
        agent_row(
            format!("agent copies: {label}"),
            CheckStatus::Warn,
            message.join("; "),
            Some(COPIES_REMEDIATION),
        )
    });
    for (_, error) in &drift.failures {
        rows.push(agent_row(
            format!("agent tier: {label}"),
            CheckStatus::Warn,
            error.to_string(),
            Some(TIER_REMEDIATION),
        ));
    }
    rows
}

fn uniqueness(known: &[KnownAgent]) -> ProbeResult {
    let mut claims: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for agent in known {
        let name = agent.agent.name.as_str();
        claims.entry(name).or_default().insert(&agent.prefix);
        *counts.entry(name).or_default() += 1;
    }
    let collisions: Vec<String> = claims
        .iter()
        .filter(|(name, _)| counts[*name] > 1)
        .map(|(name, prefixes)| {
            let prefixes: Vec<_> = prefixes.iter().copied().collect();
            format!("name '{name}' claimed by: {}", prefixes.join(", "))
        })
        .collect();
    let name = "agent names: uniqueness".to_owned();
    if collisions.is_empty() {
        agent_row(
            name,
            CheckStatus::Pass,
            "all canonical agent names are unique across extensions".to_owned(),
            None,
        )
    } else {
        agent_row(
            name,
            CheckStatus::Warn,
            collisions.join("; "),
            Some(NAMES_REMEDIATION),
        )
    }
}

fn override_targets(workspace: &Workspace, known: &[KnownAgent]) -> Option<ProbeResult> {
    let overrides = &workspace.config.agent_model_overrides;
    if overrides.is_empty() {
        return None;
    }
    let names: BTreeSet<&str> = known.iter().map(|k| k.agent.name.as_str()).collect();
    let unknown: BTreeSet<&str> = overrides
        .iter()
        .map(|declared| declared.agent.as_str())
        .filter(|agent| !names.contains(agent))
        .collect();
    let name = "agent model overrides: targets".to_owned();
    Some(if unknown.is_empty() {
        agent_row(
            name,
            CheckStatus::Pass,
            format!("all {} override(s) target known agents", overrides.len()),
            None,
        )
    } else {
        let message: Vec<_> = unknown
            .iter()
            .map(|agent| format!("unknown agent '{agent}'"))
            .collect();
        agent_row(
            name,
            CheckStatus::Warn,
            message.join("; "),
            Some(OVERRIDES_REMEDIATION),
        )
    })
}

fn result(sourced: SourcedCheck) -> ProbeResult {
    ProbeResult {
        source: sourced.source.to_owned(),
        name: sourced.check.name.to_owned(),
        status: sourced.check.status,
        message: sourced.check.message.unwrap_or_default(),
        remediation: sourced.check.remediation,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{providers, result};
    use crate::checks::{CheckStatus, ProbeResult};
    use crate::config_load;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::services::dispatch::DispatchPorts;
    use crate::services::host::MemoryHost;
    use crate::services::provider::DoctorCheck;
    use crate::services::{SourcedCheck, builtin};

    /// A host with no program on it: every start fails.
    struct NoPrograms;
    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> std::io::Result<Finished> {
            Err(std::io::ErrorKind::NotFound.into())
        }
    }

    fn results(files: &MemoryFiles) -> Vec<ProbeResult> {
        let workspace = config_load::load(files, Path::new("/ws")).expect("a workspace");
        let all = builtin();
        let snapshot = ProcessEnv::from_vars([]);
        let host = MemoryHost::default();
        let interrupts = Interrupts::new();
        let ports = DispatchPorts {
            providers: &all,
            workspace: &workspace,
            snapshot: &snapshot,
            files,
            host: &host,
            programs: &NoPrograms,
            interrupts: &interrupts,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        providers(&ports, &mut diagnostics)
    }

    #[test]
    fn no_provider_configuration_gives_the_one_services_row_with_its_remediation() {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");

        let results = results(&files);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, "services");
        assert_eq!(results[0].name, "providers");
        assert_eq!(results[0].status, CheckStatus::Warn);
        assert_eq!(results[0].message, "no service provider is active");
        assert!(
            results[0]
                .remediation
                .as_deref()
                .is_some_and(|text| text.contains("/ws/.winter/config/service-tmux/config.toml"))
        );
    }

    #[test]
    fn a_malformed_provider_configuration_gives_its_failed_configuration_first() {
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"")
            .with("/ws/.winter/config/service-tmux/config.toml", b"not [valid");

        let results = results(&files);

        assert_eq!(results[0].source, "service-tmux");
        assert_eq!(results[0].name, "configuration");
        assert_eq!(results[0].status, CheckStatus::Fail);
        assert_eq!(
            results[0].remediation.as_deref(),
            Some("correct /ws/.winter/config/service-tmux/config.toml")
        );
    }

    #[test]
    fn a_check_with_no_message_has_an_empty_message_and_the_rest_as_given() {
        let sourced = SourcedCheck {
            source: "service-tmux",
            check: DoctorCheck {
                name: "version",
                status: CheckStatus::Pass,
                message: None,
                remediation: Some("fix".to_owned()),
            },
        };

        assert_eq!(
            result(sourced),
            ProbeResult {
                source: "service-tmux".to_owned(),
                name: "version".to_owned(),
                status: CheckStatus::Pass,
                message: String::new(),
                remediation: Some("fix".to_owned()),
            }
        );
    }

    mod agent_rows {
        use super::super::agents;
        use crate::checks::{CheckStatus, ProbeResult};
        use crate::config_load;
        use crate::diagnostics::Diagnostics;
        use crate::extensions;
        use crate::files::MemoryFiles;
        use crate::logging::Log;

        const TIERS: &str =
            "[model_tiers.custom]\nclaude = \"model\"\ncodex = \"model\"\nopencode = \"model\"\n";
        const CODEX_COPY: &str = "name = \"alpha\"\ndescription = \"agent\"\nmodel = \"model\"\n";

        fn source(name: &str) -> String {
            format!("---\nname: {name}\ndescription: agent\nmodel: custom\n---\n")
        }

        /// A workspace of the standalone extensions `names`, each of prefix its name.
        fn workspace(config: &str, names: &[&str]) -> MemoryFiles {
            let standalone: String = names
                .iter()
                .map(|name| format!("[[standalone_repository]]\nname = \"{name}\"\n"))
                .collect();
            let mut files = MemoryFiles::default().with(
                "/ws/.winter/config.toml",
                format!("adopt_extensions = \"all\"\n{TIERS}{standalone}{config}").as_bytes(),
            );
            for name in names {
                files = files.with(
                    &format!("/ws/{name}/winter-ext.toml"),
                    format!("prefix = \"{name}\"\n").as_bytes(),
                );
            }
            files
        }

        fn with_copies(files: MemoryFiles) -> MemoryFiles {
            files
                .with("/ws/kit/agents/alpha.md", source("alpha").as_bytes())
                .with(
                    "/ws/.claude/agents/kit-alpha.md",
                    b"---\nname: alpha\ndescription: agent\nmodel: model\n---\n",
                )
                .with("/ws/.codex/agents/kit-alpha.toml", CODEX_COPY.as_bytes())
                .with(
                    "/ws/.opencode/agent/kit-alpha.md",
                    b"---\ndescription: agent\nmodel: model\nmode: subagent\n---\n",
                )
        }

        fn run_agents(files: &MemoryFiles) -> (Vec<ProbeResult>, String) {
            let workspace = config_load::load(files, std::path::Path::new("/ws")).expect("loads");
            let set = extensions::resolve(files, &workspace);
            let mut err = Vec::new();
            let rows = agents(
                files,
                &workspace,
                &set,
                &mut Diagnostics {
                    err: &mut err,
                    log: Log::DEFAULT,
                },
            );
            (rows, String::from_utf8(err).unwrap())
        }

        fn names(rows: &[ProbeResult]) -> Vec<(&str, CheckStatus)> {
            rows.iter().map(|r| (r.name.as_str(), r.status)).collect()
        }

        fn row<'r>(rows: &'r [ProbeResult], name: &str) -> &'r ProbeResult {
            rows.iter().find(|r| r.name == name).expect(name)
        }

        #[test]
        fn a_copy_on_each_harness_passes_with_unique_names_and_no_override_row() {
            let (rows, _) = run_agents(&with_copies(workspace("", &["kit"])));

            assert_eq!(
                names(&rows),
                [
                    ("agent copies: claude-code", CheckStatus::Pass),
                    ("agent copies: codex", CheckStatus::Pass),
                    ("agent copies: opencode", CheckStatus::Pass),
                    ("agent names: uniqueness", CheckStatus::Pass),
                ]
            );
            assert!(rows.iter().all(|r| r.source == "agents"));
            assert_eq!(rows[0].message, "1 agent(s) in sync");
        }

        #[test]
        fn an_edited_copy_warns_with_the_copies_remediation() {
            let files = with_copies(workspace("", &["kit"]))
                .with("/ws/.codex/agents/kit-alpha.toml", b"edited");

            let (rows, _) = run_agents(&files);

            let codex = row(&rows, "agent copies: codex");
            assert_eq!(codex.status, CheckStatus::Warn);
            assert_eq!(
                codex.message,
                "stale copy: kit-alpha.toml (transform mismatch)"
            );
            assert_eq!(
                codex.remediation.as_deref(),
                Some("Run `winter ws init` to sync agent copies.")
            );
        }

        #[test]
        fn a_tier_with_no_mapping_warns_with_the_tier_remediation() {
            let files = with_copies(workspace("", &["kit"]));
            let files = files.with(
                "/ws/.winter/config.toml",
                b"adopt_extensions = \"all\"\n[[standalone_repository]]\nname = \"kit\"\n[model_tiers.custom]\nclaude = \"model\"\ncodex = \"model\"\n",
            );

            let (rows, _) = run_agents(&files);

            let tier = row(&rows, "agent tier: opencode");
            assert_eq!(tier.status, CheckStatus::Warn);
            assert!(tier.message.contains("custom"));
            assert!(
                tier.remediation
                    .as_deref()
                    .is_some_and(|text| text.starts_with("Fix the model tier"))
            );
        }

        #[test]
        fn a_repeated_name_warns_once_with_each_prefix_ascending() {
            let files = workspace("", &["zed", "kit", "aux"])
                .with("/ws/zed/agents/a.md", source("alpha").as_bytes())
                .with("/ws/zed/agents/b.md", source("alpha").as_bytes())
                .with("/ws/kit/agents/a.md", source("alpha").as_bytes())
                .with("/ws/aux/agents/a.md", source("alpha").as_bytes())
                .with("/ws/aux/agents/c.md", source("beta").as_bytes());

            let (rows, _) = run_agents(&files);

            let unique = row(&rows, "agent names: uniqueness");
            assert_eq!(unique.status, CheckStatus::Warn);
            assert_eq!(unique.message, "name 'alpha' claimed by: aux, kit, zed");

            let one = workspace("", &["zed"])
                .with("/ws/zed/agents/a.md", source("alpha").as_bytes())
                .with("/ws/zed/agents/b.md", source("alpha").as_bytes());
            let (rows, _) = run_agents(&one);
            assert_eq!(
                row(&rows, "agent names: uniqueness").message,
                "name 'alpha' claimed by: zed"
            );
        }

        #[test]
        fn overrides_naming_an_unknown_agent_warn_and_known_ones_pass() {
            let files = with_copies(workspace(
                "[agent_model_overrides]\nalpha = \"custom\"\nghost = \"custom\"\n",
                &["kit"],
            ));
            let (rows, _) = run_agents(&files);
            let targets = row(&rows, "agent model overrides: targets");
            assert_eq!(targets.status, CheckStatus::Warn);
            assert_eq!(targets.message, "unknown agent 'ghost'");
            assert!(targets.remediation.is_some());

            let files = with_copies(workspace(
                "[agent_model_overrides]\nalpha = \"custom\"\n",
                &["kit"],
            ));
            let (rows, _) = run_agents(&files);
            let targets = row(&rows, "agent model overrides: targets");
            assert_eq!(targets.status, CheckStatus::Pass);
            assert_eq!(targets.message, "all 1 override(s) target known agents");
        }

        #[test]
        fn unreadable_sources_come_last_in_walk_order_and_leave_other_rows_intact() {
            let mut files = workspace("", &["kit", "zed", "bad"])
                .with("/ws/kit/agents/alpha.md", source("alpha").as_bytes())
                .with("/ws/kit/agents/raw.md", &[0xff])
                .with(
                    "/ws/zed/winter-ext.toml",
                    b"prefix = \"zed\"\nagents_dir = 1\n",
                );
            files = files.with("/ws/bad/agents/raw.md", &[0xfe]);

            let (rows, _) = run_agents(&files);

            let tail: Vec<_> = rows
                .iter()
                .rev()
                .take(3)
                .map(|r| (r.name.as_str(), r.status))
                .collect();
            assert_eq!(
                tail.into_iter().rev().collect::<Vec<_>>(),
                [
                    ("agent source: kit", CheckStatus::Warn),
                    ("agent source: zed", CheckStatus::Fail),
                    ("agent source: bad", CheckStatus::Warn),
                ]
            );
            assert_eq!(
                row(&rows, "agent names: uniqueness").status,
                CheckStatus::Pass
            );
            assert!(row(&rows, "agent source: zed").remediation.is_none());
            assert!(
                row(&rows, "agent source: kit")
                    .message
                    .contains("not UTF-8")
            );
        }

        #[test]
        fn another_read_failure_writes_one_warning_and_gives_no_source_row() {
            let files = workspace("", &["kit"])
                .with("/ws/kit/agents/alpha.md", source("alpha").as_bytes())
                .failing(
                    "/ws/kit/agents/locked.md",
                    std::io::ErrorKind::PermissionDenied,
                );

            let (rows, err) = run_agents(&files);

            assert!(!rows.iter().any(|r| r.name.starts_with("agent source")));
            assert_eq!(err.lines().count(), 1);
            assert!(err.contains("kit"));
            assert!(err.contains("locked.md"));
        }

        #[test]
        fn a_manifest_whose_hooks_is_no_table_gives_no_row_naming_its_extension() {
            let files = workspace("", &["kit"])
                .with("/ws/kit/winter-ext.toml", b"prefix = \"kit\"\nhooks = 1\n");

            let (rows, err) = run_agents(&files);

            assert!(
                rows.iter()
                    .all(|r| !r.name.contains("kit") && !r.message.contains("kit"))
            );
            assert!(err.is_empty());
        }

        #[test]
        fn adopting_none_gives_no_row_and_no_walk() {
            let files = workspace("", &["kit"])
                .failing_dir("/ws/kit/agents", std::io::ErrorKind::PermissionDenied)
                .with(
                    "/ws/kit/winter-ext.toml",
                    b"prefix = \"kit\"\nagents_dir = 1\n",
                )
                .with(
                    "/ws/.winter/config.toml",
                    b"adopt_extensions = \"none\"\n[[standalone_repository]]\nname = \"kit\"\n",
                );

            let (rows, err) = run_agents(&files);

            assert!(rows.is_empty());
            assert!(err.is_empty());
        }
    }
}
