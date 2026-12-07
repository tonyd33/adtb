mod down;
mod extra;
mod up;

pub use up::Shown;

pub(crate) fn seed() -> u8 {
    crate::low::ONE + down::deep::value()
}
