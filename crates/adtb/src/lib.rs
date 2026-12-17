//! The engine: catalog, planner, executor, transactions and storage.
#![forbid(unsafe_code)]

mod api;
mod catalog;
mod delta;
mod exec;
#[cfg(test)]
mod history_tests;
mod sequence;
#[cfg(test)]
mod sharing_tests;
#[cfg(test)]
mod spend_tests;
mod storage;
#[cfg(any(test, feature = "testing"))]
pub mod test_world;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod verify;
mod write;

pub use adtb_exec::batch;
use adtb_exec::plan;
use adtb_heap::{heap, history, vacuum};
pub use adtb_store::key;
use adtb_store::{btree, faults, mvcc, ranks, steps};
pub use adtb_sys::runtime;

pub use api::{
    AdHocTransaction, Appender, ArrowSchema, ArrowStream, CallOptions, Called, CancelToken,
    Capability, Committed, ConflictOn, CreateOptions, CtorMetrics, Database, Determinism,
    Durability, DynRows, Error, FatalReason, Fault, Field, HostFns, InTxn, Limit, Load,
    LoadOptions, LoadReport, Log, Metrics, MetricsCallback, OpenError, OpenOptions, Position,
    QueryMemory, RecordBatch, Registered, Registration, RejectReason, Report, RetryReason,
    RoleAuthority, RoleSession, TxnCallOptions, TxnId, TxnOptions,
};
pub use api::{
    ArchiveTarget, CompactError, Proof, RestorePoint, Restored, compact_in, proof_in, prove_in,
    restore_in, restore_report_in,
};
pub use api::{
    Binding, CallDescriptor, CallKind, Completion, Format, Layout, Observation, Pins, ResultBatch,
    RoleBinding, Task, TaskOptions,
};
pub use api::{BundleDef, Callable, CtorRelation, Key, Pending, Rows, typed};
#[cfg(target_os = "linux")]
pub use api::{VerifyFileError, compact, open, prove, restore, restore_decrypted, verify_file};
pub use catalog::{Dormant, version_hash};
pub use delta::{CheckPlan, Part as DeltaPart};
pub use exec::HostError;
pub use exec::Val as Value;
pub use storage::Passphrase;
