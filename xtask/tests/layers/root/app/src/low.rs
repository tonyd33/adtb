pub(crate) fn make(thing: crate::Alias) -> u8 {
    thing.0 + crate::tramp() + crate::rooted!() + crate::made(3).0
}
