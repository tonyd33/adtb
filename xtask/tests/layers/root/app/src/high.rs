pub(crate) struct Thing(pub(crate) u8);

pub(crate) fn build(seed: u8) -> Thing {
    Thing(seed)
}
