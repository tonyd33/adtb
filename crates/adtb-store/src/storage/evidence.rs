//! What the pager knows of each page beyond its bytes: the LSN a copy read from the file must
//! reach, whether the page is refused and why, the damage recorded of it, in the log or held in
//! memory, and what that damage was mapped to this open.

use crate::runtime::{AlignedBuf, Runtime};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::marker::PhantomData;

use super::arming::{Arming, Unarmed, Uncheckable};
use super::block::{LogFinding, LogImage, LogProblem, LogSource, Mode, scan};
use super::damage_log::ListMove;
use super::damage_log::Recorded;
use super::error::Damage;
use super::log::Log;
use super::page::{self, Verdict};
use super::pager::{Appending, Held, PageError, Pager, Wrote};
use super::policy::{Fault, Pageless};
use super::quarantine::Quarantine;
use super::record::Record;
use super::recovery::Replaying;
use super::verify::{LogReading, RetainedLog};
use super::{Lsn, Pid};

/// What a page read in from the file is checked against.
#[derive(Debug)]
enum Gate {
    /// Recovery is replaying the log; no page has an expected LSN until it ends.
    Recovering,
    Armed(Expected),
    /// The open could not read the retained log: no page is checked.
    Off,
}

/// The LSN a file's copy of a page must have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// The LSN of the page's last record.
    Exact(Lsn),
    /// A least LSN: the page's entry in the page LSN map, or its last record in a log with a gap.
    AtLeast(Lsn),
}

impl Expect {
    fn lsn(self) -> Lsn {
        match self {
            Expect::Exact(l) | Expect::AtLeast(l) => l,
        }
    }
}

/// The LSN each page must have when read in, and what the retained log proved at the open.
#[derive(Debug)]
struct Expected {
    /// The page LSN map's entry of each page, by pid, zero for none.
    folded: Vec<Lsn>,
    /// Each page whose last record is past its folded entry, with that record's LSN.
    logged: HashMap<Pid, Expect>,
    /// Whether the open read the map and a retained log with no gap to the end recovery kept.
    proven: bool,
    /// Whether a read checks the page it reads in: when `proven`, or once a dump asked for it.
    checks: bool,
    /// The LSN from which `logged` holds the last record of every page with one, when the retained
    /// log ran from at or before the end recovery kept with no gap.
    covered: Option<Lsn>,
    /// Whether the retained log ran from its start with no gap, so every page written has a record.
    complete: bool,
}

impl Expected {
    /// Returns the expectation of a file created empty: no page has one until a record gives it.
    fn created() -> Expected {
        Expected {
            folded: Vec::new(),
            logged: HashMap::new(),
            proven: true,
            checks: true,
            covered: Some(Lsn::MIN),
            complete: true,
        }
    }

    fn get(&self, pid: Pid) -> Option<Expect> {
        if let Some(&logged) = self.logged.get(&pid) {
            return Some(logged);
        }
        let folded = self.folded.get(pid.get() as usize).copied();
        folded.filter(|&l| l > Lsn::MIN).map(Expect::AtLeast)
    }

    fn end(&self) -> u64 {
        let folded = self
            .folded
            .iter()
            .rposition(|&l| l > Lsn::MIN)
            .map_or(0, |i| i + 1);
        let logged = self.logged.keys().map(|p| p.get() + 1).max().unwrap_or(0);
        (folded as u64).max(logged)
    }

    /// Fold `last`, each page's last record in the log being recycled, into the folded entries,
    /// dropping each logged LSN no later than its page's entry, and move `covered` past the latest
    /// record folded.
    fn absorb<'a>(&mut self, last: impl Iterator<Item = (&'a Pid, &'a Lsn)>) {
        let mut latest = None;
        for (&pid, &lsn) in last {
            latest = latest.max(Some(lsn));
            let at = pid.get() as usize;
            if self.folded.len() <= at {
                self.folded.resize(at + 1, Lsn::MIN);
            }
            self.folded[at] = self.folded[at].max(lsn);
            if self
                .logged
                .get(&pid)
                .is_some_and(|l| l.lsn() <= self.folded[at])
            {
                self.logged.remove(&pid);
            }
        }
        if let (Some(covered), Some(latest)) = (&mut self.covered, latest) {
            *covered = (*covered).max(latest.next());
        }
    }

    /// Raise `pid`'s expected LSN to `expect`, from its latest record.
    fn raise(&mut self, pid: Pid, expect: Expect) {
        if self
            .folded
            .get(pid.get() as usize)
            .is_none_or(|&f| f < expect.lsn())
        {
            self.logged.insert(pid, expect);
        }
    }

    /// Returns the judgement of a copy of `pid` at `found`, neither unreadable, failing its
    /// checksum nor past the log's end.
    fn judge(&self, found: Lsn, pid: Pid) -> Judged {
        let expect = self.get(pid);
        if let Some(behind) = expect.and_then(|x| behind(found, x.lsn())) {
            return behind;
        }
        if found == Lsn::MIN {
            return Judged::Sound;
        }
        let last = match expect {
            Some(Expect::Exact(last)) => Some(last),
            Some(Expect::AtLeast(_)) | None => None,
        };
        let unlogged = match self.covered {
            Some(c) if found >= c && last.is_none_or(|l| found > l) => Some(c),
            _ => last.filter(|&l| found > l),
        };
        match (unlogged, expect) {
            (Some(at), _) => Judged::Unlogged(Damage::Stale {
                expected: at,
                found,
            }),
            (None, None) if self.complete => Judged::Orphan,
            _ => Judged::Sound,
        }
    }
}

/// A record that changes the damage recorded of its page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Met {
    Damaged(Damage),
    /// A full-page image, which drops all damage but [`Damage::Settled`].
    Image,
    /// The first record of a page allocated or overwritten unread, which drops all damage.
    Start,
    Freed,
}

/// Returns whether `recorded`, the damage recorded of a page, is the settle of `refused`: a
/// settled status page found stale at the LSNs it was settled at.
fn settled_as(recorded: Option<Damage>, refused: Damage) -> bool {
    let Damage::Stale { expected, found } = refused else {
        return false;
    };
    recorded == Some(Damage::Settled { expected, found })
}

/// Apply what `met` does to `recorded`, the damage recorded of a page. Returns whether that
/// changes it.
pub(super) fn meet_recorded(recorded: &mut Option<Damage>, met: Met) -> bool {
    match met {
        Met::Damaged(damage) => recorded.replace(damage) != Some(damage),
        Met::Image if matches!(recorded, Some(Damage::Settled { .. })) => false,
        Met::Image | Met::Start | Met::Freed => recorded.take().is_some(),
    }
}

/// The right to set, lift or set again the refusal of a page, borrowed from the page's latch, so
/// the latch is held wherever a refusal changes. Replay changes refusals under the `Replaying`
/// witness instead.
pub(super) struct Refusal<'a>(Pid, PhantomData<&'a ()>);

impl<'a> Refusal<'a> {
    /// Returns the refusal of the page under `latch`.
    pub(super) fn of<R: Runtime>(latch: &'a Held<'_, R>) -> Refusal<'a> {
        Refusal(latch.pid(), PhantomData)
    }

    pub(super) fn pid(&self) -> Pid {
        self.0
    }
}

#[cfg(test)]
pub(super) fn refusal_for_test(pid: Pid) -> Refusal<'static> {
    Refusal(pid, PhantomData)
}

/// The generation of an incarnation of a page, telling one from another within the open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Generation(u64);

/// A damage record not mapped this open: its page, its damage and the incarnation it is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Pending {
    pid: Pid,
    damage: Damage,
    of: Generation,
}

impl Pending {
    pub(super) fn pid(&self) -> Pid {
        self.pid
    }
}

/// A damage record and what it quarantines, `None` when its mapping is incomplete.
pub(super) type Mapping = (Pending, Option<BTreeSet<Quarantine>>);

/// What a mark is set for, judged under the lock that publishes the mark.
#[derive(Clone, Copy, Debug)]
pub(super) enum Cause {
    /// A damage record a mapping took at the epoch it began at.
    Record(Pending, Epoch),
    /// A page refused with damage its record may settle.
    Refusal(PageError),
    /// The damage list ran out of room.
    Full,
    /// The open could not read the retained log or a page LSN map page whole.
    Unarmed,
    /// A fault no refused page carries.
    Pageless(Pageless),
}

impl Cause {
    /// Returns the fault the cause is.
    pub(super) fn fault(self) -> Fault {
        match self {
            Cause::Record(pending, _) => Fault::Page(pending.damage),
            Cause::Refusal(e) => Fault::Page(e.damage),
            Cause::Full => Fault::Full,
            Cause::Unarmed => Fault::Unarmed,
            Cause::Pageless(p) => p.fault(),
        }
    }
}

/// A count of the changes of any page's damage, incarnation or retirement. A record whose page
/// changed past the epoch its mapping began at is superseded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Epoch(u64);

/// The records a mapping takes, whether a full list is unmapped, and the epoch it begins at.
pub(super) struct Begun {
    pub(super) pages: Vec<Pending>,
    pub(super) full: bool,
    pub(super) epoch: Epoch,
}

/// A file's copy of a page as read.
#[derive(Clone, Copy, Debug)]
pub(super) struct FileCopy {
    pub(super) lsn: Lsn,
    pub(super) verdict: Verdict,
}

/// A read of a file's copy of a page.
#[must_use]
#[derive(Debug)]
pub(super) enum JudgedRead {
    /// The device failed the read.
    Unread,
    /// The copy as read, with its judgement.
    Read(Judged, AlignedBuf),
}

impl JudgedRead {
    /// Returns why a read refuses the copy, `Unreadable` when the device failed the read.
    pub(super) fn refused(&self) -> Option<Damage> {
        match self {
            JudgedRead::Unread => Some(Damage::Unreadable),
            JudgedRead::Read(judged, _) => judged.refused(),
        }
    }
}

/// What a file's copy of a page must reach besides staying behind the log's end.
#[derive(Clone, Copy, Debug)]
pub(super) enum Against {
    /// A read's: the page's expected LSN once the open proved the map and the retained log or a
    /// dump asked for the check, and the LSN of the pool's copy the reader holds latched, if any.
    Read(Option<Lsn>),
    /// `verify`'s and scrub's: the page's expected LSN, while the database is held quarantined as
    /// well.
    Verify,
}

/// An LSN past every retained record: that a copy of a page is past and the one it carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PastLog {
    pub(super) expected: Lsn,
    pub(super) found: Lsn,
}

/// The judgement of a copy of a page.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Judged {
    Sound,
    /// The copy fails its checksum.
    Corrupt,
    /// The copy's LSN is at or past the log's end.
    Stale(Damage),
    /// The copy's LSN is below what it must reach.
    Behind(Damage),
    /// The copy's LSN is past its last record below the log's end, or at or past the end of the
    /// log recovery kept: no retained record wrote it. Its damage names the LSN it is past.
    Unlogged(Damage),
    /// The copy has an LSN, and no record of a log retained from its start wrote the page.
    Orphan,
}

impl Judged {
    /// Returns why a read of the copy refuses it. A read serves an unlogged copy or an orphan,
    /// which only `verify` and scrub report.
    pub(super) fn refused(self) -> Option<Damage> {
        match self {
            Judged::Sound | Judged::Unlogged(_) | Judged::Orphan => None,
            Judged::Corrupt => Some(Damage::Checksum),
            Judged::Stale(d) | Judged::Behind(d) => Some(d),
        }
    }

    /// Returns the LSN the copy is past, which no retained record wrote, and the LSN it carries.
    pub(super) fn unlogged(self) -> Option<PastLog> {
        match self {
            Judged::Stale(Damage::Stale { expected, found })
            | Judged::Unlogged(Damage::Stale { expected, found }) => {
                Some(PastLog { expected, found })
            }
            _ => None,
        }
    }
}

/// What replay met of page `pid`, at its LSN.
#[derive(Clone, Debug)]
pub(super) struct ReplayedAt {
    pub(super) pid: Pid,
    pub(super) met: Met,
    pub(super) at: Lsn,
}

/// What the pager holds of a page with something to say.
#[derive(Debug)]
struct PageEvidence {
    /// Why the page is never handed out.
    refusal: Option<Damage>,
    /// A page of a tree a swap replaced, until its own free.
    retired: bool,
    incarnation: Incarnation,
    /// The epoch of the last change of the damage, the incarnation or the retirement.
    changed: Epoch,
}

/// What the pager holds of the current incarnation of a page. A chain start or a free replaces
/// it whole.
#[derive(Debug)]
struct Incarnation {
    generation: Generation,
    life: Life,
    /// The damage held in memory only, never logged or folded: found on a file quarantined
    /// whole, on a page freed and not allocated since, or in a file's copy while the pool holds
    /// a sound one.
    held: Option<Damage>,
    mapping: MappedTo,
}

#[derive(Debug)]
enum Life {
    /// The damage recorded in the log or the list, to be folded.
    Live { recorded: Option<Damage> },
    /// Ended by a free and not started again: its damage is only ever held.
    Freed,
}

/// What the damage of an incarnation was mapped to this open.
#[derive(Debug, Default)]
struct MappedTo {
    /// The damage whose last complete mapping set its marks, with the objects it marks.
    marked: Option<(Damage, Marked)>,
    /// The damage whose last mapping was incomplete.
    incomplete: Option<Damage>,
}

#[derive(Debug)]
enum Marked {
    Durably(BTreeSet<Quarantine>),
    /// Set only in memory, leaving the record unmapped.
    InMemory(BTreeSet<Quarantine>),
}

impl Marked {
    fn objects(&self) -> &BTreeSet<Quarantine> {
        match self {
            Marked::Durably(objects) | Marked::InMemory(objects) => objects,
        }
    }
}

impl MappedTo {
    fn is_empty(&self) -> bool {
        self.marked.is_none() && self.incomplete.is_none()
    }

    /// Returns the objects `damage` marks durably.
    fn durably(&self, damage: Damage) -> Option<&BTreeSet<Quarantine>> {
        match &self.marked {
            Some((d, Marked::Durably(objects))) if *d == damage => Some(objects),
            _ => None,
        }
    }

    /// Returns the objects `damage` marks, durably or only in memory.
    fn marks(&self, damage: Damage) -> Option<&BTreeSet<Quarantine>> {
        let (d, marked) = self.marked.as_ref()?;
        (*d == damage).then(|| marked.objects())
    }
}

impl Incarnation {
    fn new(generation: Generation, life: Life) -> Incarnation {
        Incarnation {
            generation,
            life,
            held: None,
            mapping: MappedTo::default(),
        }
    }

    fn recorded(&self) -> Option<Damage> {
        match self.life {
            Life::Live { recorded } => recorded,
            Life::Freed => None,
        }
    }

    fn is_freed(&self) -> bool {
        matches!(self.life, Life::Freed)
    }
}

impl PageEvidence {
    fn new(generation: Generation) -> PageEvidence {
        PageEvidence {
            refusal: None,
            retired: false,
            incarnation: Incarnation::new(generation, Life::Live { recorded: None }),
            changed: Epoch(0),
        }
    }

    fn is_empty(&self) -> bool {
        let i = &self.incarnation;
        matches!(i.life, Life::Live { recorded: None })
            && self.refusal.is_none()
            && i.held.is_none()
            && i.mapping.is_empty()
            && !self.retired
    }

    fn damage(&self) -> Option<Damage> {
        self.incarnation.held.or(self.incarnation.recorded())
    }

    /// Returns the damage not mapped this open. A settled page maps to nothing, so it is never
    /// unmapped. `retried` false leaves it out when its last mapping was incomplete.
    fn unmapped(&self, retried: bool) -> Option<Damage> {
        let d = self.damage()?;
        let mapping = &self.incarnation.mapping;
        let unmapped = !matches!(d, Damage::Settled { .. })
            && mapping.durably(d).is_none()
            && (retried || mapping.incomplete != Some(d));
        unmapped.then_some(d)
    }
}

#[path = "evidence_tally.rs"]
mod tally;

use self::tally::Tally;
pub(super) use self::tally::Unmapped;

/// The evidence of every page, under the meta lock.
///
/// Invariants:
///
/// - A page has an entry only while it has something to say or its last record this open logged
///   or replayed is a free.
/// - No two incarnations of a page share a generation.
/// - An entry with no damage recorded or held has no mapping and no detecting thread.
/// - `tally` counts the entries whose damage is unmapped. Only `update` changes an entry.
#[derive(Debug)]
pub(super) struct Evidence {
    pages: BTreeMap<Pid, PageEvidence>,
    gate: Gate,
    /// Why the gate is not armed for this open, once an arm failed.
    unarmed: Option<Unarmed>,
    /// What the retained log said of every page when the gate was last armed, until a scrub
    /// takes it.
    armed_log: Option<RetainedLog>,
    /// The end of the log recovery kept when the pager opened, or zero for a pager created empty.
    recovered: Lsn,
    /// Whether a detection logs its record. Off until the open's recovery ends.
    logging: bool,
    /// The list page the file header names, `Pid::NONE` while the file has none.
    named: Pid,
    /// The list page, while a checkpoint may write it.
    list: Option<Pid>,
    /// The move of the records to a new list page, and the page it replaced until freed.
    moving: ListMove,
    /// What replay met from the redo LSN it started from, in log order, each at its LSN.
    replayed: Vec<ReplayedAt>,
    /// Whether the records differ from what the list page holds.
    unfolded: bool,
    /// The LSN of the first record logged since the last fold that changes the records, `None`
    /// while none has.
    unfolded_from: Option<Lsn>,
    /// The LSN `unfolded_from` held when a fold took the records, until that fold's change of the
    /// list page is logged.
    folding: Option<Lsn>,
    /// Whether the open found no list page to read, or read it with no check of its LSN.
    list_unread: bool,
    /// What replay met, while neither the open nor a dump has read the list page the header names.
    missing: Option<Vec<ReplayedAt>>,
    /// Stale blocks recovery found past the end of the log.
    log: BTreeSet<LogFinding>,
    /// The entries holding unmapped damage, and whether the list ran out of room, so the whole
    /// file counts as damaged.
    tally: Tally,
    /// The last generation an incarnation took.
    generation: u64,
    /// The last change of any page's damage or incarnation.
    epoch: Epoch,
    /// How many damaged pages this open has walked the objects for.
    walked: u64,
    /// The pages read for use with no check of their LSN, since recovery left the gate unproven.
    unchecked: BTreeSet<Pid>,
    /// The pages whose last read from the file the device failed.
    unread: BTreeSet<Pid>,
    /// The refused pages a read or latch has met this open.
    #[cfg(any(test, feature = "testing"))]
    met: BTreeSet<Pid>,
}

impl Evidence {
    /// Returns the evidence of a file whose header names the list page `named`, recovering.
    pub(super) fn new(named: Pid) -> Evidence {
        Evidence {
            pages: BTreeMap::new(),
            gate: Gate::Recovering,
            unarmed: None,
            armed_log: None,
            recovered: Lsn::MIN,
            logging: false,
            named,
            list: None,
            moving: ListMove::default(),
            replayed: Vec::new(),
            unfolded: false,
            unfolded_from: None,
            list_unread: false,
            missing: None,
            folding: None,
            log: BTreeSet::new(),
            tally: Tally::new(),
            generation: 0,
            epoch: Epoch(0),
            walked: 0,
            unchecked: BTreeSet::new(),
            unread: BTreeSet::new(),
            #[cfg(any(test, feature = "testing"))]
            met: BTreeSet::new(),
        }
    }

    /// Returns what the retained log said of every page when the gate was last armed, once.
    pub(super) fn take_armed_log(&mut self) -> Option<RetainedLog> {
        self.armed_log.take()
    }

    /// Returns the flag of whether a record is unmapped, read without the meta lock.
    pub(super) fn unmapped_flag(&self) -> Unmapped {
        self.tally.flag()
    }

    /// Apply `f` to the evidence of `pid`, drop its mapping once it has no damage and the entry
    /// once it says nothing, and set the unmapped count and flag. An entry made here takes the next
    /// generation. A change of the damage, the incarnation or the retirement takes the next epoch.
    fn update<T>(&mut self, pid: Pid, f: impl FnOnce(&mut PageEvidence) -> T) -> T {
        let generation = &mut self.generation;
        let p = self.pages.entry(pid).or_insert_with(|| {
            *generation += 1;
            PageEvidence::new(Generation(*generation))
        });
        let before = p.unmapped(true).is_some();
        let identity = |p: &PageEvidence| {
            let i = &p.incarnation;
            (p.damage(), i.generation, i.is_freed(), p.retired)
        };
        let was = identity(p);
        let out = f(p);
        if identity(p) != was {
            self.epoch.0 += 1;
            p.changed = self.epoch;
        }
        if p.damage().is_none() {
            p.incarnation.mapping = MappedTo::default();
        }
        let after = p.unmapped(true).is_some();
        if p.is_empty() {
            self.pages.remove(&pid);
        }
        self.tally.changed(before, after);
        out
    }

    /// Record `damage` of `pid` and log it, unless recovery has not ended or `whole` says the
    /// file is quarantined whole, which keeps it in memory. Returns the log's end after the record.
    ///
    /// A settled page found stale at the LSNs it was settled at keeps its record: the settle's
    /// rewrite continues the page's chain from the stale copy. Damage of a page freed and not
    /// allocated since is held in memory, mapped this open and never logged; the page's next
    /// chain start drops it.
    fn detect(&mut self, log: &mut Log, pid: Pid, damage: Damage, whole: bool) -> Option<Lsn> {
        if damage == Damage::Unreadable || !self.logging {
            return None;
        }
        if settled_as(self.damage(pid), damage) {
            return None;
        }
        if whole {
            self.update(pid, |p| p.incarnation.held = Some(damage));
            return None;
        }
        let changed = self.take_damage(pid, damage)?;
        let at = log.append(&Record::Damaged { pid, damage });
        self.unfold_at(changed, at);
        Some(log.next_lsn())
    }

    /// Note that `met`, a record of `pid`, ends or starts an incarnation of the page: replace the
    /// one it ends whole. Returns whether that drops damage recorded.
    fn bound(&mut self, pid: Pid, met: Met) -> bool {
        let life = match met {
            Met::Freed => Life::Freed,
            Met::Start if self.pages.contains_key(&pid) => Life::Live { recorded: None },
            Met::Start | Met::Damaged(_) | Met::Image => return false,
        };
        self.generation += 1;
        let next = Incarnation::new(Generation(self.generation), life);
        self.update(pid, |p| {
            if next.is_freed() {
                p.retired = false;
            }
            std::mem::replace(&mut p.incarnation, next)
                .recorded()
                .is_some()
        })
    }

    /// Take `damage` of `pid` into its incarnation: recorded, to be folded and logged, when it is
    /// live, held when it is freed. Returns whether it is recorded, with whether that changes what
    /// is to be folded.
    fn take_damage(&mut self, pid: Pid, damage: Damage) -> Option<bool> {
        let taken = self.update(pid, |p| {
            let i = &mut p.incarnation;
            i.held = None;
            match &mut i.life {
                Life::Live { recorded } => Some(meet_recorded(recorded, Met::Damaged(damage))),
                Life::Freed => {
                    i.held = Some(damage);
                    None
                }
            }
        });
        self.unfolded |= taken == Some(true);
        taken
    }

    fn is_freed(&self, pid: Pid) -> bool {
        let p = self.pages.get(&pid);
        p.is_some_and(|p| p.incarnation.is_freed())
    }

    /// Apply what `met` does to the damage recorded of `pid`, to be folded, and to what is held of
    /// it. Returns whether that changes what is to be folded.
    fn meet(&mut self, pid: Pid, met: Met) -> bool {
        let changed = match met {
            Met::Damaged(damage) => return self.take_damage(pid, damage).unwrap_or(false),
            Met::Freed | Met::Start => self.bound(pid, met),
            Met::Image if !self.pages.contains_key(&pid) => false,
            Met::Image => self.update(pid, |p| {
                let i = &mut p.incarnation;
                if !matches!(i.held, Some(Damage::Settled { .. })) {
                    i.held = None;
                }
                match &mut i.life {
                    Life::Live { recorded } => meet_recorded(recorded, met),
                    Life::Freed => false,
                }
            }),
        };
        self.unfolded |= changed;
        changed
    }

    /// Refuse the page `refusal` names as `damage` from now on and record it, unless it is refused
    /// as `damage` already. Returns the end of the damage record logged, `None` when none is.
    pub(super) fn refuse(
        &mut self,
        _: &Appending,
        log: &mut Log,
        refusal: &Refusal<'_>,
        damage: Damage,
        whole: bool,
    ) -> Option<Lsn> {
        let pid = refusal.pid();
        let fresh = self.update(pid, |p| p.refusal.replace(damage) != Some(damage));
        if fresh {
            self.detect(log, pid, damage, whole)
        } else {
            None
        }
    }

    /// Record `damage` of `pid` without refusing it, logging it unless recovery has not ended or
    /// `whole` says the file is quarantined whole. Returns the log's end after the record.
    pub(super) fn record(
        &mut self,
        _: &Appending,
        log: &mut Log,
        pid: Pid,
        damage: Damage,
        whole: bool,
    ) -> Option<Lsn> {
        self.detect(log, pid, damage, whole)
    }

    /// Record every page refused so far, and log the records from now on.
    pub(super) fn start_recording(&mut self, _: &Appending, log: &mut Log, whole: bool) {
        self.logging = true;
        for (pid, damage) in self.refusals() {
            self.detect(log, pid, damage, whole);
        }
    }

    /// Raise the expected LSN of `pid` to `lsn`, the LSN of its record just logged, and apply
    /// `met` when that record is a full image.
    pub(super) fn logged_page(&mut self, _: &Appending, pid: Pid, lsn: Lsn, met: Option<Met>) {
        if let Gate::Armed(e) = &mut self.gate {
            e.raise(pid, Expect::Exact(lsn));
        }
        if let Some(met) = met {
            let changed = self.meet(pid, met);
            self.unfold_at(changed, lsn);
        }
    }

    /// End the incarnation of `pid`, which a batch frees, with its damage recorded, and log the
    /// free in the batch unless recovery has not ended or `whole` says the file is quarantined
    /// whole. End a refusal as stale, the ended incarnation's lost write, and hold any other but
    /// an unreadable one as the damage of the free copy, mapped to nothing. Returns the LSN of the
    /// record logged.
    pub(super) fn free(
        &mut self,
        _: &Appending,
        log: &mut Log,
        pid: Pid,
        whole: bool,
    ) -> Option<Lsn> {
        let changed = self.meet(pid, Met::Freed);
        self.update(pid, |p| match p.refusal {
            Some(Damage::Stale { .. }) => p.refusal = None,
            Some(Damage::Unreadable) | None => {}
            Some(damage) => {
                let i = &mut p.incarnation;
                i.held = Some(damage);
                i.mapping.marked = Some((damage, Marked::Durably(BTreeSet::new())));
            }
        });
        let at = (self.logging && !whole).then(|| log.append(&Record::Freed { pid }));
        if let Some(at) = at {
            self.unfold_at(changed, at);
        }
        at
    }

    /// Note the record logged at `at` as unfolded when it `changed` the records, or may have
    /// changed what the unread list page holds.
    fn unfold_at(&mut self, changed: bool, at: Lsn) {
        if (changed || self.list_unread) && self.unfolded_from.is_none() {
            self.unfolded_from = Some(at);
        }
    }

    /// Returns the least LSN a checkpoint's redo LSN may take: that of the first record logged
    /// since the last logged fold that changes the records.
    pub(super) fn redo_bound(&self) -> Option<Lsn> {
        self.unfolded_from.into_iter().chain(self.folding).min()
    }

    /// Note that the change of the list page the last fold took is logged.
    pub(super) fn fold_logged(&mut self) {
        self.folding = None;
    }

    /// Drop the damage held of the page `wrote` wrote, but a settle, now the page is written out
    /// over the file's copy.
    pub(super) fn written_out(&mut self, wrote: &Wrote) {
        let pid = wrote.pid();
        let held = |p: &PageEvidence| p.incarnation.held;
        if self.pages.get(&pid).and_then(held).is_some() {
            self.update(pid, |p| {
                if !matches!(held(p), Some(Damage::Settled { .. })) {
                    p.incarnation.held = None;
                }
            });
        }
    }

    /// Hold `damage` of `pid` in memory, unlogged, leaving its refusal as it is: for a file's copy
    /// that fails while the pool holds a sound one. The hold ends at the page's next write-out, and
    /// lasts the open when the page is never written out.
    pub(super) fn hold(&mut self, pid: Pid, damage: Damage) {
        if damage != Damage::Unreadable {
            self.update(pid, |p| p.incarnation.held = Some(damage));
        }
    }

    /// Stop refusing the page `refusal` names. Returns its refusal.
    pub(super) fn unrefuse(&mut self, refusal: &Refusal<'_>) -> Option<Damage> {
        self.lift(refusal.pid())
    }

    /// Stop refusing `pid`, whose replayed record starts a chain.
    pub(super) fn replay_start(&mut self, _: &Replaying, pid: Pid) {
        self.lift(pid);
    }

    fn lift(&mut self, pid: Pid) -> Option<Damage> {
        if !self.pages.contains_key(&pid) {
            return None;
        }
        self.update(pid, |p| p.refusal.take())
    }

    /// Refuse the page `refusal` names as `damage` again, undoing a latch that stopped refusing it.
    pub(super) fn restore(&mut self, refusal: &Refusal<'_>, damage: Damage) {
        self.update(refusal.pid(), |p| p.refusal = Some(damage));
    }

    /// Set the end of the log recovery kept.
    pub(super) fn recovered_to(&mut self, _: &Replaying, end: Lsn) {
        self.recovered = end;
    }

    /// Note `met`, a record of `pid` replay met at `at`, to be applied to the list once it is read.
    ///
    /// Precondition: replay starts at or below the first record logged since the list's last
    /// logged fold that changed the records.
    pub(super) fn replay_met(&mut self, _: &Replaying, pid: Pid, met: Met, at: Lsn) {
        self.bound(pid, met);
        self.replayed.push(ReplayedAt { pid, met, at });
    }

    /// Arm the gate of a file created empty: no page has an expected LSN until a record gives one.
    pub(super) fn arm_created(&mut self) {
        self.gate = Gate::Armed(Expected::created());
    }

    /// Arm the gate as an open that read `folded` from the map and `logged` from the retained log,
    /// a record at or before `gap` as a least LSN, with `covered` the end recovery kept when the
    /// log ran to it with no gap, `complete` when from its start.
    #[cfg(test)]
    pub(super) fn arm_for_test(
        &mut self,
        folded: Vec<Lsn>,
        logged: &[(Pid, Lsn)],
        gap: Option<Lsn>,
        covered: Option<Lsn>,
        complete: bool,
    ) {
        let mut expected = Expected {
            folded,
            logged: HashMap::new(),
            proven: covered.is_some(),
            checks: covered.is_some(),
            covered,
            complete,
        };
        for &(pid, lsn) in logged {
            expected.raise(pid, read_past(gap, lsn));
        }
        self.gate = Gate::Armed(expected);
    }

    /// Raise the folded expected LSN of each page of `last` below `end` to its LSN, dropping the
    /// later LSN of a page when it is no longer later.
    pub(super) fn absorb_folded(&mut self, last: &BTreeMap<Pid, Lsn>, end: u64) {
        if let Gate::Armed(e) = &mut self.gate {
            e.absorb(last.range(..Pid::from_raw(end)));
        }
    }

    /// Serve `list` as the list page of a new file, recording from now on.
    pub(super) fn create_list(&mut self, list: Pid) {
        self.named = list;
        self.list = Some(list);
        self.logging = true;
    }

    /// Stop folding into the list page.
    pub(super) fn drop_list(&mut self) {
        self.list = None;
    }

    /// Fold into no page while `to`, reserved, is formatted to replace the list page `from`.
    /// Returns whether `from` served and no other move is under way.
    pub(super) fn begin_move(&mut self, from: Pid, to: Pid) -> bool {
        if self.list != Some(from) || !self.moving.begin(from, to) {
            return false;
        }
        self.list = None;
        true
    }

    /// End the move begun: name and serve its new page, every record to fold into it, when
    /// `formatted`, and fold into no page when not.
    pub(super) fn end_move(&mut self, formatted: bool) {
        if let Some(to) = self.moving.end(formatted) {
            self.named = to;
            self.list = Some(to);
            self.unfolded = true;
        }
    }

    /// Start the free of `old`. Returns whether it is the replaced page, the move over and no
    /// other free of it running.
    pub(super) fn claim_replaced(&mut self, old: Pid) -> bool {
        self.moving.claim(old)
    }

    /// End the free of the replaced page, dropping it when it `freed`.
    pub(super) fn replaced_freed(&mut self, freed: bool) {
        self.moving.freed(freed);
    }

    /// Returns the list page a move replaced once the move has ended, until a free of it starts.
    pub(super) fn replaced(&self) -> Option<Pid> {
        self.moving.settled()
    }

    /// Returns the list page the header names, a page formatted to replace it and the page a
    /// move replaced until its free commits.
    pub(super) fn list_pages(&self) -> Vec<Pid> {
        std::iter::once(self.named)
            .chain(self.moving.pages())
            .collect()
    }

    /// Take `base`, the list page's records, `None` when the page does not serve, then what replay
    /// met past it and `header_log` and `header_full`, the log findings the file header holds, as
    /// the records. Name `list` as the list page, and serve it when `base` is given and the
    /// open proved the map and the log.
    pub(super) fn load_list(
        &mut self,
        base: Option<Recorded>,
        list: Pid,
        header_log: Vec<LogFinding>,
        header_full: bool,
    ) {
        let sound = base.is_some() && self.proven();
        self.list_unread = !sound;
        let missing = base.is_none() && list != Pid::NONE;
        let replayed = std::mem::take(&mut self.replayed);
        let mut recorded = base.unwrap_or_default();
        let mut unfolded = !header_log.is_empty() || header_full;
        for &ReplayedAt { pid, met, at } in &replayed {
            let changed = recorded.meet(pid, met);
            self.unfold_at(changed, at);
            unfolded |= changed;
        }
        self.missing = missing.then_some(replayed);
        let mut pids: BTreeSet<Pid> = self.pages.keys().copied().collect();
        pids.extend(recorded.pages.keys());
        for pid in pids {
            let damage = recorded.pages.get(&pid).copied();
            self.update(pid, |p| match &mut p.incarnation.life {
                Life::Live { recorded } => *recorded = damage,
                Life::Freed => p.incarnation.held = damage.or(p.incarnation.held),
            });
        }
        self.log = recorded.log;
        self.log.extend(header_log);
        self.tally.found_full(recorded.full || header_full);
        self.unfolded = unfolded;
        self.named = list;
        self.list = sound.then_some(list);
    }

    /// Returns the damage `listed`, the records of the list page the open could not read, holds of
    /// each page past what replay met, and take its other records. `None` once a list page was read.
    pub(super) fn missing_records(
        &mut self,
        mut listed: Recorded,
    ) -> Option<BTreeMap<Pid, Damage>> {
        for &ReplayedAt { pid, met, .. } in self.missing.as_ref()? {
            listed.meet(pid, met);
        }
        self.log.extend(listed.log);
        self.tally.overflowed(listed.full);
        Some(listed.pages)
    }

    /// Count the list page the open could not read as read, each page it records refused.
    pub(super) fn list_found(&mut self) {
        self.missing = None;
    }

    /// Returns what a fold writes, counting the list full when it holds more than `capacity`.
    pub(super) fn snapshot(&mut self, capacity: usize) -> Recorded {
        self.unfolded = false;
        self.folding = self.unfolded_from.take();
        let pages: BTreeMap<Pid, Damage> = self
            .pages
            .iter()
            .filter_map(|(&pid, p)| Some((pid, p.incarnation.recorded()?)))
            .collect();
        self.tally
            .overflowed(pages.len() + self.log.len() > capacity);
        Recorded {
            pages,
            log: self.log.clone(),
            full: self.tally.full(),
        }
    }

    /// Returns whether the record `pending` names is still current: its damage, incarnation and
    /// retirement unchanged since `begun`, the epoch its mapping began at.
    fn is_current(&self, begun: Epoch, pending: &Pending) -> bool {
        let p = self.pages.get(&pending.pid);
        p.is_some_and(|p| p.changed <= begun && p.incarnation.generation == pending.of)
    }

    /// Returns whether `cause` still stands: a record unchanged since its mapping began, a refusal
    /// its page's record does not settle, or no page.
    pub(super) fn stands(&self, cause: &Cause) -> bool {
        match *cause {
            Cause::Record(pending, begun) => self.is_current(begun, &pending),
            Cause::Refusal(e) => !settled_as(self.damage(e.pid), e.damage),
            Cause::Full | Cause::Unarmed | Cause::Pageless(_) => true,
        }
    }

    /// Enter each of `mapped` still current since `begun`, the epoch its mapping began at, and
    /// whether a full list was mapped.
    pub(super) fn mapped(&mut self, full: bool, begun: Epoch, mapped: Vec<Mapping>) {
        self.tally.mapped_full(full);
        for (pending, objects) in mapped {
            if !self.is_current(begun, &pending) {
                continue;
            }
            let Pending { pid, damage, .. } = pending;
            self.update(pid, |p| {
                let mapping = &mut p.incarnation.mapping;
                match objects {
                    Some(objects) => {
                        *mapping = MappedTo {
                            marked: Some((damage, Marked::Durably(objects))),
                            incomplete: None,
                        };
                    }
                    None => mapping.incomplete = Some(damage),
                }
            });
        }
    }

    /// Enter each of `unwritten` still current since `begun` as marked only in memory, leaving it
    /// unmapped.
    pub(super) fn unwritten(&mut self, begun: Epoch, unwritten: Vec<Mapping>) {
        for (pending, objects) in unwritten {
            if !self.is_current(begun, &pending) {
                continue;
            }
            let Pending { pid, damage, .. } = pending;
            self.update(pid, |p| {
                let marked = objects.map(|o| (damage, Marked::InMemory(o)));
                p.incarnation.mapping.marked = marked;
            });
        }
    }

    /// Hold `pids`, pages of a tree a swap replaced, as retired until each one's own free.
    pub(super) fn retire(&mut self, pids: impl IntoIterator<Item = Pid>) {
        for pid in pids {
            self.update(pid, |p| p.retired = true);
        }
    }

    /// Stop holding `pids` as retired.
    pub(super) fn unretire(&mut self, pids: &[Pid]) {
        for &pid in pids {
            if self.pages.contains_key(&pid) {
                self.update(pid, |p| p.retired = false);
            }
        }
    }

    pub(super) fn refusal(&self, pid: Pid) -> Option<Damage> {
        self.pages.get(&pid)?.refusal
    }

    /// Returns every page refused, with why.
    pub(super) fn refusals(&self) -> BTreeMap<Pid, Damage> {
        let pages = self.pages.iter();
        pages
            .filter_map(|(&pid, p)| Some((pid, p.refusal?)))
            .collect()
    }

    /// Returns the damage recorded or held of `pid`.
    pub(super) fn damage(&self, pid: Pid) -> Option<Damage> {
        self.pages.get(&pid)?.damage()
    }

    /// Returns the damage recorded and held.
    pub(super) fn all(&self) -> Recorded {
        let pages = self.pages.iter();
        Recorded {
            pages: pages
                .filter_map(|(&pid, p)| Some((pid, p.damage()?)))
                .collect(),
            log: self.log.clone(),
            full: self.tally.full(),
        }
    }

    /// Returns one past the last page refused or with damage recorded or held, 0 when none is.
    pub(super) fn end(&self) -> u64 {
        let mut pages = self.pages.iter().rev();
        let last = pages.find(|(_, p)| p.refusal.is_some() || p.damage().is_some());
        last.map_or(0, |(pid, _)| pid.get() + 1)
    }

    /// Returns each page whose damage is not mapped this open, whether a full list is not, and
    /// the epoch the mapping begins at. `retried` false leaves out each page whose last mapping of
    /// the same damage was incomplete.
    pub(super) fn begin_mapping(&self, retried: bool) -> Begun {
        let pages = self.pages.iter();
        let pages = pages.filter_map(|(&pid, p)| {
            let damage = p.unmapped(retried)?;
            let of = p.incarnation.generation;
            Some(Pending { pid, damage, of })
        });
        Begun {
            pages: pages.collect(),
            full: self.tally.full_unmapped(),
            epoch: self.epoch,
        }
    }

    /// Returns what the damage of `pid` was mapped to this open, `None` while it is not mapped.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn mapped_to(&self, pid: Pid) -> Option<BTreeSet<Quarantine>> {
        let p = self.pages.get(&pid)?;
        p.incarnation.mapping.durably(p.damage()?).cloned()
    }

    /// Returns what the damage of `pid` marks this open, durably or only in memory, `None` while
    /// no mapping has set its marks.
    pub(super) fn marked_to(&self, pid: Pid) -> Option<BTreeSet<Quarantine>> {
        let p = self.pages.get(&pid)?;
        p.incarnation.mapping.marks(p.damage()?).cloned()
    }

    /// Returns the pages held as retired, none of them freed since.
    pub(super) fn retired(&self) -> Vec<Pid> {
        let pages = self.pages.iter();
        pages
            .filter(|(_, p)| p.retired)
            .map(|(&pid, _)| pid)
            .collect()
    }

    /// Returns the list page the file header names, `Pid::NONE` while the file has none.
    pub(super) fn list_page(&self) -> Pid {
        self.named
    }

    /// Count `n` damaged pages whose objects a mapping walks.
    pub(super) fn walked(&mut self, n: usize) {
        self.walked += n as u64;
    }

    /// Returns how many damaged pages this open has walked the objects for.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn walked_pages(&self) -> u64 {
        self.walked
    }

    /// Returns the list page while the records are to be folded into it, or a fold that took
    /// them has not logged its change of the page.
    pub(super) fn to_fold(&self) -> Option<Pid> {
        if !self.logging || (!self.unfolded && self.folding.is_none()) {
            return None;
        }
        self.list
    }

    /// Returns one past the last page with an expected LSN, 0 when none has one.
    pub(super) fn expected_end(&self) -> u64 {
        match &self.gate {
            Gate::Armed(e) => e.end(),
            Gate::Recovering | Gate::Off => 0,
        }
    }

    /// Returns whether the open read the page LSN map and the damage list and proved the retained
    /// log, so the gate checks every page and the marks and list pages are written.
    pub(super) fn proven(&self) -> bool {
        matches!(&self.gate, Gate::Armed(e) if e.proven) && self.unarmed.is_none()
    }

    pub(super) fn recovered(&self) -> Lsn {
        self.recovered
    }

    fn note_read(&mut self, pid: Pid, against: Against, failed: bool) {
        let gated = !matches!(self.gate, Gate::Recovering) && !self.proven();
        if gated && matches!(against, Against::Read(_)) {
            self.unchecked.insert(pid);
        }
        if failed {
            self.unread.insert(pid);
        } else {
            self.unread.remove(&pid);
        }
    }

    /// Returns whether the device failed the last read of `pid`, or recovery refused it so.
    pub(super) fn read_failed(&self, pid: Pid) -> bool {
        self.unread.contains(&pid) || self.refusal(pid) == Some(Damage::Unreadable)
    }

    /// Count a change of `pid`: one starting a new chain, when `start`, leaves no unchecked copy.
    pub(super) fn changing(&mut self, pid: Pid, start: bool) {
        if start {
            self.unchecked.remove(&pid);
        }
    }

    /// Returns whether this open read `pid` with no check of its LSN since its last new chain.
    pub(super) fn is_unchecked(&self, pid: Pid) -> bool {
        self.unchecked.contains(&pid)
    }

    /// Returns the judgement of `file`, a copy of `pid`, below `file_end` and reaching what
    /// `against` names. A page freed this open has no expected LSN.
    pub(super) fn judge(
        &self,
        pid: Pid,
        file: FileCopy,
        against: Against,
        file_end: Lsn,
    ) -> Judged {
        let found = match file.verdict {
            Verdict::Corrupt => return Judged::Corrupt,
            Verdict::Valid | Verdict::Blank => file.lsn,
        };
        if let Some(damage) = Damage::past_log_end(found, file_end) {
            return Judged::Stale(damage);
        }
        if let Against::Read(Some(pool)) = against
            && let Some(behind) = behind(found, pool)
        {
            return behind;
        }
        match (against, &self.gate) {
            (Against::Read(_), Gate::Armed(e)) if e.checks && !self.is_freed(pid) => {
                e.judge(found, pid)
            }
            (Against::Verify, Gate::Armed(e)) if !self.is_freed(pid) => e.judge(found, pid),
            (Against::Read(_) | Against::Verify, _) => Judged::Sound,
        }
    }
}

/// Returns the expectation a record at `lsn` read from the retained log gives its page: a least
/// LSN when at or before `gap`, the last LSN the log cannot prove.
fn read_past(gap: Option<Lsn>, lsn: Lsn) -> Expect {
    match gap {
        Some(gap) if lsn <= gap => Expect::AtLeast(lsn),
        _ => Expect::Exact(lsn),
    }
}

/// Returns the judgement of a copy at `found` below `least`, `None` when it reaches it.
fn behind(found: Lsn, least: Lsn) -> Option<Judged> {
    (found < least).then_some(Judged::Behind(Damage::Stale {
        expected: least,
        found,
    }))
}

#[path = "evidence_reads.rs"]
mod reads;
