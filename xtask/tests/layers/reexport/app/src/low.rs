use crate::Thing;

pub(crate) const ONE: u8 = 1;

pub(crate) fn make() -> Thing {
    crate::middle::build(ONE)
}
