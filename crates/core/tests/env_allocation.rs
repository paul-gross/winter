//! The allocation decision and the registry findings, as the crate root exports them.

use winter_workspace_core::{
    Allocation, EnvIndexError, RegistryFinding, ReservedSlot, allocate_index, findings,
};

/// With one alias and four slots, the alias is at 1, the buffer at 2, and the band is 3..=4.
const ENVS: u32 = 4;

fn aliases() -> Vec<String> {
    vec!["one".to_owned()]
}

fn entries(pairs: &[(&str, i64)]) -> Vec<(String, i64)> {
    pairs
        .iter()
        .map(|(name, index)| ((*name).to_owned(), *index))
        .collect()
}

#[test]
fn an_allocation_is_answered_and_a_full_band_is_refused() {
    let free = allocate_index("one", &aliases(), ENVS, &[]);
    let full = allocate_index("x", &aliases(), ENVS, &entries(&[("a", 3), ("b", 4)]));

    assert_eq!(free, Ok(Allocation::New { index: 1 }));
    assert_eq!(
        full,
        Err(EnvIndexError::BandFull {
            name: "x".to_owned(),
            band_size: 2,
            first: 3,
            last: 4,
        })
    );
}

#[test]
fn a_name_in_a_reserved_slot_is_found_and_refused() {
    let registry = entries(&[("x", 2)]);

    let found = findings(&aliases(), ENVS, &registry);
    let refused = allocate_index("x", &aliases(), ENVS, &registry);

    assert_eq!(
        found,
        [RegistryFinding::ReservedSlot {
            name: "x".to_owned(),
            index: 2,
            slot: ReservedSlot::Buffer,
        }]
    );
    assert_eq!(
        refused,
        Err(EnvIndexError::RecordedReserved {
            name: "x".to_owned(),
            index: 2,
            slot: ReservedSlot::Buffer,
        })
    );
}
