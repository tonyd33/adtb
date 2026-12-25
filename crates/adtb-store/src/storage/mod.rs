//! Hold the file, pages and log: the pager, allocation, recovery, backup, dump and quarantine.

mod alloc;
mod appending;
mod archive;
mod arming;
mod backup;
mod block;
mod chain;
mod checkpoint;
mod compaction;
mod crc;
mod create;
mod damage_log;
mod digest;
mod driver;
mod dump;
mod dump_crypt;
mod error;
mod evidence;
mod fs;
mod header;
mod holding;
mod ids;
mod log;
mod lsnmap;
mod order;
mod page;
mod pager;
mod pagetable;
mod pitr;
mod policy;
mod quarantine;
mod record;
mod recovery;
mod refusal;
mod stamp;
mod verify;

#[cfg(test)]
mod tests;

pub(crate) use alloc::Bitmapped;
pub use alloc::Reservation;
#[cfg(any(test, feature = "testing"))]
pub use archive::Status as ArchiveStatus;
pub use archive::{Archiver, recycle_at_open};
pub use arming::{Unarmed, Uncheckable};
#[cfg(test)]
pub use backup::Part;
pub use backup::proof::{
    Proved, make_scratch, read_proof, remove_scratch, scratch_file, withdraw_proof, write_proof,
};
pub use backup::{
    BackupError, BackupRun, Envelope, Manifest, check_backup, manifest_hash, read_manifest,
    restore_file, restore_to,
};
pub use block::{LogFinding, LogProblem, Resolutions, Unsettled};
pub use chain::read_chain;
pub use compaction::{
    Compaction, file_id_at, parent_exists, retired_log, settle, switch_compacted,
};
#[cfg(any(test, feature = "testing"))]
pub use crc::Crc32c;
pub use create::creating;
pub use create::{Created, Hold, Unpublished, create, refuse_foreign_log, remove_leftover};
#[cfg(any(test, feature = "testing"))]
pub use create::{aside, marker, marker_bytes};
pub use damage_log::MapPoint;
pub use driver::{Driver, Drives, Failed};
pub use dump::{
    DumpManifest, DumpReader, DumpWriter, EntryId, EntryReader, discard_aside, is_dump,
    publish_database, read_dump, refuse_taken, restore_aside, write_dump,
};
pub use dump_crypt::Passphrase;
pub use error::{Damage, LogUnread, OpenError, Shape, Undecoded, io_text};
#[cfg(any(test, feature = "testing"))]
pub use evidence::Judged;
pub use header::FILE_FORMAT;
#[cfg(any(test, feature = "testing"))]
pub use header::set_formats;
pub use ids::{Lsn, Pid};
#[cfg(any(test, feature = "testing"))]
pub use order::ordered_for_test;
pub use order::{Opening, Ordered, Orders};
pub use page::{
    FIRST_EDITABLE, HEADER_LEN, PageKind, flags, format, header_edit, kind, kind_fault, lsn, owner,
    set_owner,
};
#[cfg(any(test, feature = "testing"))]
pub use page::{flip_owner, seal};
pub use pager::{
    LATCHES_PER_THREAD, Options, PageError, PageExclusive, PageOptimistic, PageShared, Pager,
};
pub use pitr::Point;
pub use policy::{Fault, Holder, Mark, Pageless, Phase, mark, marks};
pub use quarantine::StaleCopy;
#[cfg(any(test, feature = "testing"))]
pub use quarantine::each_page;
pub use quarantine::{HeldBy, MarkFailure, Quarantine, Release, Stopped};
#[cfg(any(test, feature = "testing"))]
pub use record::Edit;
pub use record::{Malformed, Reader};
pub use stamp::{Body, LoggedCommit, LoggedStamp, POSITION_LEN, Stamp};
#[cfg(any(test, feature = "testing"))]
pub use verify::Verification;
pub use verify::{Finding, LoggedMarker, RetainedLog, Unread};
#[cfg(any(test, feature = "testing"))]
pub use {quarantine::decode, record::Record};

/// How a paced walk ended, with the number of things it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Walk {
    Done(usize),
    /// Its pacer said to stop before the walk was done.
    Stopped(usize),
}

impl Walk {
    #[cfg(any(test, feature = "testing"))]
    pub fn count(self) -> usize {
        match self {
            Walk::Done(n) | Walk::Stopped(n) => n,
        }
    }
}

/// The place of a record in the primary's log: the epoch, which rises at each promotion and
/// restore, and the LSN within that epoch's history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    pub epoch: u64,
    pub lsn: Lsn,
}
