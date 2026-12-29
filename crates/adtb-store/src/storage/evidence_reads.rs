use super::*;
use crate::storage::Life;

/// What arming the read-in gate goes by.
struct Readings {
    /// The expected LSNs it sets.
    expected: Expected,
    /// What it returns.
    arming: Arming,
    /// What the retained log says of every page as of the end of the log recovery kept.
    log: RetainedLog,
    /// Each life the retained log holds, with the LSN of its first batch read.
    lives: BTreeMap<Life, Lsn>,
}

impl<R: Runtime> Pager<R> {
    /// Returns the pages refused so far, each with what is wrong with it.
    pub fn damaged(&self) -> BTreeMap<Pid, Damage> {
        self.evidence().refusals()
    }

    pub(in crate::storage) fn refusal(&self, pid: Pid) -> Option<Damage> {
        self.evidence().refusal(pid)
    }

    /// Returns the refusal of `pid` that a read or latch of it meets.
    pub(in crate::storage) fn met_refusal(&self, pid: Pid) -> Option<Damage> {
        let refusal = self.refusal(pid);
        #[cfg(any(test, feature = "testing"))]
        if refusal.is_some() {
            self.evidence().met.insert(pid);
        }
        refusal
    }

    /// Returns whether a read or latch of `pid` has met its refusal this open.
    #[cfg(any(test, feature = "testing"))]
    pub fn refusal_met(&self, pid: Pid) -> bool {
        self.evidence().met.contains(&pid)
    }

    /// Returns the judgement of `file`, a copy of `pid` the file holds, as a read's against
    /// [`Pager::file_end`].
    ///
    /// Preconditions: as for [`Pager::file_end`].
    pub(in crate::storage) fn judge(&self, pid: Pid, file: FileCopy) -> Judged {
        let end = self.file_end(pid);
        self.evidence().judge(pid, file, Against::Read(None), end)
    }

    /// Returns the judgement of `lsn`, the LSN of the pool's copy of `pid`, as `verify`'s.
    pub(in crate::storage) fn judge_resident(&self, pid: Pid, lsn: Lsn) -> Judged {
        let file = FileCopy {
            lsn,
            verdict: Verdict::Valid,
        };
        self.evidence().judge(pid, file, Against::Verify, Lsn::MAX)
    }

    /// Returns the file's copy of `pid` with a read's judgement of it.
    ///
    /// Preconditions: as for [`Pager::file_end`].
    pub(in crate::storage) fn read_judged(&self, pid: Pid) -> JudgedRead {
        self.read_seen(pid, |_| (), || None).1
    }

    /// Returns the file's copy of `pid` and its judgement as [`Pager::read_judged`] does, `None`
    /// when the device failed the read.
    #[cfg(any(test, feature = "testing"))]
    pub fn read_judged_tested(&self, pid: Pid) -> Option<(Judged, AlignedBuf)> {
        match self.read_judged(pid) {
            JudgedRead::Unread => None,
            JudgedRead::Read(judged, copy) => Some((judged, copy)),
        }
    }

    /// Returns the file's copy of `pid` with `verify`'s judgement of it, which checks the copy
    /// while the database is held quarantined as well.
    ///
    /// Preconditions: as for [`Pager::file_end`].
    pub(in crate::storage) fn read_verified(&self, pid: Pid) -> JudgedRead {
        self.read_as(pid, |_| (), || Against::Verify).1
    }

    /// Returns what `see` returns of the file's copy of `pid` as read, empty when it cannot be
    /// read, and the copy as `see` left it with a read's judgement of it, behind when below the
    /// LSN `pool` returns, that of the pool's copy the caller holds latched.
    ///
    /// Preconditions: as for [`Pager::file_end`].
    pub(in crate::storage) fn read_seen<T>(
        &self,
        pid: Pid,
        see: impl FnOnce(&mut [u8]) -> T,
        pool: impl FnOnce() -> Option<Lsn>,
    ) -> (T, JudgedRead) {
        self.read_as(pid, see, || Against::Read(pool()))
    }

    fn read_as<T>(
        &self,
        pid: Pid,
        see: impl FnOnce(&mut [u8]) -> T,
        against: impl FnOnce() -> Against,
    ) -> (T, JudgedRead) {
        let size = self.page_size();
        let mut read = self
            .io(|d| d.read(self.data(), pid.get() * size as u64, size))
            .ok()
            .map(|(buf, _)| buf);
        let seen = match &mut read {
            Some(buf) => see(buf),
            None => see(&mut []),
        };
        // `against` may latch the page, which must not happen under the evidence lock.
        let (against, end) = (against(), self.file_end(pid));
        let mut evidence = self.evidence();
        evidence.note_read(pid, against, read.is_none());
        let judged = match read {
            Some(buf) => {
                let file = FileCopy {
                    lsn: page::lsn(&buf),
                    verdict: page::verify(pid, &buf),
                };
                JudgedRead::Read(evidence.judge(pid, file, against, end), buf)
            }
            None => JudgedRead::Unread,
        };
        (seen, judged)
    }

    /// End recovery: set each page's expected LSN from the page LSN map, then the retained log,
    /// a record before a gap or a damaged batch as a least LSN. Turn the gate off, setting none,
    /// when the log directory, a segment or a block of the retained log cannot be read. Set only
    /// the retained log's, unproven, when a map page cannot be read or is refused, failing in the
    /// first case. Unproven when the log cannot prove a record before the end recovery kept. Returns
    /// it with each life the retained log holds and the LSN of a batch of it.
    pub(in crate::storage) fn arm(&self) -> (Arming, BTreeMap<Life, Lsn>) {
        match self.expected() {
            Ok(Readings {
                expected,
                arming,
                log,
                lives,
            }) => {
                let mut e = self.evidence();
                e.gate = Gate::Armed(expected);
                e.armed_log = Some(log);
                (arming, lives)
            }
            Err(why) => (self.unarmed_by(why), BTreeMap::new()),
        }
    }

    /// Returns what [`arm`](Self::arm) goes by, or the read of the log that failed.
    fn expected(&self) -> Result<Readings, Unarmed> {
        let (folded, map) = match self.map_entries() {
            Ok(folded) => (folded, Ok(())),
            Err(e) => (Vec::new(), Err(e)),
        };
        let end = self.evidence().recovered();
        let mut reading = LogReading::default();
        let (log, findings) = match self.load_log() {
            Ok((_pin, mut img)) => retained(&mut img, end, &mut reading),
            Err((path, error)) => return Err(Unarmed::Log { path, error }),
        };
        let read = reading.into_log(end, findings.iter(), true).for_pages();
        if let Some(lsn) = log.unreadable {
            return Err(Unarmed::LogBlock(lsn));
        }
        let gapless = log.gap.is_none();
        let proven = gapless && map.is_ok();
        let mut expected = Expected {
            folded,
            logged: HashMap::new(),
            proven,
            checks: proven,
            covered: (gapless && log.first.is_none_or(|f| f <= end)).then_some(end),
            complete: gapless && log.first.is_none_or(|f| f == Lsn::MIN),
        };
        for (pid, lsn) in log.last {
            expected.raise(pid, read_past(log.gap, lsn));
        }
        let arming = match map {
            Err(err) if err.damage == Damage::Unreadable => Arming::Failed(Unarmed::Page(err)),
            Err(err) => Arming::Unproven(Some(err)),
            Ok(()) if gapless => Arming::Proven,
            Ok(()) => Arming::Unproven(None),
        };
        Ok(Readings {
            expected,
            arming,
            log: read,
            lives: log.lives,
        })
    }

    /// Check every page read from now on against its expected LSN and the damage list, whether or
    /// not the open could: arm a gate that checks no read from the page LSN map and the retained
    /// log, read again, drop each page the pool holds unchecked, and read the damage list. Do
    /// nothing when the open armed the gate and read the list.
    ///
    /// Fail with the read of these the device failed, or when a map page or the list page is
    /// damaged or the list ran out of room. A gap in the retained log leaves each page a least LSN.
    pub fn check_reads(&self) -> Result<(), Uncheckable> {
        if self.checks_reads() {
            return Ok(());
        }
        let armed = matches!(&self.evidence().gate, Gate::Armed(e) if e.checks);
        if !armed {
            let Readings {
                mut expected,
                arming,
                ..
            } = self.expected().map_err(Uncheckable::Unread)?;
            match arming {
                Arming::Proven | Arming::Unproven(None) => {}
                Arming::Unproven(Some(e)) => return Err(e.into()),
                Arming::Failed(why) => return Err(Uncheckable::Unread(why)),
            }
            (expected.proven, expected.checks) = (false, true);
            self.evidence().gate = Gate::Armed(expected);
        }
        // The first pass drops every bitmap page read unchecked, the second each page read since
        // that one of them called free.
        for _ in 0..2 {
            let unchecked = self.evidence().unchecked.clone();
            for pid in unchecked {
                self.drop_copy(pid);
            }
        }
        self.check_damage_list()
    }

    fn unarmed_by(&self, why: Unarmed) -> Arming {
        self.evidence().gate = Gate::Off;
        Arming::Failed(why)
    }

    /// Keep `why` as the reason the gate is not armed for this open, unless one is kept, and
    /// write neither the marks nor the damage list from now on.
    pub(crate) fn keep_unarmed(&self, why: Unarmed) {
        self.evidence().unarmed.get_or_insert(why);
        self.marks().unarm(self.rt());
    }

    /// Returns why every call but `verify` and `dump` fails on this open, `None` once the open
    /// armed the read-in gate and read the damage list.
    pub fn unarmed(&self) -> Option<Unarmed> {
        self.evidence().unarmed.clone()
    }

    /// Returns [`Pager::unarmed`] after one more attempt at what failed: the reads of the arm, or
    /// the read of the damage list. A page whose read failed is read from the file again. An
    /// attempt that succeeds leaves [`Unarmed::Late`] and the gate off.
    pub fn rearm(&self) -> Option<Unarmed> {
        let failed = self.unarmed()?;
        if let Unarmed::Page(e) = failed
            && self.refusal(e.pid) == Some(Damage::Unreadable)
        {
            self.evidence().lift(e.pid);
        }
        let again = match failed {
            Unarmed::Late => return Some(Unarmed::Late),
            Unarmed::Page(e) if e.pid == self.damage_list_page() => {
                self.read(e.pid).err().map(Unarmed::Page)
            }
            _ => match self.expected() {
                Ok(Readings {
                    arming: Arming::Failed(why),
                    ..
                })
                | Err(why) => Some(why),
                Ok(_) => None,
            },
        };
        let now = again.unwrap_or(Unarmed::Late);
        self.evidence().unarmed = Some(now.clone());
        Some(now)
    }
}

/// What the retained log holds of every page to the end of the log recovery kept.
#[derive(Debug)]
struct Retained {
    /// The LSN of the first batch read of each life.
    lives: BTreeMap<Life, Lsn>,
    /// The LSN of the last record read of each page.
    last: BTreeMap<Pid, Lsn>,
    /// The LSN of the first batch.
    first: Option<Lsn>,
    /// The last LSN before the end that the log cannot prove: a gap, a missing or damaged block,
    /// or a batch whose records do not decode.
    gap: Option<Lsn>,
    /// The first LSN before the end in a block the device could not read.
    unreadable: Option<Lsn>,
}

/// Returns what the retained log of `img` holds before `end`, the end of the log recovery kept,
/// decoding one record at a time. Past a gap the records read go on; from a batch any of whose
/// records does not decode in whole, none do, so no page of it or of a later batch counts.
fn retained<S: LogSource>(
    img: &mut LogImage<S>,
    end: Lsn,
    reading: &mut LogReading,
) -> (Retained, Vec<LogFinding>) {
    let mut last = BTreeMap::new();
    let Some(first) = img.first_batch() else {
        return (
            Retained {
                lives: BTreeMap::new(),
                last,
                first: None,
                gap: (end != Lsn::MIN).then_some(end),
                unreadable: None,
            },
            Vec::new(),
        );
    };
    let block = img.block();
    let (mut undecoded, mut lives) = (None, BTreeMap::new());
    let s = scan(img, first, Mode::Before(end), |batch, after_gap| {
        let counts = batch.start() < end && undecoded.is_none();
        lives.entry(batch.life()).or_insert(batch.start());
        let whole = reading.visit(batch, after_gap, block, |pid, lsn| {
            if counts {
                last.insert(pid, lsn);
            }
        });
        if counts && !whole {
            undecoded = Some(batch.start());
        }
    });
    let before = || s.findings.iter().filter(|f| f.lsn < end);
    let unreadable = |f: &&LogFinding| f.problem == LogProblem::Unreadable;
    let found = before().filter(|f| !unreadable(f)).map(|f| f.lsn);
    let retained = Retained {
        lives,
        last,
        first: Some(first),
        gap: found
            .chain((s.end < end).then_some(s.end))
            .chain(undecoded)
            .max(),
        unreadable: before().filter(unreadable).map(|f| f.lsn).min(),
    };
    (retained, s.findings)
}
