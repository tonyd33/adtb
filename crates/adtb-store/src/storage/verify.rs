use std::collections::{BTreeMap, BTreeSet};

use crate::runtime::{IoError, Runtime};

use super::alloc::Bitmapped;
use super::arming::Unarmed;
use super::block::{
    Batch, LogFinding, LogProblem, Mode, Resolutions, Unsettled, resolutions_from, scan,
};
use super::error::{Damage, LogUnread};
use super::evidence::{Judged, JudgedRead, PastLog};
use super::page;
use super::pager::{PageError, Pager};
use super::record::Record;
use super::{Lsn, Pid, Position};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Finding {
    Page {
        pid: Pid,
        damage: Damage,
    },
    /// A valid page that no record of a complete log wrote.
    Orphan(Pid),
    Log(LogFinding),
    /// The damage list ran out of room, so the whole file counts as damaged.
    Unlisted,
}

/// A read the device failed that a check needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unread {
    Page(PageError),
    Log(LogUnread),
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unread::Page(e) => write!(f, "{e}"),
            Unread::Log(unread) => write!(f, "{unread}"),
        }
    }
}

/// A safe snapshot marker in the retained log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedMarker {
    pub lsn: Lsn,
    pub at: Position,
    pub snapshot: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verification {
    pub findings: Vec<Finding>,
    unread: Vec<Unread>,
    /// The transaction of every commit record in the retained log, in log order.
    pub commits: Vec<u64>,
    /// Every safe snapshot marker in the retained log, in log order.
    pub safe_snapshots: Vec<LoggedMarker>,
}

impl Verification {
    /// Returns each read the device failed: of the log first, then of each page in order.
    pub fn unread(&self) -> &[Unread] {
        &self.unread
    }
}

/// How a check sees a page whose file copy the device read: whether that copy fails its checksum,
/// the LSN it judges, `None` when the copy fails it and the pool holds none, and that LSN's
/// judgement.
struct Seen {
    corrupt: bool,
    found: Option<Lsn>,
    judged: Judged,
}

/// The chain breaks and findings of the retained log at one moment.
#[derive(Clone, Debug)]
pub struct RetainedLog {
    /// The log's end when it was read. A page at or past it was written since.
    end: Lsn,
    broken: BTreeMap<Pid, Damage>,
    findings: Vec<Finding>,
    /// The first read of the log the device failed.
    unread: Option<LogUnread>,
    commits: Vec<u64>,
    safe_snapshots: Vec<LoggedMarker>,
}

impl RetainedLog {
    /// Returns what this says of pages alone, without the commits and safe snapshots.
    pub(super) fn for_pages(self) -> RetainedLog {
        RetainedLog {
            commits: Vec::new(),
            safe_snapshots: Vec::new(),
            ..self
        }
    }

    /// Returns the first read of the log the device failed.
    pub fn unread(&self) -> Option<&LogUnread> {
        self.unread.as_ref()
    }

    /// Returns a log that says nothing of any page, whose directory or segment at `path` the
    /// device failed with `error`.
    fn unreadable(end: Lsn, path: String, error: IoError) -> RetainedLog {
        RetainedLog {
            end,
            broken: BTreeMap::new(),
            findings: Vec::new(),
            unread: Some(LogUnread::File { path, error }),
            commits: Vec::new(),
            safe_snapshots: Vec::new(),
        }
    }
}

fn unlogged_at(pid: Pid, lsn: Lsn, page: Lsn) -> Finding {
    Finding::Log(LogFinding {
        lsn,
        problem: LogProblem::Unlogged { pid, page },
    })
}

/// What a scan of the retained log has read so far of every page.
#[derive(Default)]
pub(super) struct LogReading {
    commits: Vec<u64>,
    safe_snapshots: Vec<LoggedMarker>,
    last: BTreeMap<Pid, Lsn>,
    broken: BTreeMap<Pid, Damage>,
    settled: BTreeMap<Pid, Damage>,
}

impl LogReading {
    /// Read `batch`, the next batch of the scan, which follows a gap when `after_gap`. A batch
    /// whose records do not decode is read as a gap: no record before it chains to one after it.
    /// Call `seen` with the page and LSN of each record of a page that decodes. Returns whether all
    /// records did.
    pub(super) fn visit(
        &mut self,
        batch: &Batch,
        after_gap: bool,
        block: usize,
        mut seen: impl FnMut(Pid, Lsn),
    ) -> bool {
        if after_gap {
            self.last.clear();
        }
        for record in batch.outlines(block) {
            let Ok((lsn, record)) = record else {
                self.last.clear();
                return false;
            };
            match &record {
                Record::Commit { xid, .. } => self.commits.push(*xid),
                Record::SafeSnapshot { at, snapshot } => {
                    self.safe_snapshots.push(LoggedMarker {
                        lsn,
                        at: *at,
                        snapshot: snapshot.clone(),
                    });
                }
                Record::Damaged {
                    pid,
                    damage: Damage::Settled { expected, found },
                } => {
                    let (expected, found) = (*expected, *found);
                    self.settled.insert(*pid, Damage::Stale { expected, found });
                }
                _ => {}
            }
            let Some((pid, prev)) = record.page() else {
                continue;
            };
            seen(pid, lsn);
            if prev == Lsn::UNCHAINED {
                self.broken.remove(&pid);
                self.settled.remove(&pid);
            }
            let chained = prev != Lsn::UNCHAINED;
            let before = self.last.insert(pid, lsn);
            if let Some(expected) = before.filter(|&l| chained && l != prev) {
                let damage = Damage::Stale {
                    expected,
                    found: prev,
                };
                if self.settled.get(&pid) != Some(&damage) {
                    self.broken.entry(pid).or_insert(damage);
                }
            }
        }
        true
    }

    /// Returns the log read, as of `end`, with the scan's `findings`, none at or past `end` when
    /// `live`.
    pub(super) fn into_log<'f>(
        self,
        end: Lsn,
        findings: impl Iterator<Item = &'f LogFinding>,
        live: bool,
    ) -> RetainedLog {
        let (unread, findings): (Vec<&LogFinding>, Vec<&LogFinding>) = findings
            .filter(|f| !live || f.lsn < end)
            .partition(|f| f.problem == LogProblem::Unreadable);
        RetainedLog {
            end,
            broken: self.broken,
            findings: findings.into_iter().map(|f| Finding::Log(*f)).collect(),
            unread: unread.first().map(|f| LogUnread::Block(f.lsn)),
            commits: self.commits,
            safe_snapshots: self.safe_snapshots,
        }
    }
}

/// Returns the log finding of a copy of `pid` judged `judged`.
fn unlogged(pid: Pid, judged: Judged) -> Option<Finding> {
    let PastLog {
        expected: lsn,
        found: page,
    } = judged.unlogged()?;
    Some(unlogged_at(pid, lsn, page))
}

/// Returns the log finding of a record of `pid` whose previous LSN, `found` in `broken`, is past
/// the page's record before it.
fn unlogged_prev(pid: Pid, broken: Damage) -> Option<Finding> {
    match broken {
        Damage::Stale { expected, found } if found > expected => {
            Some(unlogged_at(pid, expected, found))
        }
        _ => None,
    }
}

impl<R: Runtime> Pager<R> {
    /// Check every page of the file and the whole retained log, refusing from now on every page
    /// found damaged.
    ///
    /// A page is damaged when the file's copy fails verification and the pool holds no newer one,
    /// or when its LSN differs from that of the last record the log holds for it, or when a record
    /// of it does not continue from the one before.
    pub fn verify(&self) -> Verification {
        self.verify_to(false)
    }

    /// Check as [`Pager::verify`] does while writers run. Reports no log finding at or past the
    /// log's end when the check starts.
    pub fn verify_live(&self) -> Verification {
        self.verify_to(true)
    }

    /// Returns the transaction of every commit record in the retained log, none when its segments
    /// cannot be listed or opened and none of a batch whose records do not decode.
    pub fn logged_commits(&self) -> BTreeSet<u64> {
        (self.logged_commit_records().into_iter())
            .map(|c| c.xid)
            .collect()
    }

    /// Returns each damage record in the retained log, in log order, none when its segments cannot
    /// be listed or opened.
    #[cfg(test)]
    pub(crate) fn logged_damage(&self) -> Vec<(Pid, Damage)> {
        let mut damage = Vec::new();
        let Ok((_pin, mut img)) = self.load_log() else {
            return damage;
        };
        let block = img.block();
        if let Some(first) = img.first_batch() {
            scan(&mut img, first, Mode::Verify, |batch, _| {
                for (_, record) in batch.records(block).map_while(Result::ok) {
                    if let Record::Damaged { pid, damage: d } = record {
                        damage.push((pid, d));
                    }
                }
            });
        }
        damage
    }

    /// Returns each safe snapshot record in the retained log, in log order: the commit position
    /// it covers and its snapshot's bytes. None when its segments cannot be listed or opened.
    ///
    /// Panic at a batch whose records do not decode.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn logged_safe_snapshots(&self) -> Vec<(Position, Vec<u8>)> {
        let mut markers = Vec::new();
        let Ok((_pin, mut img)) = self.load_log() else {
            return markers;
        };
        let block = img.block();
        if let Some(first) = img.first_batch() {
            scan(&mut img, first, Mode::Verify, |batch, _| {
                for record in batch.records(block) {
                    let (_, record) = record.expect("a batch of the retained log decodes");
                    if let Record::SafeSnapshot { at, snapshot } = record {
                        markers.push((at, snapshot));
                    }
                }
            });
        }
        markers
    }

    /// Returns the transaction of every commit record in the retained log from the batch holding
    /// `since`, or from its first whole batch when that batch begins before its first
    /// segment, and what each record there of one of `pages` continues from.
    ///
    /// Fail with what the device could not read before the end of the log recovery kept: the
    /// listing, a segment or a block; or else with the LSN of the first damage before it: a batch
    /// whose records do not decode, or a block missing.
    pub fn logged_resolutions_since(
        &self,
        since: Lsn,
        pages: &BTreeSet<Pid>,
    ) -> Result<Resolutions, Unsettled> {
        let (_pin, mut img) = self
            .load_log()
            .map_err(|(path, error)| Unsettled::Unread(Unarmed::Log { path, error }))?;
        let recovered = self.evidence().recovered();
        resolutions_from(&mut img, since, recovered, pages)
    }

    /// Check every page and the retained log. When `live`, report no log finding at or past the
    /// log's end when the check starts.
    fn verify_to(&self, live: bool) -> Verification {
        let mut log = self.read_log(live);
        let mut findings = std::mem::take(&mut log.findings);
        let mut unread: Vec<Unread> = log.unread.clone().map(Unread::Log).into_iter().collect();
        for n in Pid::FIRST_DATA.get()..self.pages_within() {
            match self.check_page(Pid::from_raw(n), &log) {
                Ok(found) => findings.extend(found),
                Err(e) => unread.push(Unread::Page(e)),
            }
        }
        let damage = Damage::Checksum;
        match self.damaged_header() {
            Ok(copy) => findings.extend(copy.map(|pid| Finding::Page { pid, damage })),
            Err(e) => unread.push(Unread::Page(e)),
        }
        let recorded = self.recorded();
        findings.extend(recorded.log.into_iter().map(Finding::Log));
        if recorded.full {
            findings.push(Finding::Unlisted);
        }
        findings.sort();
        findings.dedup();
        Verification {
            findings,
            unread,
            commits: log.commits,
            safe_snapshots: log.safe_snapshots,
        }
    }

    /// Returns what the retained log says of every page, as of now.
    pub fn read_log(&self, live: bool) -> RetainedLog {
        let end = self.log().next_lsn();
        self.flush_log();
        let (_pin, mut img) = match self.load_log() {
            Ok(loaded) => loaded,
            Err((path, error)) => return RetainedLog::unreadable(end, path, error),
        };
        let mut reading = LogReading::default();
        let block = img.block();
        let first = img.first_batch();
        let s = first.map(|first| {
            scan(&mut img, first, Mode::Verify, |batch, after_gap| {
                reading.visit(batch, after_gap, block, |_, _| {});
            })
        });
        let mut read = reading.into_log(end, s.iter().flat_map(|s| &s.findings), live);
        for f in img.overlong() {
            read.findings.push(Finding::Log(f));
        }
        read
    }

    /// Returns what the retained log said of every page when the open armed its read-in gate,
    /// the first time a scrub asks after it, or else what it says as of now.
    pub fn scrub_log(&self) -> RetainedLog {
        let armed = self.evidence().take_armed_log();
        armed.unwrap_or_else(|| self.read_log(true))
    }

    /// Returns the end of the page numbers to check: past the file, every page with an expected
    /// LSN and every page refused or damaged.
    pub fn pages_within(&self) -> u64 {
        let e = self.evidence();
        let (expected, damaged) = (e.expected_end(), e.end());
        drop(e);
        self.file_pages().max(expected).max(damaged)
    }

    /// Check page `pid` against `log`, refusing it from now on if its contents are lost. Read the
    /// file's copy whether or not the pool holds the page, since only that copy can have rotted;
    /// the pool's copy, when there is one, gives the LSN. A page that looks wrong is read again
    /// under its exclusive latch, which no write-out or eviction holds with.
    ///
    /// Judge a page by what holds it now. A file copy the pool's changed copy will overwrite is not
    /// damage. A page the allocation bitmap calls free has no finding but a chain break of its
    /// last incarnation the log holds and no settle excuses, unless already refused. Report the
    /// damage recorded of it as well.
    ///
    /// Fail with the page unreadable when the device fails a read of it the judgement needs, a
    /// changed page's included, or recovery's, recording nothing of it, so the next check reads it
    /// again. Unless refused, a page the allocation bitmap calls free needs no read of its copy, so
    /// a read of it the device fails is no failure.
    pub fn check_page(&self, pid: Pid, log: &RetainedLog) -> Result<Vec<Finding>, PageError> {
        let mut findings = self.judge_page(pid, log)?;
        let recorded = self.evidence().damage(pid);
        if let Some(damage) = recorded {
            let found = Finding::Page { pid, damage };
            if !findings.contains(&found) {
                findings.push(found);
            }
        }
        Ok(findings)
    }

    fn judge_page(&self, pid: Pid, log: &RetainedLog) -> Result<Vec<Finding>, PageError> {
        let unread = Err(PageError {
            pid,
            damage: Damage::Unreadable,
        });
        let mut findings = Vec::new();
        let broken = log.broken.get(&pid).copied();
        let broken = broken.filter(|&d| !self.settled_at(pid, d));
        let chained = broken.and_then(|d| unlogged_prev(pid, d));
        if let Some(damage) = self.refusal(pid) {
            if damage == Damage::Unreadable {
                return unread;
            }
            let JudgedRead::Read(judged, _) = self.read_verified(pid) else {
                return unread;
            };
            findings.push(Finding::Page { pid, damage });
            findings.extend(unlogged(pid, judged));
            findings.extend(chained);
            return Ok(findings);
        }
        let resident = self.shared_resident(pid).map(|g| page::lsn(&g));
        let mut seen = self.seen(pid, resident, false);
        let wrong = |seen: &Option<Seen>| {
            seen.as_ref().is_none_or(|seen| {
                seen.corrupt
                    || seen.judged != Judged::Sound
                    || seen
                        .found
                        .is_none_or(|found| broken.is_some() && found < log.end)
            })
        };
        // Twice: a page freed and allocated again between the latched read and the look at the
        // bitmap is judged afresh. The bitmap's latch is never taken under this page's.
        let mut latched = None;
        for _ in 0..2 {
            drop(latched.take());
            if !wrong(&seen) {
                return Ok(findings);
            }
            if self.bitmapped(pid) == Bitmapped::Free {
                if let Some(damage) = broken {
                    findings.push(Finding::Page { pid, damage });
                    findings.extend(chained);
                }
                return Ok(findings);
            }
            let g = self.hold(pid);
            let resident = g.resident().then(|| page::lsn(&g));
            seen = self.seen(pid, resident, self.is_unwritten(pid));
            latched = Some(g);
        }
        if !wrong(&seen) {
            return Ok(findings);
        }
        let latch = latched.expect("the second judgement holds its latch");
        let Some(Seen {
            corrupt,
            found,
            judged,
        }) = seen
        else {
            return unread;
        };
        let damage = Damage::Checksum;
        if corrupt {
            findings.push(Finding::Page { pid, damage });
            if found.is_some() {
                self.evidence().hold(pid, damage);
            }
        }
        let Some(found) = found else {
            self.refuse_latched(latch, damage);
            return Ok(findings);
        };
        findings.extend(unlogged(pid, judged));
        findings.extend(chained);
        let stale = match judged {
            Judged::Stale(d) => Some(d),
            _ if found < log.end && broken.is_some() => broken,
            Judged::Behind(d) | Judged::Unlogged(d) => Some(d),
            _ => None,
        };
        if let Some(damage) = stale.filter(|&d| !self.settled_at(pid, d)) {
            findings.push(Finding::Page { pid, damage });
            self.refuse_latched(latch, damage);
        } else if judged == Judged::Orphan {
            findings.push(Finding::Orphan(pid));
        }
        Ok(findings)
    }

    /// Returns how `pid` is seen: whether the file's copy fails its checksum unless `changed` says
    /// the pool's copy is to overwrite it, and the LSN and judgement of `resident`, the pool's
    /// copy, when there is one, else of the file's copy. `None` when the device failed the read of
    /// the file's copy, a changed page's included.
    fn seen(&self, pid: Pid, resident: Option<Lsn>, changed: bool) -> Option<Seen> {
        let JudgedRead::Read(judged, read) = self.read_verified(pid) else {
            return None;
        };
        let corrupt = judged == Judged::Corrupt;
        Some(match resident {
            Some(lsn) => Seen {
                corrupt: corrupt && !changed,
                found: Some(lsn),
                judged: self.judge_resident(pid, lsn),
            },
            None => Seen {
                corrupt: corrupt && !changed,
                found: (!corrupt).then(|| page::lsn(&read)),
                judged,
            },
        })
    }

    /// Returns whether `pid` is recorded settled at the LSNs `damage` finds it stale at.
    fn settled_at(&self, pid: Pid, damage: Damage) -> bool {
        let Damage::Stale { expected, found } = damage else {
            return false;
        };
        self.evidence().damage(pid) == Some(Damage::Settled { expected, found })
    }

    /// Returns the number of pages the data file spans now.
    pub(crate) fn file_pages(&self) -> u64 {
        let len = self.io(|d| d.size(self.data()));
        len.div_ceil(self.page_size() as u64)
    }
}
