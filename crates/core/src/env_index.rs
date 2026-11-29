//! The index of an env name: the layout of the indexes of a workspace, the slot a name hashes to, the
//! lookup that answers a name without recording it, the decision of the index a name is allocated, and the
//! findings on a registry. Nothing here reads or writes the registry.
//!
//! With `N` aliases and `M` envs per workspace: `0` is the workspace scope, `1 ..= N` are the aliases by
//! position, `N + 1` is a buffer that is never assigned, and `N + 2 ..= M` is the hash band.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use sha1::{Digest, Sha1};

/// Where an answered index comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndexSource {
    /// The registry records it for the name.
    Registry,
    /// Nothing records it: it is the alias position or the hash slot of the name.
    Suggested,
}

/// The index of one env name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IndexAnswer {
    /// `i64`, the range of a TOML integer, so every value a state file can record is answered as recorded.
    pub index: i64,
    pub source: IndexSource,
    /// Whether the name is one of the aliases, whatever the source of the index.
    pub alias: bool,
}

/// The index of `name`: the one `registry` records, else the position of `name` among `aliases`, counted
/// from 1, else the hash slot of `name`. A name that `aliases` holds more than once has its last position.
///
/// A recorded index is answered unchanged and is not checked against the layout. The hash slot is answered
/// whether or not the registry records it for another name: nothing is probed and nothing is recorded.
///
/// Precondition, guaranteed by configuration validation: `envs_per_workspace >= aliases.len() + 2`.
pub(crate) fn lookup(
    name: &str,
    aliases: &[String],
    envs_per_workspace: u32,
    registry: &BTreeMap<String, i64>,
) -> IndexAnswer {
    let position = alias_position(name, aliases);
    let alias = position.is_some();
    if let Some(&index) = registry.get(name) {
        return IndexAnswer {
            index,
            source: IndexSource::Registry,
            alias,
        };
    }
    let index =
        position.unwrap_or_else(|| suggested(name, HashBand::new(aliases, envs_per_workspace)));
    IndexAnswer {
        index,
        source: IndexSource::Suggested,
        alias,
    }
}

/// What allocating an index for a name does to the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allocation {
    /// The registry already records this index for the name.
    Recorded { index: i64 },
    /// The name gets this index, which the registry is to record.
    New { index: i64 },
    /// An alias recorded at another index takes its position.
    Moved { from: i64, to: i64 },
}

/// A slot that no name but its alias may take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reserved {
    /// The position of an alias.
    Alias { alias: String },
    /// The slot between the aliases and the hash band.
    Buffer,
}

impl fmt::Display for Reserved {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Alias { alias } => write!(formatter, "the slot of alias {alias}"),
            Self::Buffer => formatter.write_str("the buffer slot"),
        }
    }
}

/// Why no index is allocated for a name.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum EnvIndexError {
    #[error(
        "cannot allocate an index for env {name}: all {band_size} slots of the hash band {first}..{last} are occupied"
    )]
    BandFull {
        name: String,
        band_size: u32,
        first: u32,
        last: u32,
    },
    #[error("env {name} is recorded at index {index}, which is {slot}: refusing to share it")]
    RecordedReserved {
        name: String,
        index: i64,
        slot: Reserved,
    },
    #[error("alias {name} takes index {index}, which the registry records for {holder}")]
    AliasSlotHeld {
        name: String,
        index: i64,
        holder: String,
    },
}

/// One entry, or one set of entries, of the registry that a command reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryFinding {
    /// An index of 0 or less, or beyond the last slot.
    OutOfRange { name: String, index: i64 },
    /// A name that is no alias, recorded at an alias position or at the buffer slot.
    ReservedSlot {
        name: String,
        index: i64,
        slot: Reserved,
    },
    /// An alias recorded off its position.
    AliasMoved {
        name: String,
        recorded: i64,
        position: i64,
    },
    /// Two or more names recorded at one index, in file order.
    Shared { index: i64, names: Vec<String> },
}

impl fmt::Display for RegistryFinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { name, index } => {
                write!(
                    formatter,
                    "env {name} is recorded at index {index}, which is out of range"
                )
            }
            Self::ReservedSlot { name, index, slot } => {
                write!(
                    formatter,
                    "env {name} is recorded at index {index}, which is {slot}"
                )
            }
            Self::AliasMoved {
                name,
                recorded,
                position,
            } => write!(
                formatter,
                "alias {name} is recorded at index {recorded}, off its position {position}"
            ),
            Self::Shared { index, names } => write!(
                formatter,
                "index {index} is recorded for more than one env: {}",
                names.join(", ")
            ),
        }
    }
}

/// The index `name` is allocated, decided from `registry`, whose entries are in file order and hold each name
/// once. Nothing is recorded.
///
/// An alias takes its position, counted from 1, unless the registry records that index for another name. Any
/// other recorded name keeps its index, unless that index is an alias position or the buffer slot; an index
/// outside the layout, or shared with another name, is kept and left to [`findings`]. A name that is not
/// recorded takes the first free slot of the hash band, probing from its own slot and wrapping at the end.
///
/// Precondition, guaranteed by configuration validation: `envs_per_workspace >= aliases.len() + 2`.
pub fn allocate(
    name: &str,
    aliases: &[String],
    envs_per_workspace: u32,
    registry: &[(String, i64)],
) -> Result<Allocation, EnvIndexError> {
    let recorded = registry
        .iter()
        .find(|(other, _)| other == name)
        .map(|&(_, index)| index);
    if let Some(position) = alias_position(name, aliases) {
        if let Some((holder, _)) = registry
            .iter()
            .find(|(other, index)| other != name && *index == position)
        {
            return Err(EnvIndexError::AliasSlotHeld {
                name: name.to_owned(),
                index: position,
                holder: holder.clone(),
            });
        }
        return Ok(match recorded {
            Some(index) if index == position => Allocation::Recorded { index },
            Some(from) => Allocation::Moved { from, to: position },
            None => Allocation::New { index: position },
        });
    }
    if let Some(index) = recorded {
        return match reserved_slot(index, aliases) {
            Some(slot) => Err(EnvIndexError::RecordedReserved {
                name: name.to_owned(),
                index,
                slot,
            }),
            None => Ok(Allocation::Recorded { index }),
        };
    }
    let band = HashBand::new(aliases, envs_per_workspace);
    probe(name, band, registry).map(|index| Allocation::New { index })
}

/// The first slot of `band` that `registry` records for no name, from the hash slot of `name` onwards.
fn probe(name: &str, band: HashBand, registry: &[(String, i64)]) -> Result<i64, EnvIndexError> {
    let taken: BTreeSet<i64> = registry.iter().map(|&(_, index)| index).collect();
    let start = suggested(name, band);
    let mut candidate = start;
    while taken.contains(&candidate) {
        candidate = band.slot(candidate - band.first + 1);
        if candidate == start {
            return Err(EnvIndexError::BandFull {
                name: name.to_owned(),
                band_size: saturating_u32(band.size),
                first: saturating_u32(band.first),
                last: saturating_u32(band.first + band.size - 1),
            });
        }
    }
    Ok(candidate)
}

/// What `registry`, whose entries are in file order, holds against the layout: the indexes out of range, then
/// the names in reserved slots, then the aliases off their position, then the shared indexes. Each kind is in
/// file order, a shared index at the place of its first name. One entry may be of several kinds.
pub fn findings(
    aliases: &[String],
    envs_per_workspace: u32,
    registry: &[(String, i64)],
) -> Vec<RegistryFinding> {
    let last = i64::from(envs_per_workspace);
    let out_of_range = registry
        .iter()
        .filter(|&&(_, index)| index == 0 || !within_layout(index, last))
        .map(|(name, index)| RegistryFinding::OutOfRange {
            name: name.clone(),
            index: *index,
        });
    let reserved = registry
        .iter()
        .filter(|(name, _)| alias_position(name, aliases).is_none())
        .filter_map(|(name, index)| {
            Some(RegistryFinding::ReservedSlot {
                name: name.clone(),
                index: *index,
                slot: reserved_slot(*index, aliases)?,
            })
        });
    let moved = registry.iter().filter_map(|(name, recorded)| {
        let position = alias_position(name, aliases)?;
        (*recorded != position).then(|| RegistryFinding::AliasMoved {
            name: name.clone(),
            recorded: *recorded,
            position,
        })
    });

    let mut names_at: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for (name, index) in registry {
        names_at.entry(*index).or_default().push(name.clone());
    }
    // An index is removed as it is reported, so its later names report it no second time.
    let shared = registry.iter().filter_map(|&(_, index)| {
        let names = names_at.remove(&index)?;
        (names.len() > 1).then_some(RegistryFinding::Shared { index, names })
    });

    out_of_range
        .chain(reserved)
        .chain(moved)
        .chain(shared)
        .collect()
}

/// The position of `name` among `aliases`, counted from 1; the last one of a name listed more than once.
fn alias_position(name: &str, aliases: &[String]) -> Option<i64> {
    aliases
        .iter()
        .rposition(|alias| alias == name)
        .map(|position| count(position) + 1)
}

/// The slot after the positions of `aliases`, which is never assigned.
pub(crate) fn buffer_slot(aliases: &[String]) -> i64 {
    count(aliases.len()).saturating_add(1)
}

/// Whether `index` is a slot of a layout of `envs_per_workspace`: the workspace's 0, an alias position, the
/// buffer slot, or a slot of the hash band.
pub(crate) fn within_layout(index: i64, envs_per_workspace: i64) -> bool {
    (0..=envs_per_workspace).contains(&index)
}

/// The reserved slot at `index`, if `index` is an alias position or the buffer slot.
fn reserved_slot(index: i64, aliases: &[String]) -> Option<Reserved> {
    if index == buffer_slot(aliases) {
        return Some(Reserved::Buffer);
    }
    let position = usize::try_from(index).ok()?.checked_sub(1)?;
    aliases.get(position).map(|alias| Reserved::Alias {
        alias: alias.clone(),
    })
}

/// The hash band of a layout, `N + 2 ..= M`.
#[derive(Clone, Copy)]
struct HashBand {
    first: i64,
    size: i64,
}

impl HashBand {
    fn new(aliases: &[String], envs_per_workspace: u32) -> Self {
        let first = buffer_slot(aliases).saturating_add(1);
        Self {
            first,
            size: i64::from(envs_per_workspace) - first + 1,
        }
    }

    /// The slot `offset` places past the first, wrapping at the end of the band.
    fn slot(self, offset: i64) -> i64 {
        self.first + offset % self.size
    }
}

/// The slot of `band` that `name` hashes to: the first two bytes of the SHA-1 of its UTF-8 bytes, as a
/// big-endian integer, counted from the first slot of the band and wrapped at its end.
fn suggested(name: &str, band: HashBand) -> i64 {
    let digest = Sha1::digest(name.as_bytes());
    let hash = u16::from_be_bytes([digest[0], digest[1]]);
    band.slot(i64::from(hash))
}

/// `value`, a slot or a count of slots, as a `u32`; one beyond `u32` is the largest `u32`. A band wider than
/// the 65536 values of the hash gives every name the slot a still wider band gives it, so the lookup takes
/// `envs_per_workspace` through this.
pub(crate) fn saturating_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn count(length: usize) -> i64 {
    i64::try_from(length).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_ENVS: u32 = 48;

    fn default_aliases() -> Vec<String> {
        [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn registry(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
        pairs
            .iter()
            .map(|(name, index)| ((*name).to_owned(), *index))
            .collect()
    }

    fn by_default(name: &str, registry: &BTreeMap<String, i64>) -> IndexAnswer {
        lookup(name, &default_aliases(), DEFAULT_ENVS, registry)
    }

    #[test]
    fn the_fixed_points_hold_under_the_default_aliases_and_slot_count() {
        let fixed = [
            ("alpha", 1),
            ("kappa", 10),
            ("my-feature", 27),
            ("lambda", 28),
            ("feature-x", 40),
            ("a", 42),
        ];

        for (name, index) in fixed {
            let answer = by_default(name, &BTreeMap::new());

            assert_eq!(answer.index, index, "{name}");
            assert_eq!(answer.source, IndexSource::Suggested, "{name}");
        }
    }

    #[test]
    fn a_recorded_name_returns_its_recorded_value_from_the_registry() {
        let answer = by_default("feature-x", &registry(&[("feature-x", 15)]));

        assert_eq!(
            answer,
            IndexAnswer {
                index: 15,
                source: IndexSource::Registry,
                alias: false,
            }
        );
    }

    #[test]
    fn a_recorded_value_outside_the_layout_is_returned_unchanged() {
        let recorded = registry(&[("below", -3), ("zero", 0), ("far", 5_000_000_000)]);

        for (name, index) in [("below", -3), ("zero", 0), ("far", 5_000_000_000)] {
            let answer = by_default(name, &recorded);

            assert_eq!(answer.index, index, "{name}");
            assert_eq!(answer.source, IndexSource::Registry, "{name}");
        }
    }

    #[test]
    fn an_alias_returns_its_position_as_suggested_with_alias_set() {
        let answer = by_default("gamma", &BTreeMap::new());

        assert_eq!(
            answer,
            IndexAnswer {
                index: 3,
                source: IndexSource::Suggested,
                alias: true,
            }
        );
    }

    #[test]
    fn an_alias_listed_more_than_once_returns_its_last_position() {
        let aliases = ["a".to_owned(), "b".to_owned(), "a".to_owned()];

        let repeated = lookup("a", &aliases, DEFAULT_ENVS, &BTreeMap::new());
        let single = lookup("b", &aliases, DEFAULT_ENVS, &BTreeMap::new());

        assert_eq!(
            repeated,
            IndexAnswer {
                index: 3,
                source: IndexSource::Suggested,
                alias: true,
            }
        );
        assert_eq!(single.index, 2);
    }

    #[test]
    fn a_recorded_alias_returns_the_recorded_value_and_is_still_an_alias() {
        let answer = by_default("gamma", &registry(&[("gamma", 31)]));

        assert_eq!(
            answer,
            IndexAnswer {
                index: 31,
                source: IndexSource::Registry,
                alias: true,
            }
        );
    }

    #[test]
    fn a_name_that_is_no_alias_has_alias_unset() {
        assert!(!by_default("feature-x", &BTreeMap::new()).alias);
    }

    #[test]
    fn a_hash_slot_recorded_for_another_name_is_still_the_answer() {
        let answer = by_default("feature-x", &registry(&[("other", 40)]));

        assert_eq!(
            answer,
            IndexAnswer {
                index: 40,
                source: IndexSource::Suggested,
                alias: false,
            }
        );
    }

    #[test]
    fn a_band_of_one_slot_gives_that_slot_to_every_name() {
        let aliases = ["one".to_owned(), "two".to_owned()];

        for name in ["feature-x", "a", ""] {
            assert_eq!(
                lookup(name, &aliases, 4, &BTreeMap::new()).index,
                4,
                "{name}"
            );
        }
    }

    #[test]
    fn the_hash_slot_follows_the_alias_count_and_the_slot_count() {
        let aliases = ["one".to_owned(), "two".to_owned()];

        // The first two bytes of the SHA-1 of `feature-x` are 0xcbc1, 52161; the band 4..=12 has 9 slots.
        let answer = lookup("feature-x", &aliases, 12, &BTreeMap::new());

        assert_eq!(answer.index, 4 + 52161 % 9);
    }

    #[test]
    fn a_band_wider_than_the_hash_range_gives_the_hash_itself_past_the_band_start() {
        let wide = lookup("feature-x", &default_aliases(), 70_000, &BTreeMap::new());
        let widest = lookup("feature-x", &default_aliases(), u32::MAX, &BTreeMap::new());

        assert_eq!(wide.index, 12 + 52161);
        assert_eq!(widest.index, 12 + 52161);
    }

    /// Three aliases and ten slots: `0`, aliases at 1..=3, the buffer at 4, the band 5..=10.
    const ENVS: u32 = 10;

    fn aliases() -> Vec<String> {
        ["one", "two", "three"].map(str::to_owned).to_vec()
    }

    fn entries(pairs: &[(&str, i64)]) -> Vec<(String, i64)> {
        pairs
            .iter()
            .map(|(name, index)| ((*name).to_owned(), *index))
            .collect()
    }

    fn allocated(name: &str, registry: &[(&str, i64)]) -> Result<Allocation, EnvIndexError> {
        allocate(name, &aliases(), ENVS, &entries(registry))
    }

    #[test]
    fn an_unrecorded_alias_is_new_at_its_position() {
        assert_eq!(allocated("two", &[]), Ok(Allocation::New { index: 2 }));
    }

    #[test]
    fn an_alias_recorded_at_its_position_is_recorded() {
        assert_eq!(
            allocated("two", &[("two", 2)]),
            Ok(Allocation::Recorded { index: 2 })
        );
    }

    #[test]
    fn an_alias_recorded_elsewhere_is_moved_to_its_position() {
        for from in [7, 1, 4, 0, -3, 99] {
            assert_eq!(
                allocated("two", &[("two", from)]),
                Ok(Allocation::Moved { from, to: 2 }),
                "{from}"
            );
        }
    }

    #[test]
    fn an_alias_whose_position_another_name_holds_is_refused_naming_the_first_in_file_order() {
        let held = Err(EnvIndexError::AliasSlotHeld {
            name: "two".to_owned(),
            index: 2,
            holder: "zed".to_owned(),
        });

        // Unrecorded, recorded elsewhere, and recorded beside the others at its own position.
        assert_eq!(allocated("two", &[("zed", 2), ("abe", 2)]), held);
        assert_eq!(allocated("two", &[("two", 7), ("zed", 2)]), held);
        assert_eq!(
            allocated("two", &[("two", 2), ("zed", 2), ("abe", 2)]),
            held
        );
    }

    #[test]
    fn an_alias_listed_twice_is_allocated_its_later_position() {
        let aliases = ["a".to_owned(), "b".to_owned(), "a".to_owned()];

        let allocation = allocate("a", &aliases, ENVS, &[]);

        assert_eq!(allocation, Ok(Allocation::New { index: 3 }));
    }

    #[test]
    fn a_name_recorded_at_an_alias_slot_is_refused_naming_that_alias() {
        for (index, alias) in [(1, "one"), (3, "three")] {
            assert_eq!(
                allocated("feature-x", &[("feature-x", index)]),
                Err(EnvIndexError::RecordedReserved {
                    name: "feature-x".to_owned(),
                    index,
                    slot: Reserved::Alias {
                        alias: alias.to_owned()
                    },
                }),
                "{index}"
            );
        }
    }

    #[test]
    fn a_name_recorded_at_the_buffer_slot_is_refused_naming_the_buffer() {
        assert_eq!(
            allocated("feature-x", &[("feature-x", 4)]),
            Err(EnvIndexError::RecordedReserved {
                name: "feature-x".to_owned(),
                index: 4,
                slot: Reserved::Buffer,
            })
        );
    }

    #[test]
    fn a_recorded_name_keeps_an_index_outside_the_reserved_slots() {
        for index in [0, -3, 5, 10, 11, 5_000_000_000] {
            assert_eq!(
                allocated("feature-x", &[("feature-x", index)]),
                Ok(Allocation::Recorded { index }),
                "{index}"
            );
        }
        assert_eq!(
            allocated("feature-x", &[("other", 7), ("feature-x", 7)]),
            Ok(Allocation::Recorded { index: 7 })
        );
    }

    #[test]
    fn a_new_name_takes_its_hash_slot_when_free() {
        // 52161, the hash of `feature-x`, over the 6 slots of the band 5..=10 is slot 8.
        assert_eq!(
            allocated("feature-x", &[("other", 7), ("more", 9)]),
            Ok(Allocation::New { index: 8 })
        );
    }

    #[test]
    fn a_new_name_probes_past_each_taken_slot_and_wraps_to_the_start_of_the_band() {
        assert_eq!(
            allocated("feature-x", &[("a", 8)]),
            Ok(Allocation::New { index: 9 })
        );
        assert_eq!(
            allocated("feature-x", &[("a", 8), ("b", 9), ("c", 10)]),
            Ok(Allocation::New { index: 5 })
        );
        assert_eq!(
            allocated("feature-x", &[("a", 8), ("b", 9), ("c", 10), ("d", 5)]),
            Ok(Allocation::New { index: 6 })
        );
    }

    #[test]
    fn a_new_name_in_a_full_band_is_refused_naming_its_size_and_bounds() {
        let full = [("a", 5), ("b", 6), ("c", 7), ("d", 8), ("e", 9), ("f", 10)];

        let refused = allocated("feature-x", &full);

        assert_eq!(
            refused,
            Err(EnvIndexError::BandFull {
                name: "feature-x".to_owned(),
                band_size: 6,
                first: 5,
                last: 10,
            })
        );
    }

    #[test]
    fn each_refusal_names_its_values() {
        let reserved = |slot| EnvIndexError::RecordedReserved {
            name: "x".to_owned(),
            index: 4,
            slot,
        };
        let messages = [
            (
                EnvIndexError::BandFull {
                    name: "x".to_owned(),
                    band_size: 6,
                    first: 5,
                    last: 10,
                },
                "cannot allocate an index for env x: all 6 slots of the hash band 5..10 are occupied",
            ),
            (
                reserved(Reserved::Buffer),
                "env x is recorded at index 4, which is the buffer slot: refusing to share it",
            ),
            (
                reserved(Reserved::Alias {
                    alias: "two".to_owned(),
                }),
                "env x is recorded at index 4, which is the slot of alias two: refusing to share it",
            ),
            (
                EnvIndexError::AliasSlotHeld {
                    name: "two".to_owned(),
                    index: 2,
                    holder: "x".to_owned(),
                },
                "alias two takes index 2, which the registry records for x",
            ),
        ];

        for (error, message) in messages {
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn findings_are_grouped_by_kind_each_in_file_order() {
        let registry = entries(&[
            ("late", 11),
            ("three", 7),
            ("squatter", 4),
            ("pair-b", 9),
            ("two", 0),
            ("intruder", 1),
            ("pair-a", 6),
            ("zero", 0),
            ("third", 9),
            ("other-a", 6),
            ("below", -3),
            ("third-a", 6),
        ]);

        let found = findings(&aliases(), ENVS, &registry);

        let name = str::to_owned;
        assert_eq!(
            found,
            [
                RegistryFinding::OutOfRange {
                    name: name("late"),
                    index: 11
                },
                RegistryFinding::OutOfRange {
                    name: name("two"),
                    index: 0
                },
                RegistryFinding::OutOfRange {
                    name: name("zero"),
                    index: 0
                },
                RegistryFinding::OutOfRange {
                    name: name("below"),
                    index: -3
                },
                RegistryFinding::ReservedSlot {
                    name: name("squatter"),
                    index: 4,
                    slot: Reserved::Buffer,
                },
                RegistryFinding::ReservedSlot {
                    name: name("intruder"),
                    index: 1,
                    slot: Reserved::Alias { alias: name("one") },
                },
                RegistryFinding::AliasMoved {
                    name: name("three"),
                    recorded: 7,
                    position: 3
                },
                RegistryFinding::AliasMoved {
                    name: name("two"),
                    recorded: 0,
                    position: 2
                },
                RegistryFinding::Shared {
                    index: 9,
                    names: vec![name("pair-b"), name("third")]
                },
                RegistryFinding::Shared {
                    index: 0,
                    names: vec![name("two"), name("zero")]
                },
                RegistryFinding::Shared {
                    index: 6,
                    names: vec![name("pair-a"), name("other-a"), name("third-a")]
                },
            ]
        );
    }

    #[test]
    fn each_finding_is_worded_with_every_one_of_its_fields() {
        let findings = [
            RegistryFinding::OutOfRange {
                name: "far".to_owned(),
                index: 99,
            },
            RegistryFinding::ReservedSlot {
                name: "mine".to_owned(),
                index: 11,
                slot: Reserved::Buffer,
            },
            RegistryFinding::AliasMoved {
                name: "beta".to_owned(),
                recorded: 30,
                position: 2,
            },
            RegistryFinding::Shared {
                index: 20,
                names: vec!["one".to_owned(), "two".to_owned()],
            },
        ];

        assert_eq!(
            findings.map(|finding| finding.to_string()),
            [
                "env far is recorded at index 99, which is out of range",
                "env mine is recorded at index 11, which is the buffer slot",
                "alias beta is recorded at index 30, off its position 2",
                "index 20 is recorded for more than one env: one, two",
            ]
        );
    }

    #[test]
    fn a_clean_registry_has_no_findings() {
        let registry = entries(&[("one", 1), ("three", 3), ("first", 5), ("last", 10)]);

        assert_eq!(findings(&aliases(), ENVS, &registry), []);
    }
}
