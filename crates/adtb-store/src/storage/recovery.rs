use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use crate::runtime::{IoError, Runtime};

use super::arming::Arming;
use super::block::{
    LogFinding, LogImage, LogProblem, LogSource, Mode, batch_at, misplaced_below, scan,
};
use super::compaction::{self, Compaction};
use super::create::check_options;
use super::driver::{Driver, Failed};
use super::error::{Damage, OpenError};
use super::evidence::Met;
use super::header::{self, FileHeader, REGION};
use super::order::Opening;
use super::page;
use super::pager::{Options, Pager};
use super::policy::Holder;
use super::record::{MapRoot, Record};
use super::{Lsn, Pid};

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
    /// Where replay started.
    pub redo: Lsn,
    /// The end of the last accepted batch, where the log continues.
    pub end: Lsn,
    /// The page records replay applied or installed.
    pub applied: usize,
    /// Damage seen in the log that did not stop recovery.
    pub log: Vec<LogFinding>,
    /// Pages replay could not bring up to date.
    pub damaged: Vec<(Pid, Damage)>,
    closed: bool,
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

/// Returns the refusal of a log that cannot give the checkpoint at `ck`: a gap where the log
/// read from its oldest batch stops below `ck`, unless [`LogImage::unread_at`] finds a foreign
/// block; else what it finds at `ck`.
fn checkpoint_lost<S: LogSource>(img: &mut LogImage<S>, ck: Lsn) -> OpenError {
    let unread = img.unread_at(ck);
    let end = img
        .first_batch()
        .map(|first| scan(img, first, Mode::Verify, |_, _| {}).end);
    match end {
        Some(end) if end < ck && unread.problem != LogProblem::Foreign => {
            damaged_at(end, LogProblem::Gap)
        }
        _ => OpenError::Log(unread),
    }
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
        check_options(options)?;
        let mut drv = Driver::alone(rt.clone());
        let (data, _) = drv
            .open(&options.name, false)
            .map_err(Failed::cause)
            .map_err(|e| match e {
                IoError::NotFound => OpenError::NotFound,
                e => OpenError::Io(e),
            })?;
        let read = |drv: &mut Driver<R>, at: u64| drv.read(data, at, REGION).ok();
        let first = compaction::read_copy(&mut drv, data, 0, 0);
        let mut second: Option<(FileHeader, Option<Compaction>)> = None;
        for at in header::second_copy_offsets() {
            let found = compaction::read_copy(&mut drv, data, 1, at)
                .filter(|(h, _)| u64::from(h.page_size) == at);
            if let Some(h) = found
                && second.as_ref().is_none_or(|s| h.0.seq > s.0.seq)
            {
                second = Some(h);
            }
        }
        let Some((copy, (mut header, noted))) = compaction::choose(first, second) else {
            let layout = read(&mut drv, 0)
                .and_then(|b| header::other_layout(0, &b))
                .or_else(|| {
                    header::second_copy_offsets()
                        .find_map(|at| read(&mut drv, at).and_then(|b| header::other_layout(1, &b)))
                });
            drv.close(data);
            return Err(layout.map_or(OpenError::NoHeader, OpenError::OtherLayout));
        };
        let settled = header::opened_format(&header)
            .and_then(|()| noted.map_or(Ok(()), |c| compaction::settle(&rt, options, &c)));
        if let Err(e) = settled {
            drv.close(data);
            return Err(e);
        }
        header.atomic_page_writes = options.atomic_page_writes;
        let pager = Pager::assemble(rt, options, header, copy, data);
        let mut opening = Opening::begin(&pager);
        match pager.recover_and_mark(&opening) {
            Ok(recovery) => {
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
        let (recovery, pages, armed) = self.recover()?;
        if let Arming::Failed(why) = &armed {
            self.keep_unarmed(why.clone());
        }
        self.refuse_cut_pages(pages);
        let marks = self.quarantine_page();
        if marks == Pid(0) {
            let (new, marks) = self.reserve_marks()?;
            self.format_marks(new, marks)?;
        } else {
            self.load_marks(marks)?;
        }
        self.load_damage_list(opening)?;
        self.start_recording();
        self.checkpoint();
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

    /// Replay the log, write every page it replayed and arm the read-in gate. Returns what it did,
    /// the pages the file then holds and whether the gate is armed.
    ///
    /// Postconditions: the stale blocks past the log's end are in the file header before the
    /// log's tail is cleared.
    pub(crate) fn recover(&self) -> Result<(Recovery, u64, Arming), OpenError> {
        let mut img = {
            let mut segments = self.segments().lock(self.rt());
            self.io(|d| segments.load(d))
        };
        let ck = self.checkpoint_lsn();
        let Some(ck_batch) = img.batch_start(ck) else {
            return Err(checkpoint_lost(&mut img, ck));
        };
        let (redo, map) = batch_at(&mut img, ck_batch)
            .and_then(|b| b.records(img.block).ok())
            .and_then(|rs| {
                rs.into_iter().find_map(|(lsn, r)| match r {
                    Record::Checkpoint { redo, map, .. } if lsn == ck => Some((redo, map)),
                    _ => None,
                })
            })
            .ok_or_else(|| checkpoint_lost(&mut img, ck))?;
        self.recover_map_root(&Replaying(()), map);
        let from = img
            .batch_start(redo)
            .ok_or_else(|| OpenError::Log(img.unread_at(redo)))?;
        let s = scan(&mut img, from, Mode::Recovery, |_, _| {});
        if let Some(f) = s.fatal.or_else(|| misplaced_below(&mut img, from, s.end)) {
            return Err(OpenError::Log(f));
        }
        if s.first != Some(from) || s.end <= ck {
            return Err(damaged_at(from, LogProblem::Gap));
        }
        self.log()
            .resume(s.end, s.last_seq.expect("a batch was accepted") + 1);
        self.evidence().recovered_to(&Replaying(()), s.end);
        let mut replay = Replay {
            replaying: Replaying(()),
            redo,
            last: BTreeMap::new(),
            unverified: BTreeMap::new(),
            settled: BTreeMap::new(),
            applied: 0,
        };
        let block = img.block;
        let end = s.end;
        let (mut map, mut since) = (map, ck);
        let mut unproven = None;
        let mut closed = false;
        scan(&mut img, from, Mode::Recovery, |batch, _| {
            if batch.start >= end {
                return;
            }
            let records = batch
                .records(block)
                .expect("the first scan found every batch whole");
            for (lsn, record) in records {
                if let Record::MapRoot { root, height } = record
                    && lsn > since
                {
                    since = lsn;
                    match replay.last.get(&root).filter(|&&l| l >= batch.start) {
                        Some(&lsn) => map = Some(MapRoot { root, lsn, height }),
                        None => unproven = Some((root, lsn)),
                    }
                }
                closed = record == Record::Closed;
                self.replay(&mut replay, lsn, record);
            }
        });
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
        self.keep_log_findings(&s.findings);
        {
            let mut segments = self.segments().lock(self.rt());
            self.io(|d| segments.clear_tail(d, &mut img, s.end));
        }
        self.flush_pages(usize::MAX);
        assert!(
            self.dirty_table().snapshot().is_empty(),
            "recovery left a dirty page"
        );
        let pages = self.count_file_groups(&replay.replaying);
        let armed = self.arm();
        let recovery = Recovery {
            redo,
            end: s.end,
            applied: replay.applied,
            log: s.findings,
            damaged: self.damaged().into_iter().collect(),
            closed,
        };
        Ok((recovery, pages, armed))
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
