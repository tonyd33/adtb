use std::sync::Arc;

use adtb_lang::norm::NormalProgram;

/// The normal program of each earlier schema version a read of the past may be typed at, by
/// version.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pasts<'a>(&'a [(u64, Arc<NormalProgram>)]);

impl<'a> Pasts<'a> {
    pub fn new(programs: &'a [(u64, Arc<NormalProgram>)]) -> Pasts<'a> {
        Pasts(programs)
    }

    /// Returns the normal program of version `version`.
    pub fn program(self, version: u64) -> Option<&'a NormalProgram> {
        let (_, p) = self.0.iter().find(|(v, _)| *v == version)?;
        Some(p)
    }
}

/// The normal programs a plan is made with: its schema's, and those of the earlier versions its
/// reads of the past were typed at.
#[derive(Clone, Copy, Debug)]
pub struct Programs<'a> {
    now: &'a NormalProgram,
    pasts: Pasts<'a>,
}

impl<'a> Programs<'a> {
    pub fn new(now: &'a NormalProgram, pasts: Pasts<'a>) -> Programs<'a> {
        Programs { now, pasts }
    }

    pub(super) fn now(self) -> &'a NormalProgram {
        self.now
    }

    pub(super) fn pasts(self) -> Pasts<'a> {
        self.pasts
    }
}

impl<'a> From<&'a NormalProgram> for Programs<'a> {
    fn from(now: &'a NormalProgram) -> Programs<'a> {
        Programs::new(now, Pasts::default())
    }
}

impl<'a> From<&'a Arc<NormalProgram>> for Programs<'a> {
    fn from(now: &'a Arc<NormalProgram>) -> Programs<'a> {
        Programs::new(now, Pasts::default())
    }
}
