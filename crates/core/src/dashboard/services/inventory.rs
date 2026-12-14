//! Service identity and the rules for targeting an observed service.
//!
//! The address survives a restart; the instance is the observation that must
//! still match when a worker starts acting on a selection.

use std::path::PathBuf;

use super::{Backend, Row, Snapshot, State};
use crate::pattern_match::is_glob;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Address {
    pub scope: String,
    pub backend: Backend,
    pub name: String,
}

impl Address {
    pub fn of(row: &Row) -> Self {
        Self {
            scope: row.scope.clone(),
            backend: row.backend,
            name: row.status.name.clone(),
        }
    }

    pub fn matches(&self, row: &Row) -> bool {
        self.scope == row.scope && self.backend == row.backend && self.name == row.status.name
    }

    pub fn pattern(&self) -> String {
        format!("{}/{}", self.scope, self.name)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Instance {
    pub handle: Option<String>,
    since: Option<String>,
    session: Option<String>,
    state: State,
}

impl From<&Row> for Instance {
    fn from(row: &Row) -> Self {
        Self {
            handle: row.status.handle.clone(),
            since: row.status.since.clone(),
            session: row.session.clone(),
            state: row.status.state,
        }
    }
}

#[derive(Clone)]
pub(super) struct Selection {
    pub root: PathBuf,
    pub address: Address,
    pub instance: Instance,
}

impl Selection {
    pub fn new(data: &Snapshot, row: &Row) -> Self {
        Self {
            root: data.root.clone(),
            address: Address::of(row),
            instance: row.into(),
        }
    }

    /// Accept only a complete observation of the same target and instance.
    pub fn verify<'a>(&self, data: &'a Snapshot) -> Option<&'a Row> {
        let [row] = data.rows.as_slice() else {
            return None;
        };
        (data.root == self.root
            && data.problems.is_empty()
            && self.address.matches(row)
            && self.instance == Instance::from(row)
            && row.can_target())
        .then_some(row)
    }
}

impl Row {
    pub(super) fn can_target(&self) -> bool {
        self.declared
            && !self.foreign
            && !self.utility
            && self.unavailable.is_none()
            && self.status.state != State::Unknown
            && literal(&self.scope)
            && literal(&self.status.name)
    }
}

fn literal(value: &str) -> bool {
    !value.is_empty()
        && !is_glob(value)
        && value.trim() == value
        && !matches!(value, "." | "..")
        && !value.starts_with('-')
        && !value.contains(['/', '\\', ']'])
        && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::provider::{Health, ServiceStatus};

    fn running() -> Row {
        Row {
            scope: "alpha".into(),
            backend: Backend::Docker,
            declared: true,
            foreign: false,
            utility: false,
            status: ServiceStatus {
                name: "api".into(),
                state: State::Running,
                health: Health::Unknown,
                ports: Vec::new(),
                handle: Some("container".into()),
                log_path: None,
                since: Some("first launch".into()),
            },
            unavailable: None,
            session: None,
            sample: true,
            usage: None,
            sample_at: None,
            pid: None,
            config: None,
        }
    }

    #[test]
    fn the_same_address_is_not_enough_to_verify_a_replacement() {
        let mut snapshot = Snapshot {
            root: "/workspace".into(),
            rows: vec![running()],
            ..Snapshot::default()
        };
        let selected = Selection::new(&snapshot, &snapshot.rows[0]);
        assert!(selected.verify(&snapshot).is_some());

        snapshot.rows[0].status.since = Some("second launch".into());
        assert!(selected.address.matches(&snapshot.rows[0]));
        assert!(selected.verify(&snapshot).is_none());

        snapshot.rows[0] = running();
        snapshot.rows.push(running());
        assert!(selected.verify(&snapshot).is_none());

        snapshot.rows.pop();
        snapshot.rows[0].foreign = true;
        assert!(selected.verify(&snapshot).is_none());
    }
}
