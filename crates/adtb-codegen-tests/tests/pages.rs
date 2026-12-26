//! The Rust examples of the manual's pages, each run as a test.

extern crate adtb_heap_cap as _;

#[expect(
    dead_code,
    reason = "goes if the manual's examples use every item their bundle generates"
)]
#[expect(
    unreachable_pub,
    reason = "goes if the generated bundle stops declaring its items pub for the reader's crate"
)]
mod rust_api {
    include!(concat!(
        env!("OUT_DIR"),
        "/reference/rust-api.md/src/examples.rs"
    ));
}

mod errors {
    include!(concat!(
        env!("OUT_DIR"),
        "/reference/errors.md/src/examples.rs"
    ));
}
