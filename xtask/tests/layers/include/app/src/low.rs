use std::include as grab;

include!("inc.rs");
include!(concat!("gen", ".rs"));
grab!("other.rs");

#[cfg(test)]
include!("tested.rs");
