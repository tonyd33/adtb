use adtb_lang::ids::{CatCtorId, Stored};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CtorId(u32);

impl CtorId {
    /// Returns the stored constructor id `raw` names, whether or not a heap stores that constructor.
    pub const fn from_raw(raw: u32) -> CtorId {
        CtorId(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Returns the id heaps and keys store constructor `id` under.
///
/// Preconditions: `id` fits 32 bits.
pub fn stored(id: CatCtorId) -> CtorId {
    CtorId(u32::try_from(id.raw()).expect("a constructor id fits 32 bits"))
}

/// Returns the catalog id of the declared constructor heaps and keys store under `id`.
pub fn catalog(id: CtorId) -> CatCtorId {
    Stored::new(u64::from(id.0)).id()
}
