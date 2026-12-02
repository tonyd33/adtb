mod inner {
    use crate::high::*;

    pub(crate) fn make() -> u8 {
        generated()
    }
}

pub(crate) fn make() -> u8 {
    me::high::build() + inner::make()
}
