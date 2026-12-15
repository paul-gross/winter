//! The results the providers own, read as doctor results.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::agent_models::canonical::{
    AgentsDirType, KnownAgent, SourceError, Uncaught, known_agents,
};
use crate::checks::{CheckStatus, ProbeResult};
use crate::config_model::{AdoptExtensions, Vendor, Workspace};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::extensions::ExtensionSet;
use crate::files::ReadFiles;
use crate::harness::drift::{
    AgentDrift, DriftError, SkillDrift, SkillScope, agent_drift, skill_drift,
};
use crate::logging::Level;
use crate::services::dispatch::DispatchPorts;
use crate::services::{self, SourcedCheck};

const AGENTS: &str = "agents";
const COPIES_REMEDIATION: &str = "Run `winter-workspace setup` to sync agent copies.";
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

const WORKSPACE_REMEDIATION: &str =
    "Run `winter-workspace setup` to sync workspace skill projections.";
const EXTENSION_REMEDIATION: &str = "Run `winter-workspace setup` to sync skill projections.";

/// One result per `SkillDrift` of `skill_drift`, in the order returned, then one `warn` per `DriftError`.
/// Reads through `files` alone.
pub(super) fn skills(
    files: &dyn ReadFiles,
    workspace: &Workspace,
    set: &ExtensionSet,
) -> Vec<ProbeResult> {
    let (drifts, errors) = skill_drift(files, workspace, set);
    drifts
        .iter()
        .map(drift_result)
        .chain(
            errors
                .iter()
                .map(|error| error_result(error, &workspace.root)),
        )
        .collect()
}

fn vendor_label(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "claude-code",
        Vendor::Codex => "codex",
        Vendor::Opencode => "opencode",
    }
}

fn drift_result(drift: &SkillDrift) -> ProbeResult {
    let vendor = vendor_label(drift.vendor);
    let (name, in_sync, remediation) = match drift.scope {
        SkillScope::Workspace => (
            format!("workspace skill discoverability: {vendor}"),
            format!("{} workspace skill(s) in sync", drift.expected),
            WORKSPACE_REMEDIATION,
        ),
        SkillScope::Extensions => (
            format!("skill discoverability: {vendor}"),
            format!("{} skill(s) in sync", drift.expected),
            EXTENSION_REMEDIATION,
        ),
    };
    if drift.issues.is_empty() {
        return ProbeResult {
            source: "skills".to_owned(),
            name,
            status: CheckStatus::Pass,
            message: in_sync,
            remediation: None,
        };
    }
    let message = drift
        .issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    ProbeResult {
        source: "skills".to_owned(),
        name,
        status: CheckStatus::Warn,
        message,
        remediation: Some(remediation.to_owned()),
    }
}

fn error_result(error: &DriftError, root: &Path) -> ProbeResult {
    let relative = |path: &Path| {
        path.strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string()
    };
    let name = match error {
        DriftError::SkillsDirType { extension } => format!("skill source: {extension}"),
        DriftError::SkillNotUtf8 { path } | DriftError::SkillUnreadable { path } => {
            format!("skill source: {}", relative(path))
        }
        // `skill_drift` never answers it; the agent step owns this row.
        DriftError::AgentNotUtf8 { extension, .. } => format!("agent source: {extension}"),
    };
    ProbeResult {
        source: "skills".to_owned(),
        name,
        status: CheckStatus::Warn,
        message: error.to_string(),
        remediation: None,
    }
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

    use super::{DriftError, error_result, providers, result};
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
                Some("Run `winter-workspace setup` to sync agent copies.")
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

    use super::skills;
    use crate::extensions;

    fn skill_rows(files: &MemoryFiles) -> Vec<ProbeResult> {
        let workspace = config_load::load(files, Path::new("/ws")).expect("a workspace");
        let set = extensions::resolve(files, &workspace);
        skills(files, &workspace, &set)
    }

    fn names(rows: &[ProbeResult]) -> Vec<&str> {
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    const ALL_SIX: [&str; 6] = [
        "workspace skill discoverability: claude-code",
        "workspace skill discoverability: codex",
        "workspace skill discoverability: opencode",
        "skill discoverability: claude-code",
        "skill discoverability: codex",
        "skill discoverability: opencode",
    ];

    fn base() -> MemoryFiles {
        MemoryFiles::default().with("/ws/.winter/config.toml", b"")
    }

    /// A workspace skill `a` projected as `ws-a` on every harness.
    fn projected(files: MemoryFiles) -> MemoryFiles {
        files
            .with("/ws/skills/a/SKILL.md", b"---\nname: a\n---\nbody\n")
            .link("/ws/.claude/skills/ws-a", "../../skills/a")
            .link("/ws/.codex/skills/ws-a", "../../skills/a")
            .with(
                "/ws/.opencode/skill/ws-a/SKILL.md",
                b"---\nname: ws-a\n---\nbody\n",
            )
    }

    #[test]
    fn a_projected_workspace_skill_passes_on_every_harness_with_no_remediation() {
        // An extension that holds no skill still makes its prefix known, which keeps `ws-a` out of its scope.
        let files = projected(
            base()
                .with(
                    "/ws/.winter/config.toml",
                    b"[[standalone_repository]]\nname = \"tools\"\nurl = \"https://fixture.invalid/tools.git\"\n",
                )
                .with("/ws/tools/winter-ext.toml", b"prefix = \"kit\"\n"),
        );

        let rows = skill_rows(&files);

        assert_eq!(names(&rows), ALL_SIX);
        assert!(rows.iter().all(|r| r.source == "skills"
            && r.status == CheckStatus::Pass
            && r.remediation.is_none()));
        for row in &rows[..3] {
            assert_eq!(row.message, "1 workspace skill(s) in sync");
        }
        for row in &rows[3..] {
            assert_eq!(row.message, "0 skill(s) in sync");
        }
    }

    #[test]
    fn no_skill_anywhere_gives_six_passing_rows() {
        let rows = skill_rows(&base());

        assert_eq!(names(&rows), ALL_SIX);
        assert!(rows.iter().all(|r| r.status == CheckStatus::Pass));
        assert_eq!(rows[0].message, "0 workspace skill(s) in sync");
        assert_eq!(rows[5].message, "0 skill(s) in sync");
    }

    #[test]
    fn a_workspace_skill_with_no_claude_link_warns_with_the_workspace_remediation() {
        let files = base()
            .with("/ws/skills/a/SKILL.md", b"---\nname: a\n---\nbody\n")
            .link("/ws/.codex/skills/ws-a", "../../skills/a")
            .with(
                "/ws/.opencode/skill/ws-a/SKILL.md",
                b"---\nname: ws-a\n---\nbody\n",
            );

        let rows = skill_rows(&files);

        assert_eq!(rows[0].status, CheckStatus::Warn);
        assert_eq!(
            rows[0].message,
            "missing: ws-a (source exists, not projected)"
        );
        assert_eq!(
            rows[0].remediation.as_deref(),
            Some("Run `winter-workspace setup` to sync workspace skill projections.")
        );
        assert_eq!(rows[1].status, CheckStatus::Pass);
    }

    #[test]
    fn an_extension_skill_missing_on_codex_warns_with_the_extension_remediation() {
        let files = base()
            .with(
                "/ws/.winter/config.toml",
                b"[[standalone_repository]]\nname = \"tools\"\nurl = \"https://fixture.invalid/tools.git\"\n",
            )
            .with("/ws/tools/winter-ext.toml", b"prefix = \"kit\"\n")
            .with("/ws/tools/skills/b/SKILL.md", b"---\nname: b\n---\nbody\n")
            .link("/ws/.claude/skills/kit-b", "../../tools/skills/b")
            .with(
                "/ws/.opencode/skill/kit-b/SKILL.md",
                b"---\nname: kit-b\n---\nbody\n",
            );

        let rows = skill_rows(&files);

        assert_eq!(rows[3].status, CheckStatus::Pass);
        assert_eq!(rows[4].name, "skill discoverability: codex");
        assert_eq!(rows[4].status, CheckStatus::Warn);
        assert_eq!(
            rows[4].remediation.as_deref(),
            Some("Run `winter-workspace setup` to sync skill projections.")
        );
    }

    #[test]
    fn a_skills_dir_that_is_not_a_string_warns_naming_the_extension_after_the_drift_rows() {
        let files = base()
            .with(
                "/ws/.winter/config.toml",
                b"[[standalone_repository]]\nname = \"tools\"\nurl = \"https://fixture.invalid/tools.git\"\n",
            )
            .with("/ws/tools/winter-ext.toml", b"prefix = \"kit\"\nskills_dir = 1\n");

        let rows = skill_rows(&files);

        assert_eq!(rows.len(), 7);
        let last = &rows[6];
        assert_eq!(last.source, "skills");
        assert_eq!(last.name, "skill source: tools");
        assert_eq!(last.status, CheckStatus::Warn);
        assert_eq!(
            last.message,
            "skills_dir of extension tools is not a string"
        );
        assert!(last.remediation.is_none());
    }

    #[test]
    fn a_source_that_is_not_utf8_is_named_relative_to_the_root() {
        let files = projected(base()).with("/ws/skills/a/SKILL.md", &[0xff, 0xfe]);

        let rows = skill_rows(&files);

        assert_eq!(rows.len(), 7);
        assert_eq!(rows[6].name, "skill source: skills/a/SKILL.md");
        assert_eq!(rows[6].message, "/ws/skills/a/SKILL.md is not UTF-8");
        assert_eq!(rows[6].status, CheckStatus::Warn);
    }

    #[test]
    fn a_path_outside_the_root_is_named_whole() {
        let error = DriftError::SkillUnreadable {
            path: "/elsewhere/a/SKILL.md".into(),
        };

        let row = error_result(&error, Path::new("/ws"));

        assert_eq!(row.name, "skill source: /elsewhere/a/SKILL.md");
        assert_eq!(row.message, "cannot read /elsewhere/a/SKILL.md");
    }

    #[test]
    fn adopting_no_extension_gives_only_the_three_workspace_rows() {
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"adopt_extensions = \"none\"\n");

        let rows = skill_rows(&files);

        assert_eq!(names(&rows), &ALL_SIX[..3]);
    }

    #[test]
    fn an_agent_error_is_named_as_an_agent_source() {
        let error = DriftError::AgentNotUtf8 {
            extension: "kit".into(),
            path: "/ws/kit/agents/a.md".into(),
        };

        let row = error_result(&error, Path::new("/ws"));

        assert_eq!(row.name, "agent source: kit");
        assert_eq!(row.status, CheckStatus::Warn);
    }
}
