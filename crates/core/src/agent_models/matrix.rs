//! Read-only, freshly loaded inspection of tiers, overrides, and every known agent's native cells.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use super::canonical::{Uncaught, walk_agents};
use super::native::{AgentError, NativeAgent, native};
use super::resolve::{AgentResolution, ResolutionError, override_layer, resolve};
use super::tiers::{TierCell, TierTable};
use crate::config_load;
use crate::config_model::{AgentOverride, Vendor};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::extensions;
use crate::files::ReadFiles;
use crate::logging::Level;
use crate::termination::{ConfigError, ConfigFileName};

const VENDORS: [Vendor; 3] = [Vendor::Claude, Vendor::Codex, Vendor::Opencode];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierEntry {
    pub label: String,
    pub vendor: Vendor,
    pub cell: Option<TierCell>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideHarness {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub error: Option<ResolutionError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideEntry {
    pub agent: String,
    pub source: ConfigFileName,
    pub matches_installed: bool,
    pub tier: Option<String>,
    pub harnesses: [(Vendor, Option<OverrideHarness>); 3],
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentEntry {
    pub agent: String,
    pub extension: String,
    pub installed_name: String,
    pub vendor: Vendor,
    pub prefix: String,
    pub resolution: Result<AgentResolution, AgentError>,
    pub native: Option<NativeAgent>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Matrix {
    pub root: PathBuf,
    pub tiers: Vec<TierEntry>,
    pub agent_overrides: Vec<OverrideEntry>,
    pub agents: Vec<AgentEntry>,
}

/// Loads configuration afresh and walks adopted agents once. Failed cells remain in the result.
pub fn build(
    files: &dyn ReadFiles,
    start: &Path,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<Matrix, ConfigError> {
    inspect(files, start, diagnostics, Inspection::Strict)
}

pub(crate) fn build_for_dashboard(
    files: &dyn ReadFiles,
    start: &Path,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<Matrix, ConfigError> {
    inspect(files, start, diagnostics, Inspection::Dashboard)
}

enum Inspection {
    Strict,
    Dashboard,
}

fn inspect(
    files: &dyn ReadFiles,
    start: &Path,
    diagnostics: &mut Diagnostics<'_>,
    inspection: Inspection,
) -> Result<Matrix, ConfigError> {
    let workspace = config_load::load(files, start)?;
    let config = &workspace.config;
    let tiers = TierTable::build(&config.model_tiers);
    let set = extensions::resolve(files, &workspace);
    let known = {
        let diagnostics = RefCell::new(&mut *diagnostics);
        let mut report_legacy = |extension: &str| {
            warn(
                &mut diagnostics.borrow_mut(),
                &format!(
                    "extension {extension}: ignored legacy orchestrate_services for read-only dashboard agent inspection; ws init still rejects this manifest"
                ),
            );
        };
        walk_agents(
            files,
            &set.extensions.iter().collect::<Vec<_>>(),
            config.adopt_extensions,
            &mut |extension, path, cause| {
                warn(
                    &mut diagnostics.borrow_mut(),
                    &format!("extension {extension}: {}: {cause}", path.display()),
                );
            },
            &mut |cause| {
                let message = match cause {
                    Uncaught::HooksNotTable { extension } => {
                        format!("extension {extension}: hooks must be a table")
                    }
                    Uncaught::AgentsDir(cause) => cause.to_string(),
                };
                warn(&mut diagnostics.borrow_mut(), &message);
            },
            match inspection {
                Inspection::Strict => None,
                Inspection::Dashboard => Some(&mut report_legacy),
            },
        )
    };
    let mut agents = Vec::new();
    for vendor in VENDORS {
        for k in &known {
            let result = resolve(&k.agent, vendor, &tiers, &config.agent_model_overrides)
                .map_err(AgentError::from)
                .and_then(|resolution| {
                    // Inspection reports field failures, not projection's permission-loss notices.
                    native(&k.agent, vendor, &resolution)
                        .1
                        .map(|native| (resolution, native))
                });
            let (resolution, native) = match result {
                Ok((resolution, native)) => (Ok(resolution), Some(native)),
                Err(error) => (Err(error), None),
            };
            agents.push(AgentEntry {
                agent: k.agent.name.clone(),
                extension: k.extension.clone(),
                installed_name: format!("{}-{}", k.prefix, k.agent.name),
                vendor,
                prefix: k.prefix.clone(),
                resolution,
                native,
            });
        }
    }
    let mut agent_overrides = Vec::new();
    let mut overrides = config.agent_model_overrides.iter().collect::<Vec<_>>();
    overrides.sort_by(|a, b| a.agent.cmp(&b.agent));
    for entry in overrides {
        let harnesses = VENDORS.map(|vendor| {
            let cell =
                match override_layer(&config.agent_model_overrides, &entry.agent, vendor, &tiers) {
                    Ok((None, None)) => None,
                    Ok((model, effort)) => Some(OverrideHarness {
                        model: model.map(|m| m.value),
                        effort: effort.map(|e| e.value),
                        error: None,
                    }),
                    Err(error) => {
                        warn(diagnostics, &error.to_string());
                        Some(OverrideHarness {
                            model: None,
                            effort: None,
                            error: Some(error),
                        })
                    }
                };
            (vendor, cell)
        });
        agent_overrides.push(OverrideEntry {
            agent: entry.agent.clone(),
            source: entry.source,
            matches_installed: agents.iter().any(|a| a.agent == entry.agent),
            tier: match &entry.value {
                AgentOverride::Tier(label) => Some(label.clone()),
                AgentOverride::Vendors(_) => None,
            },
            harnesses,
        });
    }
    let tier_entries = tiers
        .labels()
        .into_iter()
        .flat_map(|label| {
            VENDORS.map(|vendor| TierEntry {
                label: label.to_owned(),
                vendor,
                cell: tiers.cell(label, vendor).cloned(),
            })
        })
        .collect();
    Ok(Matrix {
        root: workspace.root,
        tiers: tier_entries,
        agent_overrides,
        agents,
    })
}

/// Human-result notice, called only after stdout was successfully written.
pub(crate) fn report_unmatched(matrix: &Matrix, diagnostics: &mut Diagnostics<'_>) {
    let names: Vec<_> = matrix
        .agent_overrides
        .iter()
        .filter(|entry| !entry.matches_installed)
        .map(|entry| entry.agent.as_str())
        .collect();
    if !names.is_empty() {
        diagnostics::notice(
            diagnostics.err,
            &format!(
                "warning: overrides matching no installed agent: {}",
                names.join(", ")
            ),
        );
    }
}

fn warn(diagnostics: &mut Diagnostics<'_>, message: &str) {
    diagnostics::record(
        diagnostics.err,
        diagnostics.log,
        &Record {
            level: Level::Warning,
            origin: "agent_models",
            message,
            only_when_switched: false,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_models::tiers::ModelLayer;
    use crate::files::MemoryFiles;
    use crate::logging::Log;

    fn fixture(extra: &str) -> MemoryFiles {
        MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                format!("{extra}\n[[standalone_repository]]\nname = 'ext'\n").as_bytes(),
            )
            .with("/ws/ext/winter-ext.toml", b"prefix = 'p'")
            .with(
                "/ws/ext/agents/a.md",
                b"---\nname: alpha\ndescription: d\ntools: '*'\n---\nbody",
            )
    }

    fn inspect(files: &MemoryFiles) -> (Matrix, String) {
        let mut err = Vec::new();
        let matrix = build(
            files,
            Path::new("/ws/feature/project"),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
        )
        .unwrap();
        (matrix, String::from_utf8(err).unwrap())
    }

    #[test]
    fn fresh_config_preserves_provenance_and_native_fields_without_permission_notices() {
        let files = fixture("[model_tiers.sonnet]\nclaude = 'shared'");
        let (first, warnings) = inspect(&files);
        assert!(warnings.is_empty());
        assert_eq!(first.root, Path::new("/ws"));
        let first_model = &first.agents[0].resolution.as_ref().unwrap().model;
        assert_eq!(first_model.effective, "shared");
        assert_eq!(first_model.effective_layer, ModelLayer::TierOverride);
        assert_eq!(
            first_model.tier_override.as_ref().unwrap().source,
            ConfigFileName::Shared
        );
        let files = files.with("/ws/.winter/config.local.toml", b"[model_tiers.sonnet]\nclaude = 'local'\n[agent_model_overrides.alpha]\nclaude = {model = 'winner', effort = 'high'}");
        let (second, warnings) = inspect(&files);
        assert!(warnings.is_empty());
        let entry = &second.agents[0];
        assert_eq!(entry.installed_name, "p-alpha");
        assert_eq!(entry.prefix, "p");
        let resolved = entry.resolution.as_ref().unwrap();
        assert_eq!(resolved.model.effective, "winner");
        assert_eq!(
            resolved.model.tier_override.as_ref().unwrap().value,
            "local"
        );
        assert_eq!(
            resolved.model.agent_override.as_ref().unwrap().source,
            ConfigFileName::Local
        );
        assert_eq!(resolved.effort.effective.as_deref(), Some("high"));
        assert!(entry.native.is_some());
        assert!(second.agent_overrides[0].matches_installed);
        assert_eq!(second.agent_overrides[0].source, ConfigFileName::Local);
        assert!(second.agent_overrides[0].harnesses[1].1.is_none());
    }

    #[test]
    fn failures_are_independent_and_duplicates_keep_walk_order_per_vendor() {
        let files = fixture("")
            .with("/ws/ext/agents/a.md", b"---\nname: same\ndescription: first\ncodex: {bad: null}\n---\n")
            .with("/ws/ext/agents/b.md", b"---\nname: same\ndescription: second\nmodel: unknown\nclaude: {model: rescued}\n---\n")
            .with("/ws/ext/agents/c.md", b"---\nname: last\ndescription: third\n---\n");
        let (matrix, warnings) = inspect(&files);
        assert!(warnings.is_empty());
        assert_eq!(matrix.agents.len(), 9);
        for (vendor, entries) in VENDORS.into_iter().zip(matrix.agents.chunks(3)) {
            assert!(entries.iter().all(|e| e.vendor == vendor));
            assert_eq!(
                entries.iter().map(|e| e.agent.as_str()).collect::<Vec<_>>(),
                ["same", "same", "last"]
            );
        }
        assert!(matrix.agents[0].resolution.is_ok());
        assert!(matrix.agents[1].resolution.is_ok());
        assert!(matches!(
            matrix.agents[3].resolution,
            Err(AgentError::CodexValue { .. })
        ));
        assert!(matches!(
            matrix.agents[4].resolution,
            Err(AgentError::Resolution(_))
        ));
        assert!(matrix.agents[6].resolution.is_ok());
        assert!(matrix.agents[8].resolution.is_ok());
        for entry in &matrix.agents {
            assert_eq!(entry.native.is_some(), entry.resolution.is_ok());
        }
    }

    #[test]
    fn sorted_partial_tiers_and_overrides_keep_failed_and_effort_only_cells() {
        let files = fixture(
            "[model_tiers.Zed]\nclaude = 'custom'\n[agent_model_overrides]\nzulu = 'Zed'\nalpha = {codex = {effort = 'high'}}",
        );
        let (matrix, warnings) = inspect(&files);
        assert_eq!(matrix.tiers[0].label, "Zed");
        assert_eq!(matrix.tiers[0].cell.as_ref().unwrap().effective, "custom");
        assert!(matrix.tiers[1].cell.is_none());
        for chunk in matrix.tiers.chunks(3) {
            assert_eq!(chunk.iter().map(|e| e.vendor).collect::<Vec<_>>(), VENDORS);
        }
        assert!(matrix.tiers.windows(2).all(|p| p[0].label <= p[1].label));
        assert_eq!(
            matrix
                .agent_overrides
                .iter()
                .map(|e| e.agent.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "zulu"]
        );
        let alpha = &matrix.agent_overrides[0];
        assert!(alpha.matches_installed);
        assert!(alpha.harnesses[0].1.is_none());
        let effort = alpha.harnesses[1].1.as_ref().unwrap();
        assert_eq!(effort.model, None);
        assert_eq!(effort.effort.as_deref(), Some("high"));
        let zulu = &matrix.agent_overrides[1];
        assert!(!zulu.matches_installed);
        assert_eq!(zulu.tier.as_deref(), Some("Zed"));
        for (_, cell) in &zulu.harnesses[1..] {
            let cell = cell.as_ref().unwrap();
            assert!(cell.error.is_some());
            assert!(cell.model.is_none() && cell.effort.is_none());
        }
        assert_eq!(warnings.lines().count(), 2);
        assert!(
            warnings.contains("zulu")
                && warnings.contains("Codex")
                && warnings.contains("Opencode")
        );
    }

    #[test]
    fn walk_reports_file_and_extension_causes_once_and_continues() {
        let files = fixture("")
            .with("/ws/ext/agents/bad.md", b"not an agent")
            .with("/ws/.winter/config.local.toml", b"[[standalone_repository]]\nname = 'broken'\n[[standalone_repository]]\nname = 'hooks'\n")
            .with("/ws/broken/winter-ext.toml", b"agents_dir = 3")
            .with("/ws/hooks/winter-ext.toml", b"hooks = true");
        let (matrix, warnings) = inspect(&files);
        assert_eq!(matrix.agents.len(), 3);
        assert_eq!(warnings.lines().count(), 3);
        assert!(warnings.contains("ext") && warnings.contains("/ws/ext/agents/bad.md"));
        assert!(warnings.contains("broken") && warnings.contains("agents_dir"));
        assert!(warnings.contains("hooks") && warnings.contains("table"));
    }

    #[test]
    fn adoption_none_retains_tiers_and_unmatched_overrides_without_walking() {
        let files = fixture("adopt_extensions = 'none'\n[agent_model_overrides]\nalpha = 'sonnet'")
            .with("/ws/ext/agents/bad.md", b"invalid");
        let (matrix, warnings) = inspect(&files);
        assert!(matrix.agents.is_empty());
        assert_eq!(matrix.tiers.len(), 12);
        assert!(!matrix.agent_overrides[0].matches_installed);
        assert!(warnings.is_empty());
    }

    #[test]
    fn bad_configuration_is_a_top_level_error() {
        let files = fixture("").with("/ws/.winter/config.local.toml", b"[");
        assert!(
            build(
                &files,
                Path::new("/ws"),
                &mut Diagnostics {
                    err: &mut Vec::new(),
                    log: Log::DEFAULT,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn unmatched_notice_lists_only_unmatched_names_in_matrix_order() {
        let (matrix, _) = inspect(&fixture(
            "[agent_model_overrides]\nzulu = 'sonnet'\nalpha = 'sonnet'\nbeta = 'sonnet'",
        ));
        let mut err = Vec::new();
        report_unmatched(
            &matrix,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
        );
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "warning: overrides matching no installed agent: beta, zulu\n"
        );
        let (matrix, _) = inspect(&fixture(""));
        let mut err = Vec::new();
        report_unmatched(
            &matrix,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
        );
        assert!(err.is_empty());
    }
}
