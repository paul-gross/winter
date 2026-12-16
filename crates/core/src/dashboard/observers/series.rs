//! Drives a screen's [`Observers`] through the read series of the scheduler: the one place a lifecycle step becomes a
//! queued, continued, or revoked chunk. A screen decides only when to call these.

use super::{Observed, Observers, chunk};
use crate::dashboard::Session;
use crate::dashboard::history::record;
use crate::dashboard::selection::Snapshot;
use crate::dashboard::work::Work;
use crate::trace::roots;

impl Observers {
    /// Takes `snapshot` as the one observed. With `observe`, each run's first batch replaces its series.
    pub(crate) fn observe_snapshot(
        &mut self,
        snapshot: &Snapshot<'_>,
        observe: bool,
        work: &mut Work<'_, '_>,
    ) {
        for chunk in self.accept(snapshot, observe) {
            work.replace_series(chunk.key, roots::PLUGIN_OBSERVATION, chunk::task(chunk));
        }
    }

    /// Applies a chunk's result, records a batch that failed as a whole, and continues its run.
    pub(crate) fn apply_result(
        &mut self,
        observed: Observed,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) {
        let Some(applied) = self.complete(observed) else {
            return;
        };
        if let Some(failure) = applied.failure {
            record(session, failure);
        }
        if let Some(chunk) = applied.next {
            work.continue_series(chunk.key, roots::PLUGIN_OBSERVATION, chunk::task(chunk));
        }
    }

    /// Cancels what is being observed and leaves every observation waiting, with no target.
    pub(crate) fn withdraw(&mut self, work: &mut Work<'_, '_>) {
        for key in self.revoke() {
            work.revoke_series(key);
        }
    }
}
