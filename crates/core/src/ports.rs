//! The ports a domain flow is handed, as one value.

use crate::files::{ReadFiles, WriteFiles};
use crate::git::OwnRepository;
use crate::programs::RunPrograms;
use crate::trace::CommandTracer;

/// The file, writer, program, and tracer ports, as one value.
pub struct Ports<'p> {
    pub files: &'p dyn ReadFiles,
    pub writer: &'p dyn WriteFiles,
    pub programs: &'p dyn RunPrograms,
    pub tracer: &'p dyn CommandTracer,
}

impl Ports<'_> {
    /// Runs `work` with git answering only for the repository it is asked about: without the inherited
    /// variables that would have it answer for another. Every answer that permits a removal or a write of the
    /// exclude file is asked this way.
    pub(crate) fn in_own_repository<T>(&self, work: impl FnOnce(&Ports<'_>) -> T) -> T {
        let programs = OwnRepository(self.programs);
        work(&Ports {
            programs: &programs,
            ..*self
        })
    }
}
