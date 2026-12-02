pub(crate) fn build() -> u8 {
    1
}

macro_rules! made {
    ($name:ident) => {
        pub(crate) fn $name() -> u8 {
            2
        }
    };
}

made!(generated);
