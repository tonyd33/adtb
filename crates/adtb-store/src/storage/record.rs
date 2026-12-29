use super::error::{Damage, Shape, Undecoded};
use super::page::{array_at, blank, edit_fits};
use super::{Life, Lsn, Pid, Position};

/// Bytes written at `offset` of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit<B = Vec<u8>> {
    pub offset: u32,
    pub bytes: B,
}

/// The bytes of pages a decoded record holds: a copy of them, or none.
pub(super) trait Held: Sized {
    fn of(bytes: &[u8]) -> Self;

    /// Returns the page of `size` bytes that is `kept` with a run of zeros at `at`.
    fn page(kept: &[u8], at: usize, size: usize) -> Self;
}

impl Held for Vec<u8> {
    fn of(bytes: &[u8]) -> Self {
        bytes.to_vec()
    }

    fn page(kept: &[u8], at: usize, size: usize) -> Self {
        let mut page = Vec::with_capacity(size);
        page.extend_from_slice(&kept[..at]);
        page.resize(size - (kept.len() - at), 0);
        page.extend_from_slice(&kept[at..]);
        page
    }
}

impl Held for () {
    fn of(_: &[u8]) -> Self {}

    fn page(_: &[u8], _: usize, _: usize) -> Self {}
}

/// The root of the page LSN map, the least LSN it may have, and the tree's levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub struct MapRoot {
    pub root: Pid,
    pub lsn: Lsn,
    pub height: u32,
}

/// The beginning of a life of the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Begun {
    pub life: Life,
    /// The last life before it that logged a batch, [`Life::NONE`] for a file's first.
    pub prev: Life,
    /// Where `prev` ended: the end of its log or, once a restore cut records of its last batch,
    /// the LSN after that of the last record kept.
    pub ended: Lsn,
    pub epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Record<B = Vec<u8>> {
    /// `prev` is the page's LSN before the change.
    Change {
        pid: Pid,
        prev: Lsn,
        edits: Vec<Edit<B>>,
    },
    /// The whole page after the change that dirtied its clean frame; `prev` is its LSN before.
    /// Encoded without its longest run of zero bytes, as the run's offset and length.
    Image {
        pid: Pid,
        prev: Lsn,
        page: B,
    },
    /// `migrated` is the schema version the transaction's migration brought the database to.
    Commit {
        xid: u64,
        wall_nanos: u64,
        migrated: Option<u64>,
    },
    Abort {
        xid: u64,
    },
    XidAllocation {
        next: u64,
    },
    /// `map` is `None` in a record that carries none.
    Checkpoint {
        redo: Lsn,
        dirty: Vec<(Pid, Lsn)>,
        map: Option<MapRoot>,
    },
    /// A new root of the page LSN map of `height` levels, in the batch that made it. The root's
    /// LSN is that of its record before this one in the batch.
    MapRoot {
        root: Pid,
        height: u32,
    },
    /// A safe snapshot, as the transactions layer encodes it, and the commit position it covers.
    SafeSnapshot {
        at: Position,
        snapshot: Vec<u8>,
    },
    /// Page `pid` was found damaged. No page record: it changes no page and raises no page's
    /// expected LSN.
    Damaged {
        pid: Pid,
        damage: Damage,
    },
    /// Page `pid` was freed, so the damage recorded of it no longer holds. No page record.
    Freed {
        pid: Pid,
    },
    /// The process closed the file owing it nothing. A log ending past this record ends at a
    /// crash, or at a close that owed the file a mend pass.
    Closed,
    /// The first record of a life.
    Opened(Begun),
}

const CHANGE: u8 = 1;
const IMAGE: u8 = 2;
const COMMIT: u8 = 3;
const ABORT: u8 = 4;
const XID_ALLOCATION: u8 = 5;
const CHECKPOINT: u8 = 6;
const SAFE_SNAPSHOT: u8 = 7;
const MAP_ROOT: u8 = 8;
const DAMAGED: u8 = 9;
const FREED: u8 = 10;
const CLOSED: u8 = 11;
const MIGRATED_COMMIT: u8 = 12;
const OPENED: u8 = 13;

const CHECKSUM: u8 = 1;
const STALE: u8 = 2;
const LOG_UNPROVEN: u8 = 3;
const SETTLED: u8 = 4;
const SHAPE: u8 = 5;

/// Each shape a damage record can hold, with its stored code, at the position of its code.
const SHAPES: [(u64, Shape); 12] = [
    (0, Shape::Blank),
    (1, Shape::Kind),
    (2, Shape::Owner),
    (3, Shape::Frame),
    (4, Shape::Format),
    (5, Shape::Row(Undecoded::Tag)),
    (6, Shape::Row(Undecoded::Cut)),
    (7, Shape::Row(Undecoded::Trailing)),
    (8, Shape::Row(Undecoded::Text)),
    (9, Shape::Row(Undecoded::Pointer)),
    (10, Shape::Stray),
    (11, Shape::Row(Undecoded::Domain)),
];

const _: () = {
    let mut at = 0;
    while at < SHAPES.len() {
        assert!(
            SHAPES[at].0 as usize == at,
            "a shape's stored code is its position"
        );
        at += 1;
    }
};

/// A damage as a record holds it: its kind and its two LSNs, zero where it has none.
pub(crate) struct DamageWords {
    pub(crate) kind: u8,
    pub(crate) first: Lsn,
    pub(crate) second: Lsn,
}

/// Returns `damage` as a record holds it.
///
/// Panic on [`Damage::Unreadable`] and [`Damage::Unchecked`].
pub(crate) fn damage_words(damage: Damage) -> DamageWords {
    match damage {
        Damage::Checksum => DamageWords {
            kind: CHECKSUM,
            first: Lsn::MIN,
            second: Lsn::MIN,
        },
        Damage::Stale { expected, found } => DamageWords {
            kind: STALE,
            first: expected,
            second: found,
        },
        Damage::LogUnproven { at } => DamageWords {
            kind: LOG_UNPROVEN,
            first: at,
            second: Lsn::MIN,
        },
        Damage::Settled { expected, found } => DamageWords {
            kind: SETTLED,
            first: expected,
            second: found,
        },
        Damage::Shape(shape) => {
            let (code, _) = SHAPES
                .into_iter()
                .find(|&(_, s)| s == shape)
                .expect("every shape is listed");
            DamageWords {
                kind: SHAPE,
                first: Lsn::from_raw(code),
                second: Lsn::MIN,
            }
        }
        Damage::Unreadable | Damage::Unchecked => {
            panic!("an unreadable or unchecked page is never recorded as damaged")
        }
    }
}

/// Returns the damage [`damage_words`] gave `kind` and the two LSNs, `None` for no such kind.
pub(crate) fn damage_of(kind: u8, a: Lsn, b: Lsn) -> Option<Damage> {
    Some(match kind {
        CHECKSUM => Damage::Checksum,
        STALE => Damage::Stale {
            expected: a,
            found: b,
        },
        LOG_UNPROVEN => Damage::LogUnproven { at: a },
        SETTLED => Damage::Settled {
            expected: a,
            found: b,
        },
        SHAPE => Damage::Shape(SHAPES.get(usize::try_from(a.get()).ok()?)?.1),
        _ => return None,
    })
}

fn put_map(out: &mut Vec<u8>, m: &MapRoot) {
    put_u64(out, m.root.get());
    put_u64(out, m.lsn.get());
    put_u32(out, m.height);
}

fn map_root(b: &mut Reader<'_>) -> Result<MapRoot, Malformed> {
    Ok(MapRoot {
        root: b.pid()?,
        lsn: b.lsn()?,
        height: b.u32()?,
    })
}

/// The bytes before a record's body: its tag and the body's length.
const PREFIX: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

#[derive(Debug)]
pub struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader { bytes }
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.bytes.len() < n {
            return Err(Malformed);
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }
    pub fn u32(&mut self) -> Result<u32, Malformed> {
        Ok(u32::from_le_bytes(array_at(self.take(4)?, 0)))
    }
    pub fn u64(&mut self) -> Result<u64, Malformed> {
        Ok(u64::from_le_bytes(array_at(self.take(8)?, 0)))
    }
    pub(super) fn life(&mut self) -> Result<Life, Malformed> {
        Ok(Life::from_le_bytes(array_at(self.take(8)?, 0)))
    }
    pub(super) fn pid(&mut self) -> Result<Pid, Malformed> {
        Ok(Pid::from_le_bytes(array_at(self.take(8)?, 0)))
    }
    pub(super) fn lsn(&mut self) -> Result<Lsn, Malformed> {
        Ok(Lsn::from_le_bytes(array_at(self.take(8)?, 0)))
    }
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// A run of bytes of a page.
#[derive(Clone, Copy)]
struct ByteRun {
    at: usize,
    len: usize,
}

/// The bytes compared with zeros at once, the most first.
const STRIDES: [usize; 2] = [1024, 64];

/// Returns the first longest run of zero bytes of `page`, of length 0 at 0 for a page with none.
fn longest_zero_run(page: &[u8]) -> ByteRun {
    let mut best = ByteRun { at: 0, len: 0 };
    let mut at = 0;
    // No run longer than the best starts from `at` to a byte `best.len` past it that is not zero.
    while let Some(&byte) = page.get(at + best.len) {
        let held = at + best.len;
        if byte != 0 {
            at = held + 1;
            continue;
        }
        let mut start = held;
        while start > at && page[start - 1] == 0 {
            start -= 1;
        }
        let mut end = held + 1;
        for stride in STRIDES {
            while end + stride <= page.len() && blank(&page[end..end + stride]) {
                end += stride;
            }
        }
        while end < page.len() && page[end] == 0 {
            end += 1;
        }
        if end - start > best.len {
            best = ByteRun {
                at: start,
                len: end - start,
            };
        }
        at = end + 1;
    }
    best
}

fn len32(n: usize) -> u32 {
    u32::try_from(n).expect("log record field exceeds 4 GiB")
}

impl<B> Record<B> {
    /// Returns the page the record changes, if it is a page record.
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn page(&self) -> Option<(Pid, Lsn)> {
        match self {
            Record::Change { pid, prev, .. } | Record::Image { pid, prev, .. } => {
                Some((*pid, *prev))
            }
            _ => None,
        }
    }
}

impl Record {
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&[0; PREFIX]);
        let tag = match self {
            Record::Change { pid, prev, edits } => {
                put_u64(out, pid.get());
                put_u64(out, prev.get());
                put_u32(out, len32(edits.len()));
                for e in edits {
                    put_u32(out, e.offset);
                    put_u32(out, len32(e.bytes.len()));
                    out.extend_from_slice(&e.bytes);
                }
                CHANGE
            }
            Record::Image { pid, prev, page } => {
                let ByteRun { at, len: run } = longest_zero_run(page);
                put_u64(out, pid.get());
                put_u64(out, prev.get());
                put_u32(out, len32(at));
                put_u32(out, len32(run));
                out.extend_from_slice(&page[..at]);
                out.extend_from_slice(&page[at + run..]);
                IMAGE
            }
            Record::Commit {
                xid,
                wall_nanos,
                migrated,
            } => {
                put_u64(out, *xid);
                put_u64(out, *wall_nanos);
                match migrated {
                    None => COMMIT,
                    Some(v) => {
                        put_u64(out, *v);
                        MIGRATED_COMMIT
                    }
                }
            }
            Record::Abort { xid } => {
                put_u64(out, *xid);
                ABORT
            }
            Record::XidAllocation { next } => {
                put_u64(out, *next);
                XID_ALLOCATION
            }
            Record::Checkpoint { redo, dirty, map } => {
                put_u64(out, redo.get());
                put_u32(out, len32(dirty.len()));
                for (pid, rec) in dirty {
                    put_u64(out, pid.get());
                    put_u64(out, rec.get());
                }
                if let Some(m) = map {
                    put_map(out, m);
                }
                CHECKPOINT
            }
            Record::MapRoot { root, height } => {
                put_u64(out, root.get());
                put_u32(out, *height);
                MAP_ROOT
            }
            Record::SafeSnapshot { at, snapshot } => {
                put_u64(out, at.epoch);
                put_u64(out, at.lsn.get());
                put_u64(out, at.life.get());
                out.extend_from_slice(snapshot);
                SAFE_SNAPSHOT
            }
            Record::Damaged { pid, damage } => {
                let DamageWords {
                    kind,
                    first: a,
                    second: b,
                } = damage_words(*damage);
                put_u64(out, pid.get());
                out.push(kind);
                put_u64(out, a.get());
                put_u64(out, b.get());
                DAMAGED
            }
            Record::Freed { pid } => {
                put_u64(out, pid.get());
                FREED
            }
            Record::Closed => CLOSED,
            Record::Opened(o) => {
                put_u64(out, o.life.get());
                put_u64(out, o.prev.get());
                put_u64(out, o.ended.get());
                put_u64(out, o.epoch);
                OPENED
            }
        };
        let body = len32(out.len() - start - PREFIX);
        out[start] = tag;
        out[start + 1..start + PREFIX].copy_from_slice(&body.to_le_bytes());
    }

    /// Returns what [`decode`] does, with a copy of the bytes of pages.
    #[cfg(any(test, feature = "testing"))]
    pub fn decode(bytes: &[u8], page_size: usize) -> Result<(Record, usize), Malformed> {
        decode(bytes, page_size)
    }
}

/// Returns the record at the start of `bytes`, of a file whose pages are `page_size` bytes,
/// and the number of bytes it takes. A page record naming a file header page, an edit
/// outside the contents of a page of `page_size` bytes and an image whose zero run does not
/// fit such a page are malformed. The record holds `B` of the bytes of pages.
pub(super) fn decode<B: Held>(
    bytes: &[u8],
    page_size: usize,
) -> Result<(Record<B>, usize), Malformed> {
    let mut r = Reader { bytes };
    let tag = r.take(1)?[0];
    let len = r.u32()? as usize;
    let mut b = Reader {
        bytes: r.take(len)?,
    };
    let record = match tag {
        CHANGE => {
            let pid = b.pid()?;
            let prev = b.lsn()?;
            let n = b.u32()?;
            let mut edits = Vec::new();
            for _ in 0..n {
                let offset = b.u32()?;
                let len = b.u32()? as usize;
                if !edit_fits(offset as usize, len, page_size) {
                    return Err(Malformed);
                }
                edits.push(Edit {
                    offset,
                    bytes: B::of(b.take(len)?),
                });
            }
            Record::Change { pid, prev, edits }
        }
        IMAGE => {
            let pid = b.pid()?;
            let prev = b.lsn()?;
            let at = b.u32()? as usize;
            let run = b.u32()? as usize;
            let kept = std::mem::take(&mut b.bytes);
            if at > kept.len() || kept.len().checked_add(run) != Some(page_size) {
                return Err(Malformed);
            }
            let page = B::page(kept, at, page_size);
            Record::Image { pid, prev, page }
        }
        COMMIT => Record::Commit {
            xid: b.u64()?,
            wall_nanos: b.u64()?,
            migrated: None,
        },
        MIGRATED_COMMIT => Record::Commit {
            xid: b.u64()?,
            wall_nanos: b.u64()?,
            migrated: Some(b.u64()?),
        },
        ABORT => Record::Abort { xid: b.u64()? },
        XID_ALLOCATION => Record::XidAllocation { next: b.u64()? },
        CHECKPOINT => {
            let redo = b.lsn()?;
            let n = b.u32()?;
            let mut dirty = Vec::new();
            for _ in 0..n {
                dirty.push((b.pid()?, b.lsn()?));
            }
            let map = if b.is_empty() {
                None
            } else {
                Some(map_root(&mut b)?)
            };
            Record::Checkpoint { redo, dirty, map }
        }
        MAP_ROOT => Record::MapRoot {
            root: b.pid()?,
            height: b.u32()?,
        },
        SAFE_SNAPSHOT => {
            let epoch = b.u64()?;
            let (lsn, life) = (b.lsn()?, b.life()?);
            Record::SafeSnapshot {
                at: Position { epoch, lsn, life },
                snapshot: std::mem::take(&mut b.bytes).to_vec(),
            }
        }
        DAMAGED => {
            let pid = b.pid()?;
            let kind = b.take(1)?[0];
            let (a, c) = (b.lsn()?, b.lsn()?);
            Record::Damaged {
                pid,
                damage: damage_of(kind, a, c).ok_or(Malformed)?,
            }
        }
        FREED => Record::Freed { pid: b.pid()? },
        CLOSED => Record::Closed,
        OPENED => Record::Opened(Begun {
            life: b.life()?,
            prev: b.life()?,
            ended: b.lsn()?,
            epoch: b.u64()?,
        }),
        _ => return Err(Malformed),
    };
    if !b.bytes.is_empty() || record.page().is_some_and(|(pid, _)| pid < Pid::FIRST_DATA) {
        return Err(Malformed);
    }
    Ok((record, PREFIX + len))
}
