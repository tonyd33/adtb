pub(crate) fn build() -> u8 {
    1
}

#[macro_export]
macro_rules! exported {
    () => {
        $crate::high::build()
    };
}

macro_rules! textual {
    () => {
        crate::high::build()
    };
}
