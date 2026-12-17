//! The damage the pager records: a log record at each detection, folded by each checkpoint into
//! one list page the file header names.

use std::collections::{BTreeMap, BTreeSet};

use crate::mvcc::Settling;
use crate::runtime::Runtime;
use crate::steps::{Map, Step};

use super::arming::Unarmed;
use super::block::{LogFinding, LogProblem};
use super::error::{Damage, Shape};
use super::evidence::{Begun, Cause, Mapping, Met, Pending, meet_recorded};
use super::order::{Opening, Ordered, Orders};
use super::page::{self, HEADER_LEN, PageKind};
use super::pager::{PageError, PageExclusive, Pager};
use super::policy::{self, Holder, Mark, Pageless, Phase};
use super::quarantine::{HeldBy, MarkFailure, Quarantine};
use super::record::{damage_of, damage_words};
use super::{Lsn, Pid};

const FORMAT: u16 = 1;
const COUNT: usize = HEADER_LEN;
const FLAGS: usize = COUNT + 4;
const ENTRIES: usize = FLAGS + 4;
/// An entry: the kind in the top byte of the page's word, then two LSNs.
const ENTRY: usize = 24;
const KIND_SHIFT: u32 = 56;
/// The kind of an entry naming a stale log block, with no page.
const LOG_STALE: u8 = 16;
const FULL: u32 = 1;

/// The move of the records to a new list page: the page formatted for them, and the page it
/// replaces, kept until a free of it commits.
#[derive(Debug, Default)]
pub(super) struct ListMove {
    to: Option<Pid>,
    replaced: Option<Pid>,
    freeing: bool,
}

impl ListMove {
    /// Begin a move from `from` to `to`. Returns whether no move or replaced page was held.
    pub(super) fn begin(&mut self, from: Pid, to: Pid) -> bool {
        if self.to.is_some() || self.replaced.is_some() {
            return false;
        }
        (self.to, self.replaced) = (Some(to), Some(from));
        true
    }

    /// End the move. Returns its new page when `formatted`; drop the move whole when not.
    pub(super) fn end(&mut self, formatted: bool) -> Option<Pid> {
        let to = self.to.take();
        if !formatted {
            self.replaced = None;
        }
        to.filter(|_| formatted)
    }

    pub(super) fn pages(&self) -> impl Iterator<Item = Pid> + '_ {
        self.to.into_iter().chain(self.replaced)
    }

    /// Returns the replaced page once the move has ended and while no free of it runs.
    pub(super) fn settled(&self) -> Option<Pid> {
        self.replaced.filter(|_| self.to.is_none() && !self.freeing)
    }

    /// Start the free of `old`. Returns whether it is the settled replaced page.
    pub(super) fn claim(&mut self, old: Pid) -> bool {
        let settled = self.settled() == Some(old);
        self.freeing |= settled;
        settled
    }

    /// End the free started, dropping the replaced page when it `freed`.
    pub(super) fn freed(&mut self, freed: bool) {
        self.freeing = false;
        if freed {
            self.replaced = None;
        }
    }
}

/// The damage recorded and not cleared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Recorded {
    pub pages: BTreeMap<Pid, Damage>,
    /// Stale blocks recovery found past the end of the log.
    pub log: BTreeSet<LogFinding>,
    /// Whether the list ran out of room, so the whole file counts as damaged.
    pub full: bool,
}

impl Recorded {
    /// Apply what `met` does to the damage recorded of `pid`. Returns whether that changes it.
    pub(super) fn meet(&mut self, pid: Pid, met: Met) -> bool {
        let mut recorded = self.pages.remove(&pid);
        let changed = meet_recorded(&mut recorded, met);
        if let Some(damage) = recorded {
            self.pages.insert(pid, damage);
        }
        changed
    }
}

fn word(page: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(page[at..at + 8].try_into().unwrap())
}

fn u32_at(page: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(page[at..at + 4].try_into().unwrap())
}

/// Returns the list page `page` holds, `None` when it is no list page.
fn decode(page: &[u8]) -> Option<Recorded> {
    if page::kind(page) != PageKind::DamageList as u16 {
        return None;
    }
    let n = u32_at(page, COUNT) as usize;
    if n > (page.len() - ENTRIES) / ENTRY {
        return None;
    }
    let mut out = Recorded {
        full: u32_at(page, FLAGS) & FULL != 0,
        ..Recorded::default()
    };
    for i in 0..n {
        let at = ENTRIES + i * ENTRY;
        let head = word(page, at);
        let kind = (head >> KIND_SHIFT) as u8;
        let (a, b) = (Lsn(word(page, at + 8)), Lsn(word(page, at + 16)));
        if kind == LOG_STALE {
            out.log.insert(LogFinding {
                lsn: a,
                problem: LogProblem::Stale,
            });
        } else {
            let pid = Pid(head & ((1 << KIND_SHIFT) - 1));
            out.pages.insert(pid, damage_of(kind, a, b)?);
        }
    }
    Some(out)
}

/// Write `r` to list page `page`, its pages first, as many entries as fit.
fn encode(page: &mut [u8], r: &Recorded) {
    let pages = r.pages.iter().map(|(pid, &d)| {
        let (kind, a, b) = damage_words(d);
        assert!(
            pid.0 >> KIND_SHIFT == 0,
            "a page id leaves the top byte of its word for the kind"
        );
        (u64::from(kind) << KIND_SHIFT | pid.0, a, b)
    });
    let log = r.log.iter().map(|f| {
        assert_eq!(
            f.problem,
            LogProblem::Stale,
            "the list holds only stale log blocks"
        );
        (u64::from(LOG_STALE) << KIND_SHIFT, f.lsn, Lsn(0))
    });
    let capacity = (page.len() - ENTRIES) / ENTRY;
    page[HEADER_LEN..].fill(0);
    let mut n = 0;
    for (head, a, b) in pages.chain(log).take(capacity) {
        let at = ENTRIES + n * ENTRY;
        page[at..at + 8].copy_from_slice(&head.to_le_bytes());
        page[at + 8..at + 16].copy_from_slice(&a.0.to_le_bytes());
        page[at + 16..at + 24].copy_from_slice(&b.0.to_le_bytes());
        n += 1;
    }
    page[COUNT..COUNT + 4].copy_from_slice(&(n as u32).to_le_bytes());
    let flags = if r.full { FULL } else { 0 };
    page[FLAGS..FLAGS + 4].copy_from_slice(&flags.to_le_bytes());
}

/// Each object an open's fault marked durably, with whether its mark failed.
pub(super) type OpenMarks = BTreeMap<Quarantine, Result<(), MarkFailure>>;

/// A refusal of a mark held for an open only, asked for with no open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unheld;

/// A point at which the damage recorded is mapped: an open, the end of an API call or the end
/// of a background pass.
#[derive(Debug)]
pub struct MapPoint(());

impl MapPoint {
    /// Returns the point of the open `_opening`.
    pub fn open(_opening: &Opening) -> MapPoint {
        MapPoint(())
    }

    /// Returns the point of the end of an API call or of a background pass. Only the guard every
    /// call and pass takes builds one.
    pub fn pass() -> MapPoint {
        MapPoint(())
    }
}

impl<R: Runtime> Pager<R> {
    /// Returns the entries one list page holds.
    pub fn damage_list_capacity(&self) -> usize {
        (self.page_size() - ENTRIES) / ENTRY
    }

    /// Returns every damage recorded and not cleared: the list's, the log's since and this
    /// open's.
    pub(crate) fn recorded(&self) -> Recorded {
        self.evidence().all()
    }

    /// At the mapping point `_at`, map each damage record not mapped this open to the objects it
    /// quarantines in the phase the pager is in, and mark each object, each mark in the commit order `order` gives. `holders`
    /// returns what holds each page of a set, `None` for one whose mapping is incomplete, which
    /// leaves its record unmapped; it runs once for every record the mapping walks for. Every
    /// record of a full list maps with no walk. Returns each object whose mark
    /// failed, with why.
    ///
    /// Precondition: the calling thread holds no page latch, and neither the log lock nor the
    /// meta lock.
    ///
    /// Postconditions:
    ///
    /// - A record is mapped only once the marks of its objects are set, so a caller that finds it
    ///   unmapped may find those marks unset.
    /// - A record whose damage, incarnation or retirement changes before its marks are set sets no
    ///   mark and is not mapped; the record that replaced it is unmapped, for the next mapping.
    pub fn map_at(
        &self,
        _at: &MapPoint,
        holders: impl FnOnce(&BTreeSet<Pid>) -> HeldBy,
        order: &impl Orders,
    ) -> BTreeMap<Quarantine, MarkFailure> {
        if !self.any_unmapped() {
            return BTreeMap::new();
        }
        let begun = self.evidence().begin_mapping(true);
        let step = |m| self.steps().at(Step::Map(m));
        self.map_records(begun, self.phase(), holders, order, step)
    }

    /// Returns whether a damage record of a page is not mapped this open, leaving out a full list.
    pub fn any_record_unmapped(&self) -> bool {
        self.any_unmapped() && !self.evidence().begin_mapping(true).0.is_empty()
    }

    /// Map as [`Pager::map_at`] does for a commit, leaving out each record whose last mapping
    /// was incomplete. A page whose damage a walk meets, with no record when the mapping began,
    /// marks nothing of its own: the walk it stopped holds the record being mapped, and its own
    /// record stays unmapped. `ordered` witnesses the commit's hold of the serialization lock.
    /// Returns each object whose mark failed, with why.
    ///
    /// Precondition: as for [`Pager::map_at`].
    pub fn map_committing(
        &self,
        holders: impl FnOnce(&BTreeSet<Pid>) -> HeldBy,
        ordered: Ordered<'_>,
    ) -> BTreeMap<Quarantine, MarkFailure> {
        if !self.any_unmapped() {
            return BTreeMap::new();
        }
        let begun = self.evidence().begin_mapping(false);
        let step = |m| self.steps().at(Step::CommitMap(m));
        self.map_records(begun, Phase::Running, holders, &ordered, step)
    }

    /// Set what `fault` on `holder` marks in the phase the pager is in, in the commit order that
    /// `order` gives. Returns each object marked durably, with whether its mark failed.
    ///
    /// Fail with [`Unheld`], setting nothing, if the fault marks the database for an open only.
    pub fn map_pageless(
        &self,
        fault: Pageless,
        holder: Holder,
        order: &impl Orders,
    ) -> Result<BTreeMap<Quarantine, Result<(), MarkFailure>>, Unheld> {
        let phase = self.phase();
        let marks = policy::marks(fault.fault(), [holder], phase);
        if marks.iter().any(Mark::open_only) {
            return Err(Unheld);
        }
        let causes = vec![(Cause::Pageless(fault), BTreeSet::from([holder]))];
        let (_, objects, marked) = self.set_standing(order, phase, causes, None);
        Ok(objects.into_iter().map(|o| (o, marked)).collect())
    }

    /// Set what the refusal `e` of a page of `holder` marks during `opening`, holding a mark for
    /// this open only, unless the page's record settles the damage `e` names. Returns each object
    /// marked durably, with whether its mark failed.
    pub fn map_open_fault(&self, e: PageError, holder: Holder, opening: &Opening) -> OpenMarks {
        self.map_open(Cause::Refusal(e), holder, opening)
    }

    /// Set what the open's unknown expected LSNs mark during `opening`, `holder` holding the
    /// record that could not be read. Returns each object marked durably, with whether its mark
    /// failed.
    pub fn map_unarmed(&self, holder: Holder, opening: &Opening) -> OpenMarks {
        self.map_open(Cause::Unarmed, holder, opening)
    }

    /// Set what the damage of the commit log that refuses the database whole marks during
    /// `opening`, unless the page's record settles that damage.
    pub fn map_open_cause(&self, opening: &Opening) {
        if let Some(cause) = self.whole_cause() {
            self.map_open_fault(cause, Holder::CommitLog, opening);
        }
    }

    fn map_open(&self, cause: Cause, holder: Holder, opening: &Opening) -> OpenMarks {
        let causes = vec![(cause, BTreeSet::from([holder]))];
        let (_, objects, marked) =
            self.set_standing(opening, Phase::Opening, causes, Some(opening));
        objects.into_iter().map(|o| (o, marked)).collect()
    }

    /// Find the holders of each of `pages` with `holders` and map the page to what they mark
    /// during `phase`; when `full`, map every page as a full list does. Leave unmapped a record
    /// whose page marks the database for an open only, or one of whose marks failed, a full list
    /// whose mark failed, and the record of a page no structure reaches while the database opens or
    /// its reads go unchecked against the log, which only a walk of checked pages proves
    /// unreached. Set the marks of each record still current since `begun` when they
    /// are set, in the order `order` gives. Report each boundary of the mapping to `step`.
    /// Returns each object whose mark failed, with why.
    fn map_records(
        &self,
        (pages, full, begun): Begun,
        phase: Phase,
        holders: impl FnOnce(&BTreeSet<Pid>) -> HeldBy,
        order: &impl Orders,
        step: impl Fn(Map),
    ) -> BTreeMap<Quarantine, MarkFailure> {
        step(Map::Begun);
        let list = BTreeSet::from([Holder::DamageList]);
        let overflow = policy::marks(Cause::Full.fault(), list.clone(), phase);
        let mut mapped: Vec<Mapping> = Vec::new();
        let mut causes: Vec<(Cause, BTreeSet<Holder>)> = Vec::new();
        let waits = phase == Phase::Opening || self.unarmed().is_some();
        let mut walked = if full {
            HeldBy::new()
        } else {
            holders(&pages.iter().map(Pending::pid).collect())
        };
        for p in pages {
            let cause = Cause::Record(p, begun);
            let held = if full {
                None
            } else {
                let held = walked.remove(&p.pid()).flatten();
                step(if held.is_some() {
                    Map::Walked
                } else {
                    Map::Incomplete
                });
                held.filter(|h| !waits || !h.contains(&Holder::Unreached))
            };
            let found = match &held {
                _ if full => Some(overflow.clone()),
                Some(held) => Some(policy::marks(cause.fault(), held.clone(), phase)),
                None => None,
            };
            let found = found.filter(|f| !f.iter().any(Mark::open_only));
            let objects = found
                .as_ref()
                .map(|f| f.iter().filter_map(Mark::durable).collect());
            let held = held.filter(|_| found.is_some()).unwrap_or_default();
            causes.push((cause, held));
            mapped.push((p, objects));
        }
        if full {
            causes.push((Cause::Full, list));
        }
        let (_, objects, marked) = self.set_standing(order, phase, causes, None);
        step(Map::Marked);
        let failed: BTreeMap<Quarantine, MarkFailure> = match marked {
            Ok(()) => BTreeMap::new(),
            Err(e) => objects.into_iter().map(|o| (o, e)).collect(),
        };
        let (unwritten, mapped) = mapped.into_iter().partition(|(_, objects)| {
            objects
                .as_ref()
                .is_some_and(|o| o.iter().any(|o| failed.contains_key(o)))
        });
        let full = full
            && !overflow
                .iter()
                .filter_map(Mark::durable)
                .any(|o| failed.contains_key(&o));
        let mut evidence = self.evidence();
        evidence.unwritten(begun, unwritten);
        evidence.mapped(full, begun, mapped);
        failed
    }

    /// Returns how many damaged pages this open has walked the objects for.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn walked(&self) -> u64 {
        self.evidence().walked_pages()
    }

    /// Returns what the damage of `pid` was mapped to this open, `None` while it is not mapped.
    #[cfg(any(test, feature = "testing"))]
    pub fn mapped_to(&self, pid: Pid) -> Option<BTreeSet<Quarantine>> {
        self.evidence().mapped_to(pid)
    }

    /// Returns what the damage of `pid` marks this open, durably or only in memory, `None` while
    /// no mapping has set its marks.
    pub fn marked_to(&self, pid: Pid) -> Option<BTreeSet<Quarantine>> {
        self.evidence().marked_to(pid)
    }

    /// Returns the page listing the damage recorded, `Pid(0)` while the file has none.
    pub fn damage_list_page(&self) -> Pid {
        self.evidence().list_page()
    }

    /// Record that the commit log settles the page `refusal` refused from the log. Call before the
    /// page's rewrite.
    ///
    /// Panic if `refusal` is not a lost write.
    pub(super) fn record_settled(&self, _: &Settling, refusal: PageError) {
        let Damage::Stale { expected, found } = refusal.damage else {
            panic!("only a status page that lost a write is settled");
        };
        let damage = Damage::Settled { expected, found };
        self.append().record_damage(refusal.pid, damage);
    }

    /// Allocate and format an empty list page. Returns the page.
    fn format_damage_list(&self) -> Result<Pid, PageError> {
        let mut new = self.reserve();
        let pid = new.page(FORMAT, PageKind::DamageList, 0)?;
        self.update_with(new, &[pid], |p| encode(p[0], &Recorded::default()))?;
        Ok(pid)
    }

    /// Give a new file its empty list page, recording from now on.
    pub(super) fn create_damage_list(&self) -> Result<(), PageError> {
        let pid = self.format_damage_list()?;
        self.evidence().create_list(pid);
        Ok(())
    }

    /// Read the list page into memory, then what replay met past it and the log findings the
    /// header holds, during `opening`. Create the page when the file has none and is not
    /// quarantined whole or unarmed. Map a damaged list page as the open, which quarantines the
    /// database; keep an unreadable one as why the open is unarmed.
    ///
    /// Fail if the page cannot be created.
    pub(super) fn load_damage_list(&self, opening: &Opening) -> Result<(), PageError> {
        let (header_log, header_full) =
            self.read_header(|h| (h.log_damage.clone(), h.log_damage_full));
        let mut list = self.damage_list_page();
        let base = if list != Pid(0) {
            self.read_decoded(list, |p| decode(p).ok_or(Shape::Frame))
                .inspect_err(|e| {
                    self.refuse_list();
                    if e.damage == Damage::Unreadable {
                        self.keep_unarmed(Unarmed::Page(*e));
                    } else {
                        self.map_open_fault(*e, Holder::DamageList, opening);
                    }
                })
                .ok()
        } else if self.withholds() {
            None
        } else {
            list = self.format_damage_list()?;
            Some(Recorded::default())
        };
        self.evidence()
            .load_list(base, list, header_log, header_full);
        Ok(())
    }

    /// Stop folding into the list page, which a read refused, marking nothing.
    fn refuse_list(&self) {
        self.evidence().drop_list();
    }

    /// Record every page recovery and the open refused, and log the records from now on, unless
    /// the file is quarantined whole.
    pub(super) fn start_recording(&self) {
        self.append().start_recording();
    }

    /// Returns the list page when a checkpoint is to fold the records into it: once recovery has
    /// ended, while the page serves and the records differ from it or another checkpoint's fold of
    /// them has not logged its change of the page.
    pub fn to_fold(&self) -> Option<Pid> {
        self.evidence().to_fold()
    }

    /// Returns the latch on the list page when [`Pager::to_fold`] names it. A list page the
    /// device cannot read is replaced by a new empty one, which the next fold writes every record
    /// to, unless the file is quarantined whole. A list page refused for its damage, or one no
    /// new page replaces, takes no fold from then on.
    pub(super) fn list_to_fold(&self) -> Option<PageExclusive<'_, R>> {
        let pid = self.to_fold()?;
        match self.exclusive(pid) {
            Ok(g) => Some(g),
            Err(e) if e.pid == pid && e.damage == Damage::Unreadable && !self.withholds() => {
                self.move_damage_list(pid);
                None
            }
            Err(_) => {
                self.refuse_list();
                None
            }
        }
    }

    /// Format a new list page to take the records of `from`, reserving it under the move begun
    /// before its allocation commits, from a bitmap group whose bitmap page the device can read.
    fn move_damage_list(&self, from: Pid) {
        let mut new = self.reserve().past_unreadable();
        let Ok(to) = new.page(FORMAT, PageKind::DamageList, 0) else {
            return self.refuse_list();
        };
        if !self.evidence().begin_move(from, to) {
            return;
        }
        let formatted = self.update_with(new, &[to], |p| encode(p[0], &Recorded::default()));
        self.evidence().end_move(formatted.is_ok());
    }

    /// Free `old`, the list page a move replaced, unless another free of it runs or ended. A
    /// failed free leaves it to the next checkpoint.
    ///
    /// Precondition: a header naming the page that replaced `old` is durable.
    pub(super) fn free_replaced(&self, old: Pid) {
        if !self.evidence().claim_replaced(old) {
            return;
        }
        let freed = self.free(old).is_ok();
        self.evidence().replaced_freed(freed);
    }

    /// Write `r` to the list page under `g`, logging nothing when it holds `r` already.
    pub(super) fn fold_records(g: &mut PageExclusive<'_, R>, r: &Recorded) {
        g.update(|p| encode(p, r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::error::Undecoded;
    use crate::storage::page::FIRST_EDITABLE;

    const STORAGE: &str = include_str!("../../../../docs/design/storage.md");
    const PID: Pid = Pid(7);
    const SECOND: Lsn = Lsn(9);

    /// Returns the cells of each row of the first table in storage.md after `intro`.
    fn table(intro: &str) -> Vec<Vec<&'static str>> {
        let at = STORAGE.find(intro).expect("storage.md states the table");
        STORAGE[at..]
            .lines()
            .skip_while(|l| !l.starts_with('|'))
            .skip(2)
            .take_while(|l| l.starts_with('|'))
            .map(|l| {
                let cells = l.trim_matches('|').split('|');
                cells.map(|c| c.trim().trim_matches('`')).collect()
            })
            .collect()
    }

    fn shape(name: &str) -> Shape {
        match name {
            "Blank" => Shape::Blank,
            "Kind" => Shape::Kind,
            "Owner" => Shape::Owner,
            "Frame" => Shape::Frame,
            "Format" => Shape::Format,
            "Row(Tag)" => Shape::Row(Undecoded::Tag),
            "Row(Cut)" => Shape::Row(Undecoded::Cut),
            "Row(Trailing)" => Shape::Row(Undecoded::Trailing),
            "Row(Text)" => Shape::Row(Undecoded::Text),
            "Row(Pointer)" => Shape::Row(Undecoded::Pointer),
            "Row(Domain)" => Shape::Row(Undecoded::Domain),
            "Stray" => Shape::Stray,
            _ => panic!("storage.md names no shape {name}"),
        }
    }

    /// Returns what a list of one entry of the damage storage.md names `name` holds, its first
    /// LSN `first`, `None` when it reads as damaged.
    fn listed(name: &str, first: Lsn, shapes: &BTreeMap<u64, Shape>) -> Option<Recorded> {
        let page = |damage| Recorded {
            pages: BTreeMap::from([(PID, damage)]),
            ..Recorded::default()
        };
        Some(match name {
            "Checksum" => page(Damage::Checksum),
            "Stale" => page(Damage::Stale {
                expected: first,
                found: SECOND,
            }),
            "LogUnproven" => page(Damage::LogUnproven { at: first }),
            "Settled" => page(Damage::Settled {
                expected: first,
                found: SECOND,
            }),
            "Shape" => page(Damage::Shape(*shapes.get(&first.0)?)),
            _ if name.starts_with("a stale log block") => Recorded {
                log: BTreeSet::from([LogFinding {
                    lsn: first,
                    problem: LogProblem::Stale,
                }]),
                ..Recorded::default()
            },
            _ => panic!("storage.md names no damage {name}"),
        })
    }

    /// Returns a list page holding one entry of `kind` naming `PID`.
    fn list(kind: u8, first: Lsn) -> Vec<u8> {
        let mut page = vec![0; 4096];
        let header = page::header_edit(FORMAT, PageKind::DamageList, 0, 0);
        page[FIRST_EDITABLE..HEADER_LEN].copy_from_slice(&header);
        page[COUNT..COUNT + 4].copy_from_slice(&1u32.to_le_bytes());
        let head = u64::from(kind) << KIND_SHIFT | PID.0;
        for (i, word) in [head, first.0, SECOND.0].into_iter().enumerate() {
            let at = ENTRIES + 8 * i;
            page[at..at + 8].copy_from_slice(&word.to_le_bytes());
        }
        page
    }

    #[test]
    fn every_kind_byte_decodes_as_storage_md_states_or_reads_the_list_as_damaged() {
        let kinds = table("The kinds of an entry, and of a damage record in the log:");
        let shapes: BTreeMap<u64, Shape> = table("The codes of the shapes:")
            .iter()
            .map(|row| (row[0].parse().expect("a shape code"), shape(row[1])))
            .collect();
        assert_eq!(shapes.len(), 12, "storage.md lists every shape");
        let mut met = BTreeSet::new();
        for kind in 0..=u8::MAX {
            let row = kinds.iter().find(|row| row[0] == kind.to_string());
            for first in (0..=u64::from(u8::MAX)).chain([u64::MAX]).map(Lsn) {
                let expected = row.and_then(|row| listed(row[1], first, &shapes));
                assert_eq!(
                    decode(&list(kind, first)),
                    expected,
                    "kind {kind}, {first:?}"
                );
                if expected.is_some() {
                    met.insert(kind);
                }
            }
        }
        let stated: BTreeSet<u8> = kinds.iter().map(|row| row[0].parse().unwrap()).collect();
        assert_eq!(met, stated, "each kind storage.md states decodes");
        assert_eq!(stated.len(), 6, "storage.md lists every kind");
    }
}
