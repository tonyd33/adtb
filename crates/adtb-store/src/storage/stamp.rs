//! The commit position a commit writes into a version its transaction inserted.

use crate::key::Tid;
use crate::runtime::Runtime;

use super::page::{self, edit_fits};
use super::pager::{Append, PageExclusive};
use super::record::{Edit, Record};
use super::{Lsn, Pid};

/// The length of a stored `Position`: its epoch, its LSN and its life, each a little-endian `i64`.
pub const POSITION_LEN: usize = 24;

/// Returns the offset in `page`, owned by `owner`, of the body of the version in `slot`, `None`
/// unless the slot holds a version transaction `xid` inserted.
pub type Body = fn(page: &[u8], owner: u32, slot: u16, xid: u64) -> Option<usize>;

/// A stored `Position` field of a version a running transaction inserted, which its commit fills
/// with the position of its commit record.
#[derive(Clone, Copy, Debug)]
pub struct Stamp {
    tid: Tid,
    field: u32,
    body: Body,
}

/// A stamp's latched page and the offset of its field there.
pub(super) type Stamped<'g, 'p, R> = (&'g mut PageExclusive<'p, R>, u32);

impl Stamp {
    /// Returns the stamp of the field `field` bytes into the body of the version at `tid`, whose
    /// body `body` finds on its page.
    ///
    /// Panics:
    /// - `field` does not fit a page offset.
    pub fn new(tid: Tid, field: usize, body: Body) -> Stamp {
        let field = u32::try_from(field).expect("a field offset fits a page offset");
        Stamp { tid, field, body }
    }

    pub(super) fn pid(&self) -> Pid {
        Pid::of(self.tid)
    }

    /// Returns the offset of the field on `page`, the page of the stamp's TID.
    ///
    /// Panics:
    /// - `page` does not hold at the TID a version `xid` inserted whose field lies on the page.
    pub(super) fn offset<R: Runtime>(&self, page: &PageExclusive<'_, R>, xid: u64) -> u32 {
        let body = (self.body)(page, page.owner(), self.tid.slot(), xid)
            .unwrap_or_else(|| panic!("{:?} holds a version {xid} inserted", self.tid));
        let at = body + self.field as usize;
        assert!(
            edit_fits(at, POSITION_LEN, page.len()),
            "the stamp of {:?} lies on its page",
            self.tid
        );
        u32::try_from(at).expect("a page offset fits a u32")
    }
}

/// Log each of `stamps`: first any full image its page owes, unstamped, then one change record of
/// its field holding the position of the record logged after the last of them. Returns that
/// position's LSN.
///
/// Panics:
/// - The position is not below 2^63 in each part.
pub(super) fn log<R: Runtime>(
    append: &mut Append<'_, R>,
    stamps: &mut [Stamped<'_, '_, R>],
) -> Lsn {
    let mut bytes = 0;
    for (g, at) in stamps.iter_mut() {
        if append.owes_image(g) {
            append.change_page(g, Vec::new(), false);
        }
        let record = Record::Change {
            pid: g.pid(),
            prev: page::lsn(g),
            edits: vec![Edit {
                offset: *at,
                bytes: vec![0; POSITION_LEN],
            }],
        };
        let mut encoded = Vec::new();
        record.encode(&mut encoded);
        bytes += encoded.len();
    }
    let position = append.position_after(bytes);
    let (epoch, lsn) = (position.epoch, position.lsn.get());
    assert!(
        epoch < 1 << 63 && lsn < 1 << 63,
        "{position:?} stays below 2^63"
    );
    let mut value = epoch.to_le_bytes().to_vec();
    value.extend_from_slice(&lsn.to_le_bytes());
    value.extend_from_slice(&position.life.get().to_le_bytes());
    for (g, at) in stamps.iter_mut() {
        let edit = Edit {
            offset: *at,
            bytes: value.clone(),
        };
        append.change_page(g, vec![edit], false);
    }
    position.lsn
}

/// A stamp logged with a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedStamp {
    pub pid: Pid,
    /// The epoch it holds.
    pub epoch: u64,
    /// Whether a full image of the page lies in the run of images right before the stamps, where a
    /// stamp whose page owes an image logs it.
    pub imaged: bool,
}

/// A commit record of the retained log with the stamps logged before it in its batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedCommit {
    /// The number of its batch among the batches read, from 0.
    pub batch: usize,
    pub lsn: Lsn,
    pub xid: u64,
    /// Each stamp of the run of stamps right before it.
    pub stamps: Vec<LoggedStamp>,
}

impl<R: Runtime> super::pager::Pager<R> {
    /// Returns every commit record of the retained log, in log order, with its stamps: the run
    /// of change records right before it each of one edit of [`POSITION_LEN`] bytes whose LSN
    /// part is the commit record's. None when its segments cannot be listed or opened, and none
    /// of a batch from the first record that does not decode.
    pub fn logged_commit_records(&self) -> Vec<LoggedCommit> {
        let mut out = Vec::new();
        let Ok((_pin, mut img)) = self.load_log() else {
            return out;
        };
        let block = img.block();
        let Some(first) = img.first_batch() else {
            return out;
        };
        let mut batch = 0;
        super::block::scan(&mut img, first, super::block::Mode::Verify, |b, _| {
            let records: Vec<(Lsn, Record)> = b.records(block).map_while(Result::ok).collect();
            for (i, (lsn, record)) in records.iter().enumerate() {
                let Record::Commit { xid, .. } = record else {
                    continue;
                };
                let stamped = |r: &Record| match r {
                    Record::Change { pid, edits, .. } => match edits.as_slice() {
                        [Edit { bytes, .. }] if bytes.len() == POSITION_LEN => {
                            let part = |at: usize| {
                                u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
                            };
                            (part(8) == lsn.get()).then(|| (*pid, part(0)))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                let run: Vec<(Pid, u64)> = records[..i]
                    .iter()
                    .rev()
                    .map_while(|(_, r)| stamped(r))
                    .collect();
                let images: Vec<Pid> = (records[..i - run.len()].iter().rev())
                    .map_while(|(_, r)| match r {
                        Record::Image { pid, .. } => Some(*pid),
                        _ => None,
                    })
                    .collect();
                let mut stamps: Vec<LoggedStamp> = (run.into_iter())
                    .map(|(pid, epoch)| LoggedStamp {
                        pid,
                        epoch,
                        imaged: images.contains(&pid),
                    })
                    .collect();
                stamps.reverse();
                out.push(LoggedCommit {
                    batch,
                    lsn: *lsn,
                    xid: *xid,
                    stamps,
                });
            }
            batch += 1;
        });
        out
    }
}
