/// The number a heap stamps on its pages as their owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeapNo(u32);

impl HeapNo {
    /// Returns the heap number `raw` names, whether or not a heap stamps it.
    pub const fn from_raw(raw: u32) -> HeapNo {
        HeapNo(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for HeapNo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
