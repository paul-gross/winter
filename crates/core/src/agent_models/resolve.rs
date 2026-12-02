//! Attributed model and effort resolution for one agent and harness.

use super::canonical::CanonicalAgent;
use super::tiers::{ModelLayer, SourcedValue, TierTable};
use super::yaml::YamlValue;
use crate::config_model::{AgentOverride, DeclaredOverride, Vendor};
use crate::termination::ConfigFileName;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideModel {
    pub value: String,
    pub tier: Option<String>,
    pub source: ConfigFileName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelResolution {
    pub declared_tier: String,
    pub code_default: Option<String>,
    pub tier_override: Option<SourcedValue>,
    pub harness_block: Option<String>,
    pub agent_override: Option<OverrideModel>,
    pub effective: String,
    pub effective_layer: ModelLayer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortLayer {
    HarnessBlock,
    AgentOverride,
    Inherited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortResolution {
    pub harness_block: Option<String>,
    pub agent_override: Option<SourcedValue>,
    pub effective: Option<String>,
    pub effective_layer: EffortLayer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResolution {
    pub model: ModelResolution,
    pub effort: EffortResolution,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolutionError {
    #[error("agent {agent}: unknown tier {label:?}; known tiers: {}", .known.join(", "))]
    UnknownTier {
        agent: String,
        label: String,
        known: Vec<String>,
    },
    #[error("agent {agent}: tier {label:?} has no mapping for {vendor:?}")]
    NoMapping {
        agent: String,
        label: String,
        vendor: Vendor,
    },
    #[error("agent {agent}: override tier {label:?} has no mapping for {vendor:?}")]
    OverrideNoMapping {
        agent: String,
        label: String,
        vendor: Vendor,
    },
}

pub fn override_layer(
    overrides: &[DeclaredOverride],
    agent: &str,
    vendor: Vendor,
    tiers: &TierTable,
) -> Result<(Option<OverrideModel>, Option<SourcedValue>), ResolutionError> {
    let Some(entry) = overrides.iter().find(|entry| entry.agent == agent) else {
        return Ok((None, None));
    };
    match &entry.value {
        AgentOverride::Tier(label) => {
            let cell =
                tiers
                    .cell(label, vendor)
                    .ok_or_else(|| ResolutionError::OverrideNoMapping {
                        agent: agent.to_owned(),
                        label: label.clone(),
                        vendor,
                    })?;
            Ok((
                Some(OverrideModel {
                    value: cell.effective.clone(),
                    tier: Some(label.clone()),
                    source: entry.source,
                }),
                None,
            ))
        }
        AgentOverride::Vendors(vendors) => {
            let Some((_, profile)) = vendors.iter().find(|(v, _)| *v == vendor) else {
                return Ok((None, None));
            };
            Ok((
                profile.model.as_ref().map(|value| OverrideModel {
                    value: value.clone(),
                    tier: None,
                    source: entry.source,
                }),
                profile.effort.as_ref().map(|value| SourcedValue {
                    value: value.clone(),
                    source: entry.source,
                }),
            ))
        }
    }
}

pub fn resolve(
    agent: &CanonicalAgent,
    vendor: Vendor,
    tiers: &TierTable,
    overrides: &[DeclaredOverride],
) -> Result<AgentResolution, ResolutionError> {
    let (agent_model, agent_effort) = override_layer(overrides, &agent.name, vendor, tiers)?;
    let block = agent
        .blocks
        .iter()
        .find(|(v, _)| *v == vendor)
        .map(|(_, block)| block);
    let field = |key: &str| match block.and_then(|b| b.get(&YamlValue::String(key.to_owned()))) {
        Some(YamlValue::String(value)) => Some(value.clone()),
        _ => None,
    };
    let block_model = field("model");
    let cell = tiers.cell(&agent.model_tier, vendor);
    let (effective, effective_layer) = if let Some(model) = &agent_model {
        (model.value.clone(), ModelLayer::AgentOverride)
    } else if let Some(model) = &block_model {
        (model.clone(), ModelLayer::HarnessBlock)
    } else if !tiers.contains(&agent.model_tier) {
        return Err(ResolutionError::UnknownTier {
            agent: agent.name.clone(),
            label: agent.model_tier.clone(),
            known: tiers.labels().into_iter().map(str::to_owned).collect(),
        });
    } else if let Some(cell) = cell {
        (cell.effective.clone(), cell.effective_layer)
    } else {
        return Err(ResolutionError::NoMapping {
            agent: agent.name.clone(),
            label: agent.model_tier.clone(),
            vendor,
        });
    };
    let block_effort = field(match vendor {
        Vendor::Claude => "effort",
        Vendor::Codex => "model_reasoning_effort",
        Vendor::Opencode => "reasoningEffort",
    });
    let (effort, effort_layer) = if let Some(value) = &agent_effort {
        (Some(value.value.clone()), EffortLayer::AgentOverride)
    } else if let Some(value) = &block_effort {
        (Some(value.clone()), EffortLayer::HarnessBlock)
    } else {
        (None, EffortLayer::Inherited)
    };
    Ok(AgentResolution {
        model: ModelResolution {
            declared_tier: agent.model_tier.clone(),
            code_default: cell.and_then(|c| c.code_default.clone()),
            tier_override: cell.and_then(|c| c.tier_override.clone()),
            harness_block: block_model,
            agent_override: agent_model,
            effective,
            effective_layer,
        },
        effort: EffortResolution {
            harness_block: block_effort,
            agent_override: agent_effort,
            effective: effort,
            effective_layer: effort_layer,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_models::yaml::YamlMapping;
    use crate::config_model::{DeclaredTier, VendorModel};

    fn agent(tier: &str) -> CanonicalAgent {
        CanonicalAgent {
            name: "alpha".into(),
            description: String::new(),
            model_tier: tier.into(),
            tools: None,
            body: String::new(),
            blocks: vec![],
        }
    }
    fn block(a: &mut CanonicalAgent, vendor: Vendor, fields: &[(&str, YamlValue)]) {
        let mut map = YamlMapping::new();
        for (key, value) in fields {
            map.insert(YamlValue::String((*key).into()), value.clone());
        }
        a.blocks.push((vendor, map));
    }
    fn text(s: &str) -> YamlValue {
        YamlValue::String(s.into())
    }
    fn declared(label: &str, vendor: Vendor, value: &str) -> DeclaredTier {
        DeclaredTier {
            label: label.into(),
            cells: vec![(vendor, value.into())],
            source: ConfigFileName::Shared,
        }
    }
    fn profile(vendor: Vendor, model: Option<&str>, effort: Option<&str>) -> DeclaredOverride {
        DeclaredOverride {
            agent: "alpha".into(),
            source: ConfigFileName::Local,
            value: AgentOverride::Vendors(vec![(
                vendor,
                VendorModel {
                    model: model.map(str::to_owned),
                    effort: effort.map(str::to_owned),
                },
            )]),
        }
    }
    fn tier(label: &str) -> DeclaredOverride {
        DeclaredOverride {
            agent: "alpha".into(),
            source: ConfigFileName::Local,
            value: AgentOverride::Tier(label.into()),
        }
    }

    #[test]
    fn model_precedence_keeps_every_layer() {
        let mut a = agent("opus");
        block(&mut a, Vendor::Claude, &[("model", text("block"))]);
        let tiers = TierTable::build(&[declared("opus", Vendor::Claude, "remap")]);
        let result = resolve(
            &a,
            Vendor::Claude,
            &tiers,
            &[profile(Vendor::Claude, Some("profile"), None)],
        )
        .unwrap()
        .model;
        assert_eq!(result.effective, "profile");
        assert_eq!(result.effective_layer, ModelLayer::AgentOverride);
        assert_eq!(result.harness_block.as_deref(), Some("block"));
        assert_eq!(result.code_default.as_deref(), Some("opus"));
        assert_eq!(
            result.tier_override,
            Some(SourcedValue {
                value: "remap".into(),
                source: ConfigFileName::Shared
            })
        );
        let model = resolve(&a, Vendor::Claude, &tiers, &[]).unwrap().model;
        assert_eq!(model.effective, "block");
        assert_eq!(model.effective_layer, ModelLayer::HarnessBlock);
        a.blocks.clear();
        let model = resolve(&a, Vendor::Claude, &tiers, &[]).unwrap().model;
        assert_eq!(model.effective, "remap");
        assert_eq!(model.effective_layer, ModelLayer::TierOverride);
        let model = resolve(&a, Vendor::Claude, &TierTable::build(&[]), &[])
            .unwrap()
            .model;
        assert_eq!(model.effective, "opus");
        assert_eq!(model.effective_layer, ModelLayer::CodeDefault);
    }

    #[test]
    fn tier_override_and_vendor_ids_have_distinct_meanings() {
        let table = TierTable::build(&[]);
        let a = agent("opus");
        for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
            let result = resolve(&a, vendor, &table, &[tier("haiku")]).unwrap().model;
            assert_eq!(
                result.effective,
                table.cell("haiku", vendor).unwrap().effective
            );
            let source = result.agent_override.unwrap();
            assert_eq!(source.tier.as_deref(), Some("haiku"));
            assert_eq!(source.source, ConfigFileName::Local);
        }
        let o = profile(Vendor::Codex, Some("opus"), None);
        let result = resolve(&a, Vendor::Codex, &table, std::slice::from_ref(&o))
            .unwrap()
            .model;
        assert_eq!(result.effective, "opus");
        assert_eq!(result.agent_override.unwrap().tier, None);
        assert_eq!(
            resolve(&a, Vendor::Claude, &table, &[o])
                .unwrap()
                .model
                .effective_layer,
            ModelLayer::CodeDefault
        );
    }

    #[test]
    fn effort_and_model_overrides_are_independent() {
        let table = TierTable::build(&[]);
        let mut a = agent("opus");
        block(&mut a, Vendor::Claude, &[("effort", text("low"))]);
        let codex = resolve(
            &a,
            Vendor::Codex,
            &table,
            &[profile(Vendor::Codex, None, Some("high"))],
        )
        .unwrap();
        assert_eq!(codex.model.effective_layer, ModelLayer::CodeDefault);
        assert_eq!(codex.effort.effective.as_deref(), Some("high"));
        assert_eq!(codex.effort.effective_layer, EffortLayer::AgentOverride);
        let claude = resolve(
            &a,
            Vendor::Claude,
            &table,
            &[profile(Vendor::Claude, Some("id"), None)],
        )
        .unwrap();
        assert_eq!(claude.effort.effective.as_deref(), Some("low"));
        assert_eq!(claude.effort.effective_layer, EffortLayer::HarnessBlock);
        let effort = resolve(
            &a,
            Vendor::Claude,
            &table,
            &[profile(Vendor::Claude, None, Some("high"))],
        )
        .unwrap()
        .effort;
        assert_eq!(effort.effective.as_deref(), Some("high"));
        assert_eq!(effort.effective_layer, EffortLayer::AgentOverride);
        assert_eq!(effort.harness_block.as_deref(), Some("low"));
        assert_eq!(
            effort.agent_override,
            Some(SourcedValue {
                value: "high".into(),
                source: ConfigFileName::Local,
            })
        );
    }

    #[test]
    fn effort_reads_only_the_harness_key_and_only_strings() {
        let table = TierTable::build(&[]);
        for (vendor, key) in [
            (Vendor::Claude, "effort"),
            (Vendor::Codex, "model_reasoning_effort"),
            (Vendor::Opencode, "reasoningEffort"),
        ] {
            let mut a = agent("opus");
            block(&mut a, vendor, &[(key, text("high"))]);
            assert_eq!(
                resolve(&a, vendor, &table, &[])
                    .unwrap()
                    .effort
                    .effective
                    .as_deref(),
                Some("high")
            );
            let mut a = agent("opus");
            let wrong = if vendor == Vendor::Claude {
                "reasoningEffort"
            } else {
                "effort"
            };
            block(&mut a, vendor, &[(wrong, text("wrong"))]);
            let effort = resolve(&a, vendor, &table, &[]).unwrap().effort;
            assert_eq!(effort.effective, None);
            assert_eq!(effort.effective_layer, EffortLayer::Inherited);
        }
        let mut a = agent("opus");
        block(
            &mut a,
            Vendor::Claude,
            &[("effort", YamlValue::Int(3.into()))],
        );
        assert_eq!(
            resolve(&a, Vendor::Claude, &table, &[])
                .unwrap()
                .effort
                .effective_layer,
            EffortLayer::Inherited
        );
    }

    #[test]
    fn block_model_accepts_empty_but_ignores_non_string() {
        let table = TierTable::build(&[]);
        let mut a = agent("opus");
        block(&mut a, Vendor::Claude, &[("model", text(""))]);
        let model = resolve(&a, Vendor::Claude, &table, &[]).unwrap().model;
        assert_eq!(model.effective, "");
        assert_eq!(model.effective_layer, ModelLayer::HarnessBlock);
        a.blocks.clear();
        block(
            &mut a,
            Vendor::Claude,
            &[("model", YamlValue::Int(5.into()))],
        );
        assert_eq!(
            resolve(&a, Vendor::Claude, &table, &[])
                .unwrap()
                .model
                .effective_layer,
            ModelLayer::CodeDefault
        );
    }

    #[test]
    fn failures_are_per_cell_and_override_failure_wins() {
        let table = TierTable::build(&[declared("custom", Vendor::Claude, " ")]);
        let mut a = agent("mystery");
        for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
            let err = resolve(&a, vendor, &table, &[]).unwrap_err();
            assert!(
                matches!(&err, ResolutionError::UnknownTier { known, .. } if known == &["custom", "fable", "haiku", "opus", "sonnet"])
            );
            assert!(err.to_string().contains("alpha") && err.to_string().contains("mystery"));
        }
        block(&mut a, Vendor::Codex, &[("model", text("block"))]);
        assert_eq!(
            resolve(&a, Vendor::Codex, &table, &[])
                .unwrap()
                .model
                .effective,
            "block"
        );
        assert!(
            resolve(
                &a,
                Vendor::Claude,
                &table,
                &[profile(Vendor::Claude, Some("id"), None)]
            )
            .is_ok()
        );
        assert!(matches!(
            resolve(&a, Vendor::Codex, &table, &[tier("custom")]),
            Err(ResolutionError::OverrideNoMapping { .. })
        ));
        a.model_tier = "custom".into();
        assert_eq!(
            resolve(&a, Vendor::Claude, &table, &[])
                .unwrap()
                .model
                .effective,
            " "
        );
        a.blocks.clear();
        assert!(matches!(
            resolve(&a, Vendor::Codex, &table, &[]),
            Err(ResolutionError::NoMapping { .. })
        ));
    }

    #[test]
    fn absent_and_case_mismatched_overrides_do_not_apply() {
        let table = TierTable::build(&[]);
        let o = profile(Vendor::Codex, Some("id"), Some("high"));
        assert_eq!(
            override_layer(&[], "alpha", Vendor::Codex, &table).unwrap(),
            (None, None)
        );
        assert_eq!(
            override_layer(std::slice::from_ref(&o), "alpha", Vendor::Claude, &table).unwrap(),
            (None, None)
        );
        assert_eq!(
            override_layer(&[o], "Alpha", Vendor::Codex, &table).unwrap(),
            (None, None)
        );
    }
}
