use super::ledger::LedgerHeap;
use crate::mvcc::Xid;
use crate::runtime::Runtime;
use adtb_store::storage::{FILE_FORMAT, HEADER_LEN, Lsn, PageError, Pager, Pid};

/// The format of the catalog's root page: the file's.
pub(super) const FORMAT: u16 = FILE_FORMAT;

/// The stored `changing` of a root page whose catalog is naming its page of generated counters;
/// no transaction has this id.
const NAMING_SEQUENCES: u64 = Xid::SENTINELS[1].get();

/// The stored `changing` of a root page whose catalog has rebuilds of indexes under way; no
/// transaction has this id.
const REINDEXING: u64 = Xid::SENTINELS[0].get();

/// What a catalog is in the middle of changing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Changing {
    None,
    /// The schema change of this transaction is in progress.
    Schema(Xid),
    /// The write path's page of generated counters is allocated but not named.
    NamingSequences,
    /// Pages of index rebuilds may be allocated and named by nothing.
    Reindexing,
}

impl Changing {
    fn encoded(self) -> u64 {
        match self {
            Changing::None => 0,
            Changing::Schema(x) => x.get(),
            Changing::NamingSequences => NAMING_SEQUENCES,
            Changing::Reindexing => REINDEXING,
        }
    }

    fn decoded(at: u64) -> Changing {
        match at {
            0 => Changing::None,
            NAMING_SEQUENCES => Changing::NamingSequences,
            REINDEXING => Changing::Reindexing,
            x => Changing::Schema(Xid::from_raw(x)),
        }
    }
}

/// What the catalog's root page names: the structures found before any catalog row is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Root {
    pub commit_log: Pid,
    /// The large-value store of the roots heap, by heap id and root.
    pub large: (u32, Pid),
    /// The heap whose rows name the root of every other heap and index, by heap id and root.
    /// `Pid::NONE` until the catalog's create commits.
    pub roots: (u32, Pid),
    /// No heap has this id or a higher one.
    pub next_heap: u32,
    changing: Changing,
    /// The write path's page of generated counters, `Pid::NONE` until it has one.
    pub sequences: Pid,
    /// The record of the retention window, by the owner of its pages and its root.
    pub record: (u32, Pid),
    /// The heaps of the ledger, the descriptors' and the seals', `Pid::NONE` until created.
    pub ledger: [LedgerHeap; 2],
}

const COMMIT_LOG: usize = HEADER_LEN;
const LARGE_ID: usize = COMMIT_LOG + 8;
const ROOTS_ID: usize = LARGE_ID + 4;
const LARGE_ROOT: usize = ROOTS_ID + 4;
const ROOTS_ROOT: usize = LARGE_ROOT + 8;
const NEXT_HEAP: usize = ROOTS_ROOT + 8;
const CHANGING: usize = NEXT_HEAP + 8;
const SEQUENCES: usize = CHANGING + 8;
const RECORD_OWNER: usize = SEQUENCES + 8;
const RECORD_ROOT: usize = RECORD_OWNER + 4;
const LEDGER: usize = RECORD_ROOT + 8;
/// The bytes naming one heap of the ledger: its id and root, its store's id and root.
const LEDGER_HEAP: usize = 24;

fn named_at(page: &[u8], at: usize) -> LedgerHeap {
    LedgerHeap {
        heap: (u32_at(page, at), pid_at(page, at + 4)),
        large: (u32_at(page, at + 12), pid_at(page, at + 16)),
    }
}

fn write_named(page: &mut [u8], at: usize, named: LedgerHeap) {
    let ((id, root), (large, large_root)) = (named.heap, named.large);
    page[at..at + 4].copy_from_slice(&id.to_le_bytes());
    page[at + 4..at + 12].copy_from_slice(&root.get().to_le_bytes());
    page[at + 12..at + 16].copy_from_slice(&large.to_le_bytes());
    page[at + 16..at + 24].copy_from_slice(&large_root.get().to_le_bytes());
}

fn u32_at(page: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(page[at..at + 4].try_into().unwrap())
}

fn u64_at(page: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(page[at..at + 8].try_into().unwrap())
}

fn pid_at(page: &[u8], at: usize) -> Pid {
    Pid::from_le_bytes(page[at..at + 8].try_into().unwrap())
}

impl Root {
    /// Returns the root page of a catalog whose create has not committed.
    pub(super) fn created(commit_log: Pid, next_heap: u32) -> Root {
        Root {
            commit_log,
            large: (0, Pid::NONE),
            roots: (0, Pid::NONE),
            next_heap,
            changing: Changing::None,
            sequences: Pid::NONE,
            record: (0, Pid::NONE),
            ledger: [LedgerHeap {
                heap: (0, Pid::NONE),
                large: (0, Pid::NONE),
            }; 2],
        }
    }

    pub(super) fn changing(&self) -> Changing {
        self.changing
    }

    pub(super) fn write(&self, page: &mut [u8]) {
        page[COMMIT_LOG..LARGE_ID].copy_from_slice(&self.commit_log.get().to_le_bytes());
        page[LARGE_ID..ROOTS_ID].copy_from_slice(&self.large.0.to_le_bytes());
        page[ROOTS_ID..LARGE_ROOT].copy_from_slice(&self.roots.0.to_le_bytes());
        page[LARGE_ROOT..ROOTS_ROOT].copy_from_slice(&self.large.1.get().to_le_bytes());
        page[ROOTS_ROOT..NEXT_HEAP].copy_from_slice(&self.roots.1.get().to_le_bytes());
        page[NEXT_HEAP..NEXT_HEAP + 4].copy_from_slice(&self.next_heap.to_le_bytes());
        page[CHANGING..SEQUENCES].copy_from_slice(&self.changing.encoded().to_le_bytes());
        page[SEQUENCES..RECORD_OWNER].copy_from_slice(&self.sequences.get().to_le_bytes());
        page[RECORD_OWNER..RECORD_ROOT].copy_from_slice(&self.record.0.to_le_bytes());
        page[RECORD_ROOT..RECORD_ROOT + 8].copy_from_slice(&self.record.1.get().to_le_bytes());
        for (i, &named) in self.ledger.iter().enumerate() {
            write_named(page, LEDGER + i * LEDGER_HEAP, named);
        }
    }

    pub(super) fn read(page: &[u8]) -> Root {
        Root {
            commit_log: pid_at(page, COMMIT_LOG),
            large: (u32_at(page, LARGE_ID), pid_at(page, LARGE_ROOT)),
            roots: (u32_at(page, ROOTS_ID), pid_at(page, ROOTS_ROOT)),
            next_heap: u32_at(page, NEXT_HEAP),
            changing: Changing::decoded(u64_at(page, CHANGING)),
            sequences: pid_at(page, SEQUENCES),
            record: (u32_at(page, RECORD_OWNER), pid_at(page, RECORD_ROOT)),
            ledger: [named_at(page, LEDGER), named_at(page, LEDGER + LEDGER_HEAP)],
        }
    }
}

/// A change of a catalog begun on its root page.
#[must_use = "a change dropped unended stays on the root page for the next open to free"]
#[derive(Debug)]
pub(crate) struct Begun {
    root: Pid,
    kind: Changing,
}

/// Why a change of a catalog did not begin.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unbegun {
    Page(PageError),
    /// The root page records this other change in progress.
    Kept(Changing),
}

/// Why a change of a catalog did not end.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Unended {
    Page(PageError),
    /// The root page records this other change in progress.
    Moved(Changing),
}

/// Record `kind` in progress on the catalog root page `root`.
///
/// Fail with [`Unbegun::Kept`] and the change found, writing nothing, when the page records a
/// change in progress.
pub(super) fn begin<R: Runtime>(
    pager: &Pager<R>,
    root: Pid,
    kind: Changing,
) -> Result<Begun, Unbegun> {
    assert_ne!(Changing::None, kind, "a change begun is in progress");
    let mut found = Changing::None;
    pager
        .update(&[root], |p| {
            found = Changing::decoded(u64_at(p[0], CHANGING));
            if found == Changing::None {
                p[0][CHANGING..SEQUENCES].copy_from_slice(&kind.encoded().to_le_bytes());
            }
        })
        .map_err(Unbegun::Page)?;
    match found {
        Changing::None => Ok(Begun { root, kind }),
        kept => Err(Unbegun::Kept(kept)),
    }
}

/// Record `kind` in progress as [`begin`] does. Returns `None`, writing nothing, when the page
/// holds a change in progress already: the caller runs under that change.
pub(super) fn begin_or_join<R: Runtime>(
    pager: &Pager<R>,
    root: Pid,
    kind: Changing,
) -> Result<Option<Begun>, PageError> {
    match begin(pager, root, kind) {
        Ok(begun) => Ok(Some(begun)),
        Err(Unbegun::Kept(_)) => Ok(None),
        Err(Unbegun::Page(e)) => Err(e),
    }
}

/// End `marked`, or with none the change in progress on the catalog root page `root` that
/// [`begin_or_join`] joined. Returns the LSN of the write.
///
/// Fail as [`end`] does.
///
/// Precondition: every page no structure of the catalog names is freed.
pub(super) fn end_freed<R: Runtime>(
    pager: &Pager<R>,
    root: Pid,
    marked: Option<Begun>,
) -> Result<Lsn, Unended> {
    match marked {
        Some(begun) => end(pager, begun, |_| {}),
        None => end_found(pager, root).map_err(Unended::Page),
    }
}

/// End the change `begun`, applying `also` to the root page in the same write. Returns the LSN
/// of the write.
///
/// Fail with [`Unended::Moved`] and the change found, writing nothing, when the page records
/// another change in progress than `begun`.
pub(super) fn end<R: Runtime>(
    pager: &Pager<R>,
    begun: Begun,
    also: impl FnOnce(&mut Root),
) -> Result<Lsn, Unended> {
    let mut found = begun.kind;
    let lsn = pager
        .update(&[begun.root], |p| {
            let mut root = Root::read(p[0]);
            found = root.changing;
            if found == begun.kind {
                root.changing = Changing::None;
                also(&mut root);
                root.write(p[0]);
            }
        })
        .map_err(Unended::Page)?;
    if found == begun.kind {
        Ok(lsn)
    } else {
        Err(Unended::Moved(found))
    }
}

/// End the change a crashed run left on the catalog root page `root`, once an open has freed
/// every page it allocated. Returns the LSN of the write.
pub(super) fn end_found<R: Runtime>(pager: &Pager<R>, root: Pid) -> Result<Lsn, PageError> {
    pager.update(&[root], |p| {
        p[0][CHANGING..SEQUENCES].copy_from_slice(&Changing::None.encoded().to_le_bytes());
    })
}

#[cfg(test)]
mod tests {
    use adtb_sim::{Config, Sim, SimRuntime};
    use adtb_testkit::process::finished;

    use crate::mvcc::Xid;
    use crate::test_world::options;
    use adtb_store::storage::{PageKind, Pager, Pid};

    use super::{Changing, FORMAT, LedgerHeap, Root, Unbegun, Unended, begin, end, end_found};

    #[test]
    fn the_root_page_round_trips() {
        for (changing, stored) in [
            (Changing::None, 0),
            (Changing::Schema(Xid::from_raw(1025)), 1025),
            (Changing::NamingSequences, u64::MAX),
            (Changing::Reindexing, u64::MAX - 1),
        ] {
            let root = Root {
                commit_log: Pid::from_raw(7),
                large: (1, Pid::from_raw(3)),
                roots: (2, Pid::from_raw(9)),
                next_heap: 70,
                changing,
                sequences: Pid::from_raw(77),
                record: (72, Pid::from_raw(79)),
                ledger: [
                    LedgerHeap {
                        heap: (80, Pid::from_raw(81)),
                        large: (82, Pid::from_raw(83)),
                    },
                    LedgerHeap {
                        heap: (84, Pid::from_raw(85)),
                        large: (86, Pid::from_raw(87)),
                    },
                ],
            };
            let mut page = vec![0; 4096];
            root.write(&mut page);
            assert_eq!(root, Root::read(&page));
            assert!(page[..24].iter().all(|&b| b == 0));
            let at = 24 + 8 + 4 + 4 + 8 + 8 + 8;
            assert_eq!(stored.to_le_bytes(), page[at..at + 8], "{changing:?}");
        }
    }

    /// Returns one change in progress of each kind, the schema change of transaction `x`.
    fn every_kind(x: Xid) -> [Changing; 3] {
        let kinds = [
            Changing::Schema(x),
            Changing::NamingSequences,
            Changing::Reindexing,
        ];
        for (i, k) in kinds.into_iter().enumerate() {
            let at = match k {
                Changing::None => None,
                Changing::Schema(_) => Some(0),
                Changing::NamingSequences => Some(1),
                Changing::Reindexing => Some(2),
            };
            assert_eq!(Some(i), at, "{k:?}");
        }
        kinds
    }

    /// Run `body` over a fresh catalog root page.
    fn with_root(seed: u64, body: impl FnOnce(&Pager<SimRuntime>, Pid)) {
        let mut sim = Sim::new(seed, Config::default());
        finished(&mut sim, |rt| {
            let pager = Pager::create(rt, &options(16)).expect("create");
            let root = pager
                .allocate(FORMAT, PageKind::Catalog, 0)
                .expect("a root page");
            pager
                .update(&[root], |p| Root::created(Pid::from_raw(0), 0).write(p[0]))
                .expect("the root page");
            body(&pager, root);
        });
    }

    fn changing(pager: &Pager<SimRuntime>, root: Pid) -> Changing {
        Root::read(&pager.read(root).expect("the root page")).changing
    }

    #[test]
    fn a_change_begun_over_another_in_progress_is_refused_with_it() {
        let kept = every_kind(Xid::from_raw(1025));
        let begun = every_kind(Xid::from_raw(1026));
        let mut got = Vec::new();
        with_root(36, |pager, root| {
            for k in kept {
                let held = begin(pager, root, k).expect("a change over none begins");
                for b in begun {
                    let refused = begin(pager, root, b).map(drop);
                    got.push((k, b, refused, changing(pager, root)));
                }
                end(pager, held, |_| {}).expect("the change ends");
                got.push((k, k, Ok(()), changing(pager, root)));
            }
        });
        let mut want = Vec::new();
        for k in kept {
            for b in begun {
                want.push((k, b, Err(Unbegun::Kept(k)), k));
            }
            want.push((k, k, Ok(()), Changing::None));
        }
        assert_eq!(want, got);
    }

    #[test]
    fn an_end_over_another_change_in_progress_is_refused_with_it() {
        let begun = every_kind(Xid::from_raw(1025));
        let mut found = vec![Changing::None];
        found.extend(every_kind(Xid::from_raw(1026)));
        let mut got = Vec::new();
        with_root(37, |pager, root| {
            for b in begun {
                for &f in found.iter().filter(|&&f| f != b) {
                    let held = begin(pager, root, b).expect("a change over none begins");
                    end_found(pager, root).expect("the change is cleared");
                    let other = (f != Changing::None)
                        .then(|| begin(pager, root, f).expect("the other change begins"));
                    let ended = end(pager, held, |r| r.sequences = Pid::from_raw(9)).map(drop);
                    let after = Root::read(&pager.read(root).expect("the root page"));
                    got.push((b, f, ended, after.changing, after.sequences));
                    if let Some(other) = other {
                        end(pager, other, |_| {}).expect("the other change ends");
                    }
                }
            }
        });
        let mut want = Vec::new();
        for b in begun {
            for &f in found.iter().filter(|&&f| f != b) {
                want.push((b, f, Err(Unended::Moved(f)), f, Pid::from_raw(0)));
            }
        }
        assert_eq!(want, got);
    }
}
