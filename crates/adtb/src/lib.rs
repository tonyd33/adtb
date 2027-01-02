//! The engine: catalog, planner, executor, transactions and storage.
#![forbid(unsafe_code)]

mod api;
mod catalog;
mod delta;
mod sequence;
#[cfg(any(test, feature = "testing"))]
pub mod test_world;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;
mod verify;
mod write;

pub use adtb_exec::batch;
use adtb_exec::{exec, plan};
use adtb_heap::{heap, history, vacuum};
use adtb_store::{btree, faults, mvcc, ranks, steps};
pub use adtb_store::{daemon, key};
pub use adtb_sys::runtime;

pub use adtb_store::storage::Passphrase;
pub use api::{
    AdHocTransaction, Appender, ArrowField, ArrowSchema, ArrowStream, ArrowType, CallOptions,
    Called, CancelToken, Capability, Committed, ConflictOn, CreateOptions, CtorMetrics, Database,
    Determinism, Durability, DynRows, Error, Evaluated, FatalReason, Fault, Field, HostFns, InTxn,
    Limit, Load, LoadOptions, LoadReport, Log, Metrics, MetricsCallback, OpenError, OpenOptions,
    OpenSetting, Position, QueryMemory, RecordBatch, Registered, Registration, RejectReason,
    Report, RetryReason, RoleAuthority, RoleSession, TextResults, TxnCallOptions, TxnId,
    TxnOptions, Unreturned,
};
pub use api::{
    ArchiveTarget, CompactError, LedgerVerified, Proof, RestorePoint, Restored, compact_in,
    proof_in, prove_in, restore_in, restore_report_in,
};
pub use api::{
    Binding, CallDescriptor, CallKind, Coming, Completion, Credential, Decoding, Format, Kept,
    Layout, Login, Observation, Pins, RequestId, ResultBatch, RoleBinding, Task, TaskOptions,
    TxnLimits,
};
pub use api::{BundleDef, Callable, CtorRelation, Key, Pending, Rows, typed};
pub use api::{
    DESCRIPTOR_FORMATS, EDITIONS, NEWEST_DESCRIPTOR, bundle_descriptor, edition_descriptor,
    wire_type,
};
#[cfg(target_os = "linux")]
pub use api::{
    VerifyFileError, compact, open, prove, restore, restore_decrypted, verify_file,
    verify_ledger_file,
};
pub use catalog::{Dormant, version_hash};
pub use delta::{CheckPlan, Part as DeltaPart};
pub use exec::HostError;
pub use exec::Val as Value;
pub use exec::{Connection, Cx, Linked, Scheduler, Submitted};
