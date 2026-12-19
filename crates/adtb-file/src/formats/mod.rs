//! The readers of the flat formats a file scan reads.

mod csv;
mod json;

pub(crate) use csv::csv_records;
pub(crate) use json::ndjson_records;
