//! The windows of `sys::query_windows`: the thread that closes each window as it ends and keeps
//! its rows in the file, the deletion of windows past their retention, and the reads of the rows
//! the file holds.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use adtb_lang::ids::{engine_ctor, engine_rel, held_id};
use adtb_lang::schema::Schema;
use adtb_store::daemon::{Daemon, Role};
use adtb_sys::gated::GatedWeak;
use adtb_sys::lock::Lock;

use crate::catalog::{KeptRow, Reading, Rot, engine_relation, saturated};
use crate::exec::Val;
use crate::ranks;
use crate::runtime::Runtime;
use crate::write::{self, WindowLayout, WindowRow, WindowSource};

use super::cause::{Corruption, Failure};
use super::server::{Next, Purge};
use super::settings::{Settings, StatsWindows};
use super::verify::Verifier;
use super::{Engine, Error, OpenError, OpenOptions, corrupt, micros};

/// How long the thread waits before it looks again while no window is open.
const IDLE: Duration = Duration::from_secs(1);

/// The longest the thread waits before it looks at the settings again.
const LOOKS: Duration = Duration::from_secs(60);

/// Returns the group of the kept rows of the window from `start`.
fn group(start: i64) -> String {
    format!("window {start}")
}

/// Returns the windows of relation `relation` that `kept` holds, by start, or the first kept row
/// of the relation that names no `QueryWindow`, whose fields are not those a window's row is
/// written as, or whose group is not the one of its start.
fn windows_of(kept: &[KeptRow], relation: u64) -> Result<BTreeMap<i64, Vec<WindowRow>>, &KeptRow> {
    let mut out: BTreeMap<i64, Vec<WindowRow>> = BTreeMap::new();
    for row in kept.iter().filter(|k| k.relation == relation) {
        let read = (row.ctor == Some(engine_ctor::QUERY_WINDOW))
            .then(|| WindowRow::read(&row.fields))
            .flatten()
            .filter(|w| row.group == group(w.start()))
            .ok_or(row)?;
        out.entry(read.start()).or_default().push(read);
    }
    Ok(out)
}

/// Returns the rot of a kept row that is not a row of a window.
fn not_a_window() -> Rot {
    Rot::CatalogRow {
        row: "sys::query_windows".into(),
        detail: "is not a row of a window as the engine writes it".into(),
    }
}

/// Returns the instant the last of `rows` ends.
fn ends(rows: &[WindowRow]) -> i64 {
    rows.iter().map(WindowRow::end).max().unwrap_or(i64::MIN)
}

/// A window closed or held, `end` past its last instant.
#[derive(Clone, Copy, Debug)]
struct Ended {
    start: i64,
    end: i64,
}

/// What the file held of `sys::query_windows` as the database opened.
#[derive(Debug, Default)]
pub(super) struct Held {
    /// The last window held.
    last: Option<Ended>,
    /// The earliest end of a window held.
    oldest: Option<i64>,
}

impl Held {
    /// Returns what `kept` holds of `sys::query_windows` of `schema`.
    ///
    /// Fail with `Corrupt` naming the row when a kept row of the relation names no
    /// `QueryWindow`, its fields are not those a window's row is written as, or its group is not
    /// the one of its start.
    pub(super) fn of(kept: &[KeptRow], schema: &Schema) -> Result<Held, OpenError> {
        let table = engine_relation(schema, engine_rel::QUERY_WINDOWS);
        let id = held_id(schema.ids().relation_id(table)).raw();
        let windows = windows_of(kept, id)
            .map_err(|row| corrupt(Corruption::Finding(row.clone(), not_a_window())))?;
        Ok(Held {
            last: (windows.last_key_value()).map(|(&s, rows)| Ended {
                start: s,
                end: ends(rows),
            }),
            oldest: windows.values().map(|rows| ends(rows)).min(),
        })
    }
}

/// The open window.
#[derive(Clone, Copy, Debug)]
struct Opened {
    start: i64,
    length: i64,
}

/// Where the windows are, in microseconds.
#[derive(Debug)]
struct State {
    /// The open window, `None` while the length setting is 0.
    open: Option<Opened>,
    /// The length a window opening now takes, and how long past its end a window is kept.
    length: i64,
    keep: i64,
    /// The last window closed or held.
    last: Option<Ended>,
    /// The earliest end of a window the file holds, `None` when it holds none.
    oldest: Option<i64>,
    /// The rows of each window closed that the file does not hold yet, by start.
    owed: BTreeMap<i64, Vec<WindowRow>>,
}

/// The windows of query statistics of one open database.
pub(super) struct Windows<R: Runtime> {
    verifier: Arc<Verifier<R>>,
    relation: u64,
    layout: WindowLayout,
    state: Lock<State>,
    ticker: Lock<Option<Arc<Daemon<R>>>>,
    /// Whether the thread runs.
    starts: bool,
    /// The engine whose records of requests the thread purges, and when it does next.
    engine: Lock<GatedWeak<Engine<R>>>,
    purges: Lock<Next>,
}

impl<R: Runtime> std::fmt::Debug for Windows<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Windows")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// The reads of `sys::query_windows` of one database, while its windows are not dropped.
struct Source<R: Runtime>(Weak<Windows<R>>);

impl<R: Runtime> WindowSource for Source<R> {
    fn rows(&self) -> Option<Result<BTreeSet<Val>, write::Error>> {
        Some(self.0.upgrade()?.rows())
    }
}

impl<R: Runtime> Windows<R> {
    /// Returns the windows of a database that opened holding `held`, under `settings`, the first
    /// window open from now and starting after every window held, and its reads watched.
    ///
    /// Fail with `Corrupt` when the file's schema does not declare `sys::QueryWindow` as the engine names
    /// it.
    pub(super) fn opened(
        verifier: &Arc<Verifier<R>>,
        held: Held,
        options: &OpenOptions,
        settings: &Settings,
    ) -> Result<Arc<Windows<R>>, OpenError> {
        let schema = verifier.catalog.schema();
        let table = engine_relation(schema, engine_rel::QUERY_WINDOWS);
        let layout = WindowLayout::new(schema).map_err(corrupt)?;
        let StatsWindows { length, keep } = settings.stats();
        let now = micros(verifier.pager.wall());
        let mut state = State {
            open: None,
            length: saturated(length.as_micros()),
            keep: saturated(keep.as_micros()),
            last: held.last,
            oldest: held.oldest,
            owed: BTreeMap::new(),
        };
        state.open = state.opening(now);
        let windows = Arc::new(Windows {
            relation: held_id(schema.ids().relation_id(table)).raw(),
            verifier: verifier.clone(),
            layout,
            state: Lock::ranked(ranks::WINDOWS, state),
            ticker: Lock::ranked(ranks::SLOT, None),
            starts: options.starts(Role::Windows),
            engine: Lock::new(GatedWeak::new()),
            purges: Lock::new(Next::At(verifier.rt.now())),
        });
        (verifier.db).watch_windows(Arc::new(Source(Arc::downgrade(&windows))));
        Ok(windows)
    }

    /// Start the thread, when the options of the open say so, purging the records of requests of
    /// `engine`, the one these windows are of, at once.
    pub(super) fn serve(self: &Arc<Self>, engine: GatedWeak<Engine<R>>) {
        *self.engine.lock(&self.verifier.rt) = engine;
        if self.starts {
            self.start();
        }
    }

    /// Go on with `purge` when it is due.
    fn purge(&self, purge: &mut Purge<R>) {
        let rt = &self.verifier.rt;
        if !self.until_purge().is_zero() {
            return;
        }
        let engine = self.engine.lock(rt).clone();
        let stopped = || (self.ticker.lock(rt).as_ref()).is_some_and(|t| t.stopped());
        let next = purge.run(rt, &engine, &stopped);
        *self.purges.lock(rt) = next;
    }

    /// Start the thread that closes each window as it ends and purges the records of requests,
    /// unless it runs.
    fn start(self: &Arc<Self>) {
        let rt = self.verifier.rt.clone();
        let every = self.clone();
        let step = self.clone();
        let mut ticker = self.ticker.lock(&rt);
        if ticker.is_none() {
            let standstill = self.verifier.db.txns().standstill();
            let daemon = Daemon::changing(rt.clone(), Role::Windows, standstill);
            let mut purge = Purge::new();
            let every = move || Some(every.until_due().min(every.until_purge()).min(LOOKS));
            *ticker = Some(daemon.ticking(every, move |_| {
                step.tick();
                step.purge(&mut purge);
            }));
        }
    }

    /// Stop the thread that closes each window, waiting for it to return.
    pub(super) fn stop(&self) {
        let ticker = self.ticker.lock(&self.verifier.rt).clone();
        if let Some(t) = ticker {
            t.stop();
        }
    }

    /// Take `length` and `keep` as the window length and how long a window is kept from its next
    /// deletion on. A changed length closes the open window now and writes it as
    /// [`Windows::close_early`] does, opens the next of the new length, none at 0, and drops the
    /// counts made while no window was open. A failed write stays owed to the next tick.
    pub(super) fn configure(&self, length: Duration, keep: Duration) {
        let now = micros(self.verifier.pager.wall());
        let mut st = self.state.lock(&self.verifier.rt);
        let length = saturated(length.as_micros());
        st.keep = saturated(keep.as_micros());
        if length == st.length {
            return;
        }
        st.length = length;
        match st.open {
            Some(Opened { start, .. }) => {
                self.close(&mut st, start, now.saturating_sub(start).max(0));
            }
            None => drop(self.verifier.db.close_window(now, 0)),
        }
        st.open = st.opening(now);
        // A failed write stays owed and the next tick writes it.
        drop(self.keep(&mut st, now, false));
    }

    /// Returns how long until the purge goes on, by the `RequestWindow` setting as it is now.
    fn until_purge(&self) -> Duration {
        let Verifier { rt, db, .. } = &*self.verifier;
        let next = *self.purges.lock(rt);
        let at = match next {
            Next::At(at) => at,
            Next::Period(began) => began + db.requests_period(),
        };
        at.saturating_since(rt.now())
    }

    /// Returns how long until the open window ends.
    fn until_due(&self) -> Duration {
        let now = micros(self.verifier.pager.wall());
        let st = self.state.lock(&self.verifier.rt);
        match st.open {
            Some(Opened { start, length }) => {
                let left = start.saturating_add(length).saturating_sub(now);
                Duration::from_micros(left.max(0).unsigned_abs())
            }
            None => IDLE,
        }
    }

    /// Close the open window when it has ended, opening the next, and keep in the file what
    /// is owed to it.
    fn tick(&self) {
        let now = micros(self.verifier.pager.wall());
        let mut st = self.state.lock(&self.verifier.rt);
        match st.open {
            Some(Opened { start, length }) if start.saturating_add(length) <= now => {
                self.close(&mut st, start, length);
                let end = start.saturating_add(length);
                st.open = (st.length > 0).then(|| {
                    let skipped = now.saturating_sub(end) / st.length;
                    Opened {
                        start: end.saturating_add(skipped * st.length),
                        length: st.length,
                    }
                });
            }
            Some(_) => {}
            None => {
                self.verifier.db.close_window(now, 0);
                st.open = st.opening(now);
            }
        }
        // A failed write stays owed and the next tick writes it.
        drop(self.keep(&mut st, now, true));
    }

    /// Close the open window now, before it ends, keep it in the file and open the next from now.
    ///
    /// Fail with `Storage` naming the windows when their write fails; they stay owed to the next
    /// tick.
    pub(super) fn close_early(&self) -> Result<(), Error> {
        let now = micros(self.verifier.pager.wall());
        let mut st = self.state.lock(&self.verifier.rt);
        if let Some(Opened { start, .. }) = st.open {
            self.close(&mut st, start, now.saturating_sub(start).max(0));
        }
        st.open = st.opening(now);
        self.keep(&mut st, now, false)
            .map_err(|detail| Error::storage(Failure::Windows(detail)))
    }

    /// Owe the file the rows of the window from `start` of length `length`.
    fn close(&self, st: &mut State, start: i64, length: i64) {
        let rows = self.verifier.db.close_window(start, length);
        st.last = Some(Ended {
            start,
            end: start.saturating_add(length),
        });
        if !rows.is_empty() {
            st.owed.insert(start, rows);
        }
    }

    /// Write each window owed to the file and, when `expire`, delete from it each window that
    /// ended more than the retention before `now`. While the database keeps nothing, drop the
    /// windows owed instead.
    ///
    /// Fail with the detail of the read or write that failed; the windows stay owed.
    fn keep(&self, st: &mut State, now: i64, expire: bool) -> Result<(), String> {
        let cutoff = now.saturating_sub(st.keep);
        st.owed.retain(|_, rows| ends(rows) > cutoff);
        if !self.verifier.keeps() {
            st.owed.clear();
            return Ok(());
        }
        let mut gone = Vec::new();
        let mut oldest = st.oldest;
        if expire && st.oldest.is_some_and(|o| o <= cutoff) {
            let held = self
                .kept_windows()
                .map_err(|e| crate::catalog::detail(&e))?;
            let (old, kept): (Vec<_>, Vec<_>) =
                (held.iter()).partition(|(_, rows)| ends(rows) <= cutoff);
            gone = old.into_iter().map(|(&s, _)| s).collect();
            oldest = kept.into_iter().map(|(_, rows)| ends(rows)).min();
            if gone.is_empty() {
                st.oldest = oldest;
            }
        }
        if gone.is_empty() && st.owed.is_empty() {
            return Ok(());
        }
        let owed: Vec<(i64, Vec<KeptRow>)> = (st.owed.iter())
            .map(|(&s, rows)| (s, self.kept_rows(s, rows)))
            .collect();
        self.write(&gone, &owed)?;
        let owed_oldest = st.owed.values().map(|rows| ends(rows)).min();
        st.oldest = oldest.into_iter().chain(owed_oldest).min();
        st.owed.clear();
        Ok(())
    }

    /// Returns the windows the file holds, by start.
    fn kept_windows(&self) -> Result<BTreeMap<i64, Vec<WindowRow>>, crate::catalog::Error> {
        let v = &self.verifier;
        let kept = (v.catalog).kept(&mut Reading::default(), &v.pager, v.db.txns())?;
        windows_of(&kept, self.relation).map_err(|_| crate::catalog::Error::Corrupt(not_a_window()))
    }

    /// Returns the rows of `sys::query_windows`: those of each window the file holds and of each
    /// closed window owed to it.
    fn rows(&self) -> Result<BTreeSet<Val>, write::Error> {
        let mut out: BTreeSet<Val> = {
            let st = self.state.lock(&self.verifier.rt);
            (st.owed.values().flatten())
                .map(|r| r.val(&self.layout))
                .collect()
        };
        for rows in self.kept_windows()?.values() {
            out.extend(rows.iter().map(|r| r.val(&self.layout)));
        }
        Ok(out)
    }

    /// Returns the kept rows holding `rows`, the window from `start`.
    fn kept_rows(&self, start: i64, rows: &[WindowRow]) -> Vec<KeptRow> {
        (rows.iter())
            .map(|r| KeptRow {
                relation: self.relation,
                group: group(start),
                ctor: Some(engine_ctor::QUERY_WINDOW),
                fields: r.kept(),
            })
            .collect()
    }

    /// Delete from the file the windows from `gone` and write the rows of `owed`, in one
    /// transaction.
    ///
    /// Fail with the detail of the failure when it does not commit.
    fn write(&self, gone: &[i64], owed: &[(i64, Vec<KeptRow>)]) -> Result<(), String> {
        let v = &self.verifier;
        v.write_kept(|w| {
            let txns = v.db.txns();
            for &s in gone {
                (v.catalog).replace_kept(&v.pager, txns, w, self.relation, &group(s), &[])?;
            }
            for (s, rows) in owed {
                (v.catalog).replace_kept(&v.pager, txns, w, self.relation, &group(*s), rows)?;
            }
            Ok(())
        })
    }
}

impl State {
    /// Returns the window opening at `now`: of the length setting, starting after the last window
    /// closed or held, `None` for a length of 0.
    fn opening(&self, now: i64) -> Option<Opened> {
        let start = match self.last {
            Some(Ended { start: s, end }) => now.max(end).max(s.saturating_add(1)),
            None => now,
        };
        (self.length > 0).then_some(Opened {
            start,
            length: self.length,
        })
    }
}
