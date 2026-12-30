use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use crate::runtime::{IoError, Runtime};

use super::arming::Arming;
use super::block::{
    Accepted, LogFinding, LogImage, LogProblem, LogSource, Mode, Scan, batch_at, scan,
};
use super::compaction::{self, Header};
use super::create::check_options;
use super::driver::{Driver, Failed};
use super::error::{Damage, LogUnread, OpenError};
use super::evidence::Met;
use super::header::{self, FileHeader};
use super::order::Opening;
use super::page;
use super::pager::{Options, Pager};
use super::policy::Holder;
use super::record::{Begun, MapRoot, Record};
use super::{Life, Lsn, Pid};

/// What recovery found and did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub struct Recovery {
    /// The end of the last accepted batch, where the log continues.
    pub end: Lsn,
    /// The page records replay applied or installed.
    pub applied: usize,
    /// Damage seen in the log that did not stop recovery.
    pub log: Vec<LogFinding>,
    /// Pages replay could not bring up to date.
    pub damaged: Vec<(Pid, Damage)>,
    closed: bool,
    /// Whether the log ended at a clean close that wrote a header copy after the one read.
    lacks_copy: bool,
}

impl Recovery {
    /// Returns whether the log ends at a close that owed the file nothing.
    pub(crate) fn closed(&self) -> bool {
        self.closed
    }
}

/// The replay of the log at an open.
pub(super) struct Replaying(());

#[cfg(test)]
pub(super) fn replaying_for_test() -> Replaying {
    Replaying(())
}

struct Replay {
    replaying: Replaying,
    redo: Lsn,
    /// The LSN of the last record seen for each page.
    last: BTreeMap<Pid, Lsn>,
    /// Pages that failed verification, waiting for a full-page image.
    unverified: BTreeMap<Pid, Damage>,
    /// The stale refusal each page's last settled record since its last chain start names.
    settled: BTreeMap<Pid, Damage>,
    applied: usize,
}

fn damaged_at(lsn: Lsn, problem: LogProblem) -> OpenError {
    OpenError::Log(LogFinding { lsn, problem })
}

/// Returns the redo point and map root of the checkpoint record at `ck` in the batch at `start`,
/// none when that batch is not whole up to it.
fn checkpoint_at<S: LogSource>(
    img: &mut LogImage<S>,
    start: Lsn,
    ck: Lsn,
) -> Option<(Lsn, Option<MapRoot>)> {
    let block = img.block();
    batch_at(img, start)?.records(block).find_map(|r| match r {
        Ok((lsn, Record::Checkpoint { redo, map, .. })) if lsn == ck => Some((redo, map)),
        _ => None,
    })
}

/// Returns the refusal of a log that cannot give the checkpoint `h` names: a gap, or the block the
/// device failed to read, where the log read from its oldest batch stops below it, or what
/// [`logged_life`] refuses of a log with no gap, unless a segment file lost what it held or
/// [`LogImage::unread_at`] finds a foreign block; else what it finds at the checkpoint.
fn checkpoint_lost<S: LogSource>(img: &mut LogImage<S>, h: &FileHeader) -> OpenError {
    let ck = h.checkpoint;
    let unread = img.unread_at(ck);
    let scanned = img
        .first_batch()
        .map(|first| scan(img, first, Mode::Verify, |_, _| {}));
    let mut findings = scanned.iter().flat_map(|s| &s.findings);
    if let Some(cut) = findings.find(|f| f.problem == LogProblem::Length) {
        return OpenError::Log(*cut);
    }
    let Some(s) = scanned.filter(|_| unread.problem != LogProblem::Foreign) else {
        return OpenError::Log(unread);
    };
    match s.unread_stop() {
        Some(at) if s.end < ck => damaged_at(at, LogProblem::Unreadable),
        None if s.resumed == 0 => OpenError::Log(logged_life(h, &s).err().unwrap_or(unread)),
        None if s.end < ck => damaged_at(s.end, LogProblem::Gap),
        _ => OpenError::Log(unread),
    }
}

/// Returns whether the log `s` read holds a batch of the last life `h` names.
///
/// Fail with [`LogProblem::Lost`] when the log ends before `h` says it was forced, and with
/// [`LogProblem::OtherLife`] when it does not lead to that life, unless that life logged nothing:
/// then the log ends where it began, in the life before it.
fn logged_life(h: &FileHeader, s: &Scan) -> Result<bool, LogFinding> {
    let ended = |problem| {
        Err(LogFinding {
            lsn: s.end,
            problem,
        })
    };
    let last = s.last.map_or(Life::NONE, |(_, life)| life);
    if s.end < h.forced {
        return ended(LogProblem::Lost { forced: h.forced });
    }
    if last == h.opened.life {
        return Ok(true);
    }
    if last == h.opened.prev && s.end == h.start {
        return Ok(false);
    }
    ended(LogProblem::OtherLife {
        ours: h.opened.life,
        found: last,
    })
}

/// What a replay of the log did.
pub(crate) struct Recovered {
    recovery: Recovery,
    /// Each life the log read begins, with where it starts, then the one this open began.
    begun: Vec<(Lsn, Begun)>,
    /// The pages the file then holds.
    pages: u64,
    /// Whether the read-in gate is armed.
    armed: Arming,
    /// The lives of the retained log below the first batch replayed.
    below: Vec<(Lsn, Life)>,
}

impl<R: Runtime> Pager<R> {
    /// Write every changed page, take a checkpoint, log a closed record, and close the data file
    /// and every log segment.
    ///
    /// Preconditions: every other call on the pager has returned, and none follows but
    /// [`Pager::is_closed`].
    pub fn close(&self) {
        self.close_owing(false);
    }

    /// Open an existing database and recover it from its log. Returns the pager and its open.
    pub fn open(rt: R, options: &Options) -> Result<(Pager<R>, Opening), OpenError> {
        Pager::open_as(rt, options, false)
    }

    /// Open an existing database to read it alone, needing no permission to write it. Returns the
    /// pager and its open.
    ///
    /// Postcondition: nothing of the file, its log or their directories changes, now or at the
    /// close: a mark or a damage record holds in memory alone.
    ///
    /// Fail with [`OpenError::Unrecovered`] when [`Pager::open`] would replay a record of a page,
    /// clear the log's tail, settle a compaction or record a stale block of the log.
    pub fn open_reading(rt: R, options: &Options) -> Result<(Pager<R>, Opening), OpenError> {
        Pager::open_as(rt, options, true)
    }

    fn open_as(
        rt: R,
        options: &Options,
        reads_only: bool,
    ) -> Result<(Pager<R>, Opening), OpenError> {
        check_options(options)?;
        let mut drv = Driver::alone(rt.clone()).only_reading(reads_only);
        let (data, _) = drv
            .open(&options.name, false)
            .map_err(Failed::cause)
            .map_err(|e| match e {
                IoError::NotFound => OpenError::NotFound,
                e => OpenError::Io(e),
            })?;
        let (copy, mut header, noted, both) = match compaction::read_header(&mut drv, data) {
            Ok(Header::Chosen(copy, header, noted, both)) => (copy, *header, noted, both),
            Ok(Header::Unverified(layout)) => {
                drv.close(data);
                return Err(layout.map_or(OpenError::NoHeader, OpenError::OtherLayout));
            }
            Err(e) => {
                drv.close(data);
                return Err(OpenError::Page(e));
            }
        };
        let settled =
            header::opened_format(header.lowest_format, header.highest_format).and_then(|()| {
                match noted {
                    Some(_) if reads_only => Err(OpenError::Unrecovered),
                    Some(c) => compaction::settle(&rt, options, &c),
                    None => Ok(()),
                }
            });
        if let Err(e) = settled {
            drv.close(data);
            return Err(e);
        }
        header.atomic_page_writes = options.atomic_page_writes;
        let pager = Pager::assemble(rt, options, header, copy, data, reads_only);
        let mut opening = Opening::begin(&pager);
        match pager.recover_and_mark(&opening) {
            Ok(recovery) => {
                if !both && !reads_only {
                    pager.header().3.get_or_init(|| 1 - copy);
                }
                // A crash may tear the copy being written, and an open after a clean close writes
                // over the older of the two first.
                if recovery.lacks_copy {
                    pager.suspect_header();
                }
                opening.recovered(recovery);
                pager.start_checkpoints();
                Ok((pager, opening))
            }
            Err(e) => {
                pager.close_files();
                Err(e)
            }
        }
    }

    fn recover_and_mark(&self, opening: &Opening) -> Result<Recovery, OpenError> {
        let Recovered {
            recovery,
            begun,
            pages,
            armed,
            below,
        } = self.recover()?;
        if let Arming::Failed(why) = &armed {
            self.keep_unarmed(why.clone());
        }
        self.refuse_cut_pages(pages);
        let marks = self.quarantine_page();
        if marks == Pid::NONE && self.reads_only() {
            return Err(OpenError::Unrecovered);
        }
        if marks == Pid::NONE {
            let (new, marks) = self.reserve_marks()?;
            self.format_marks(new, marks)?;
        } else {
            self.load_marks(marks)?;
        }
        self.load_damage_list(opening)?;
        // A crash may have torn a page of the list, which its image in the log has mended since.
        if let Some(finding) = self.load_lives(&begun, &below) {
            return Err(OpenError::Log(finding));
        }
        self.start_recording();
        if !self.reads_only() {
            if !self.withholds() {
                self.write_lives().ok();
            }
            self.checkpoint();
        }
        if let Err(e) = self.check_map() {
            self.map_open_fault(e, Holder::LsnMap, opening);
        }
        if let Arming::Unproven(map) = armed {
            let holder = map.map_or(Holder::Log, |_| Holder::LsnMap);
            if let Some(e) = map {
                self.map_open_fault(e, holder, opening);
            }
            self.map_unarmed(holder, opening);
        }
        Ok(recovery)
    }

    /// Replay the log, write every page it replayed and arm the read-in gate.
    ///
    /// Postconditions:
    /// - The log is forced before a page is replayed.
    /// - The stale blocks past the log's end are in the file header before the log's tail is
    ///   cleared.
    /// - Unless the open only reads, both header copies name its life before a page is written and
    ///   before its first record is.
    pub(crate) fn recover(&self) -> Result<Recovered, OpenError> {
        let header = self.read_header(FileHeader::clone);
        let mut img = {
            let mut segments = self.segments().lock(self.rt());
            self.io(|d| segments.try_load(d))
                .map_err(|(path, error)| OpenError::LogUnread(LogUnread::File { path, error }))?
        };
        img.named = Some(header.opened);
        let ck = header.checkpoint;
        let Some(ck_batch) = img.batch_start(ck) else {
            return Err(checkpoint_lost(&mut img, &header));
        };
        let (redo, map) = checkpoint_at(&mut img, ck_batch, ck)
            .ok_or_else(|| checkpoint_lost(&mut img, &header))?;
        self.recover_map_root(&Replaying(()), map);
        let from = img
            .batch_start(redo)
            .ok_or_else(|| OpenError::Log(img.unread_at(redo)))?;
        let block = img.block();
        let mut log = Accepted::scan(img, from).map_err(OpenError::Log)?;
        let s = log.found();
        let end = s.end;
        if s.first != Some(from) || end <= ck {
            return Err(damaged_at(from, LogProblem::Gap));
        }
        let logged = logged_life(&header, s).map_err(OpenError::Log)?;
        let mut begun = s.opened.clone();
        if begun.is_empty() && logged || self.reads_only() && !logged {
            begun.push((header.start, header.opened));
        }
        let below = log.lives_below();
        if let Some(finding) = self.foreign_life(header.lives, &begun, &below) {
            return Err(OpenError::Log(finding));
        }
        if self.reads_only() && !self.recovered(&mut log, redo)? {
            return Err(OpenError::Unrecovered);
        }
        let forced = {
            let mut segments = self.segments().lock(self.rt());
            self.io(|d| segments.force(d, &log))
                .map_err(|f| OpenError::Io(f.cause()))?
        };
        self.log().resume(forced);
        self.evidence().recovered_to(&Replaying(()), end);
        self.keep_log_findings(&log.found().findings);
        if !self.reads_only() {
            {
                let mut segments = self.segments().lock(self.rt());
                self.io(|d| segments.clear_tail(d, &log));
            }
            let opened = self.begin_life(&header, logged, end);
            begun.push((end, opened));
        }
        let mut replay = Replay {
            replaying: Replaying(()),
            redo,
            last: BTreeMap::new(),
            unverified: BTreeMap::new(),
            settled: BTreeMap::new(),
            applied: 0,
        };
        let (mut map, mut since) = (map, ck);
        let mut unproven = None;
        let (mut closed, mut checkpoint) = (false, ck);
        let entered = (self.segments().lock(self.rt())).enters(header.forced, end);
        let mut broken = None;
        log.each_batch(|batch| {
            if broken.is_some() {
                return;
            }
            for record in batch.records(block) {
                let Ok((lsn, record)) = record else {
                    broken = Some(batch.start());
                    return;
                };
                if let Record::MapRoot { root, height } = record
                    && lsn > since
                {
                    since = lsn;
                    match replay.last.get(&root).filter(|&&l| l >= batch.start()) {
                        Some(&lsn) => map = Some(MapRoot { root, lsn, height }),
                        None => unproven = Some((root, lsn)),
                    }
                }
                closed = record == Record::Closed;
                if matches!(record, Record::Checkpoint { .. }) {
                    checkpoint = lsn;
                }
                self.replay(&mut replay, lsn, record);
            }
        })
        .map_err(OpenError::Log)?;
        if let Some(at) = broken {
            return Err(damaged_at(at, LogProblem::Malformed));
        }
        if let Some((pid, at)) = unproven {
            let damage = Damage::LogUnproven { at };
            return Err(OpenError::Page(super::PageError { pid, damage }));
        }
        if let Some(m) = map.as_mut()
            && let Some(&lsn) = replay.last.get(&m.root)
        {
            m.lsn = m.lsn.max(lsn);
        }
        self.recover_map_root(&replay.replaying, map);
        for (pid, damage) in std::mem::take(&mut replay.unverified) {
            self.damage(pid, damage);
        }
        if !self.reads_only() {
            self.flush_pages(usize::MAX);
        }
        assert!(
            self.dirty_table().snapshot().is_empty(),
            "recovery left a dirty page"
        );
        let pages = self.count_file_groups(&replay.replaying);
        let armed = self.arm();
        Ok(Recovered {
            begun,
            pages,
            armed,
            below,
            recovery: Recovery {
                end,
                applied: replay.applied,
                log: log.into_findings(),
                damaged: self.damaged().into_iter().collect(),
                closed,
                lacks_copy: closed && (ck < checkpoint || entered),
            },
        })
    }

    /// Begin a life at `end`, the log's, after the last that `header` says logged a batch, `logged`
    /// telling whether that is the last it names. Force both header copies naming it. Returns its
    /// beginning, whose record is appended.
    fn begin_life(&self, header: &FileHeader, logged: bool, end: Lsn) -> Begun {
        let last = header.opened;
        let prev = if logged { last.life } else { last.prev };
        let opened = Begun {
            life: Life::drawn(self.rt().next_u64(), prev, end),
            prev,
            ended: if logged { end } else { last.ended },
            epoch: last.epoch,
        };
        self.header().begin(self.rt(), opened, end);
        self.log().begin(opened);
        self.write_header(None);
        self.write_header(None);
        opened
    }

    /// Returns whether recovery has nothing to write: `log` holds no record of a page at or past
    /// `redo` and nothing past its end, and the file header holds every stale block found.
    fn recovered<S: LogSource>(&self, log: &mut Accepted<S>, redo: Lsn) -> Result<bool, OpenError> {
        let block = log.image().block();
        let mut replays = false;
        log.each_batch(|batch| {
            replays |= (batch.outlines(block))
                .any(|r| r.is_ok_and(|(lsn, r)| lsn >= redo && r.page().is_some()));
        })
        .map_err(OpenError::Log)?;
        let stale = (log.found().findings.iter()).filter(|f| f.problem == LogProblem::Stale);
        Ok(!replays
            && self.segments().lock(self.rt()).tail_clear(log)
            && !self.header().keep_log_findings(self.rt(), stale))
    }

    /// Add the stale blocks of `findings` to those the file header holds, the lowest that fit,
    /// marking the header full when some do not, and force the header when that changes it.
    fn keep_log_findings(&self, findings: &[LogFinding]) {
        let stale = findings.iter().filter(|f| f.problem == LogProblem::Stale);
        if self.header().keep_log_findings(self.rt(), stale) {
            self.write_header(None);
        }
    }

    /// Refuse `pid` as [`Pager::damage`] does, and drop its dirty entry.
    fn damage_replayed(&self, st: &Replay, pid: Pid, damage: Damage) {
        self.damage(pid, damage);
        self.dirty_table().replay_refused(&st.replaying, pid);
    }

    fn replay(&self, st: &mut Replay, lsn: Lsn, record: Record) {
        let met = match &record {
            Record::Damaged { pid, damage } => Some((*pid, Met::Damaged(*damage))),
            Record::Image { pid, prev, .. } if *prev == Lsn::UNCHAINED => Some((*pid, Met::Start)),
            Record::Image { pid, .. } => Some((*pid, Met::Image)),
            Record::Freed { pid } => Some((*pid, Met::Freed)),
            _ => None,
        };
        if let Some((pid, m)) = met {
            self.evidence().replay_met(&st.replaying, pid, m, lsn);
        }
        if let Record::Damaged {
            pid,
            damage: Damage::Settled { expected, found },
        } = record
        {
            st.settled.insert(pid, Damage::Stale { expected, found });
        }
        let Some((pid, prev)) = record.page() else {
            return;
        };
        let before = st.last.insert(pid, lsn);
        if prev == Lsn::UNCHAINED {
            st.settled.remove(&pid);
            self.evidence().replay_start(&st.replaying, pid);
        }
        if let Some(expected) = before.filter(|&l| l != prev && prev != Lsn::UNCHAINED) {
            let damage = Damage::Stale {
                expected,
                found: prev,
            };
            let settle =
                matches!(record, Record::Image { .. }) && st.settled.get(&pid) == Some(&damage);
            if !settle {
                st.unverified.remove(&pid);
                self.damage_replayed(st, pid, damage);
                return;
            }
        }
        if lsn < st.redo || self.refusal(pid).is_some() {
            return;
        }
        if !self.hold(pid).resident() {
            if let Entry::Vacant(slot) = st.unverified.entry(pid)
                && let Some(d) = self.replay_page_in(pid)
            {
                slot.insert(d);
            }
            if st.unverified.contains_key(&pid) {
                if let Record::Image { page, .. } = record {
                    st.unverified.remove(&pid);
                    self.install_image(st, pid, lsn, &page);
                }
                return;
            }
        }
        let have = page::lsn(&self.hold(pid));
        if have >= lsn {
            return;
        }
        match record {
            Record::Image { page, .. } => self.install_image(st, pid, lsn, &page),
            Record::Change { edits, .. } if have == prev => {
                self.replay_change(pid, &edits, lsn);
                self.mark_replayed(st, pid, lsn);
            }
            _ => {
                self.damage_replayed(
                    st,
                    pid,
                    Damage::Stale {
                        expected: prev,
                        found: have,
                    },
                );
            }
        }
    }

    fn mark_replayed(&self, st: &mut Replay, pid: Pid, lsn: Lsn) {
        self.dirty_table().replayed(&st.replaying, pid, lsn);
        st.applied += 1;
    }

    fn install_image(&self, st: &mut Replay, pid: Pid, lsn: Lsn, image: &[u8]) {
        self.replay_image(pid, image, lsn);
        self.mark_replayed(st, pid, lsn);
    }
}
