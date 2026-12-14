//! The effective tier table: the built-in cells, the declared `[model_tiers]` laid over them, and the file each
//! declared model id came from.

use std::collections::BTreeMap;

use crate::config_model::{BUILT_IN_TIERS, DeclaredTier, Vendor};
use crate::termination::ConfigFileName;

/// A configured value and the file it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedValue {
    pub value: String,
    pub source: ConfigFileName,
}

/// The layers a model can come from, lowest to highest precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModelLayer {
    CodeDefault,
    TierOverride,
    HarnessBlock,
    AgentOverride,
}

/// One cell of the tier table: a label's model for one vendor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierCell {
    /// The built-in id; none for a custom label.
    pub code_default: Option<String>,
    /// The `[model_tiers]` id for this cell.
    pub tier_override: Option<SourcedValue>,
    /// `tier_override`'s value when set, else `code_default`'s.
    pub effective: String,
    /// `TierOverride` or `CodeDefault`.
    pub effective_layer: ModelLayer,
}

/// The cells by label and vendor. A pair with no cell is unmapped; none is synthesized for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierTable {
    cells: BTreeMap<String, BTreeMap<VendorKey, TierCell>>,
}

/// `Vendor` in a form that orders, so the table is deterministic.
type VendorKey = u8;

fn key(vendor: Vendor) -> VendorKey {
    match vendor {
        Vendor::Claude => 0,
        Vendor::Codex => 1,
        Vendor::Opencode => 2,
    }
}

const VENDORS: [Vendor; 3] = [Vendor::Claude, Vendor::Codex, Vendor::Opencode];

impl TierTable {
    /// The table of the built-in cells with `declared` laid over them. A declared label replaces, per vendor
    /// it names, the built-in id and keeps the built-in cells of the others.
    pub fn build(declared: &[DeclaredTier]) -> TierTable {
        let mut cells: BTreeMap<String, BTreeMap<VendorKey, TierCell>> = BTreeMap::new();
        for (label, ids) in BUILT_IN_TIERS {
            let row = cells.entry(label.to_owned()).or_default();
            for (vendor, id) in VENDORS.into_iter().zip(ids) {
                row.insert(
                    key(vendor),
                    TierCell {
                        code_default: Some(id.to_owned()),
                        tier_override: None,
                        effective: id.to_owned(),
                        effective_layer: ModelLayer::CodeDefault,
                    },
                );
            }
        }
        for tier in declared {
            let row = cells.entry(tier.label.clone()).or_default();
            for (vendor, id) in &tier.cells {
                let code_default = row
                    .get(&key(*vendor))
                    .and_then(|cell| cell.code_default.clone());
                row.insert(
                    key(*vendor),
                    TierCell {
                        code_default,
                        tier_override: Some(SourcedValue {
                            value: id.clone(),
                            source: tier.source,
                        }),
                        effective: id.clone(),
                        effective_layer: ModelLayer::TierOverride,
                    },
                );
            }
        }
        TierTable { cells }
    }

    /// Every label, sorted by code point.
    pub fn labels(&self) -> Vec<&str> {
        self.cells.keys().map(String::as_str).collect()
    }

    pub fn contains(&self, label: &str) -> bool {
        self.cells.contains_key(label)
    }

    pub fn cell(&self, label: &str, vendor: Vendor) -> Option<&TierCell> {
        self.cells.get(label)?.get(&key(vendor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(label: &str, cells: &[(Vendor, &str)], source: ConfigFileName) -> DeclaredTier {
        DeclaredTier {
            label: label.to_owned(),
            cells: cells.iter().map(|(v, id)| (*v, (*id).to_owned())).collect(),
            source,
        }
    }

    #[test]
    fn the_table_of_no_declared_tier_holds_the_twelve_built_in_cells() {
        let table = TierTable::build(&[]);
        let expected = [
            (
                "fable",
                ["fable", "gpt-6.3-astra", "anthropic/claude-fable-5-2"],
            ),
            ("opus", ["opus", "gpt-6.2-sol", "anthropic/claude-opus-5-5"]),
            (
                "sonnet",
                ["sonnet", "gpt-6.1-terra", "anthropic/claude-sonnet-5-5"],
            ),
            (
                "haiku",
                ["haiku", "gpt-6-luna", "anthropic/claude-haiku-5-5"],
            ),
        ];
        for (label, ids) in expected {
            for (vendor, id) in VENDORS.into_iter().zip(ids) {
                let cell = table.cell(label, vendor).expect("a cell");
                assert_eq!(cell.code_default.as_deref(), Some(id));
                assert_eq!(cell.tier_override, None);
                assert_eq!(cell.effective, id);
                assert_eq!(cell.effective_layer, ModelLayer::CodeDefault);
            }
        }
        assert_eq!(table.labels(), ["fable", "haiku", "opus", "sonnet"]);
    }

    #[test]
    fn a_declared_built_in_label_replaces_the_vendors_it_names_and_keeps_the_others() {
        let table = TierTable::build(&[declared(
            "haiku",
            &[(Vendor::Codex, "gpt-next")],
            ConfigFileName::Local,
        )]);

        let codex = table.cell("haiku", Vendor::Codex).expect("a cell");
        assert_eq!(codex.code_default.as_deref(), Some("gpt-6-luna"));
        assert_eq!(
            codex.tier_override,
            Some(SourcedValue {
                value: "gpt-next".to_owned(),
                source: ConfigFileName::Local
            })
        );
        assert_eq!(codex.effective, "gpt-next");
        assert_eq!(codex.effective_layer, ModelLayer::TierOverride);
        let claude = table.cell("haiku", Vendor::Claude).expect("a cell");
        assert_eq!(claude.effective, "haiku");
        assert_eq!(claude.effective_layer, ModelLayer::CodeDefault);
    }

    #[test]
    fn a_custom_label_has_only_the_cells_it_names() {
        let table = TierTable::build(&[declared(
            "deep",
            &[(Vendor::Claude, " ")],
            ConfigFileName::Shared,
        )]);

        assert!(table.contains("deep"));
        assert!(!table.contains("shallow"));
        let cell = table.cell("deep", Vendor::Claude).expect("a cell");
        assert_eq!(cell.code_default, None);
        assert_eq!(cell.effective, " ");
        assert_eq!(cell.effective_layer, ModelLayer::TierOverride);
        assert!(table.cell("deep", Vendor::Codex).is_none());
        assert!(table.cell("deep", Vendor::Opencode).is_none());
    }

    #[test]
    fn labels_are_sorted_by_code_point() {
        let table = TierTable::build(&[
            declared("Zeal", &[(Vendor::Claude, "z")], ConfigFileName::Shared),
            declared("alpha", &[(Vendor::Claude, "a")], ConfigFileName::Shared),
        ]);

        assert_eq!(
            table.labels(),
            ["Zeal", "alpha", "fable", "haiku", "opus", "sonnet"]
        );
    }

    #[test]
    fn layers_order_from_the_code_default_to_the_agent_override() {
        assert!(ModelLayer::CodeDefault < ModelLayer::TierOverride);
        assert!(ModelLayer::TierOverride < ModelLayer::HarnessBlock);
        assert!(ModelLayer::HarnessBlock < ModelLayer::AgentOverride);
    }
}
