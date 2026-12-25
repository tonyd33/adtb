//! Models of the engine's two admission queues, that of the calls not yet started and that of the
//! query memory budget, written from their stated rules over plain lists of calls, for tests that
//! judge the engine's queues by them.
//!
//! The rules of both: a call that holds more than half the queue's byte bound is refused as too
//! large. A call is refused as overloaded when, with it counted, the calls of its caller in the
//! queue hold more than stays free, in calls or in bytes. A call that resumes is refused so only
//! when the queue would pass its whole bound, and one admitted past the bounds never; each counts
//! for its caller.
//!
//! The rules of the budget's: the queue is walked in order, highest class first, then highest
//! stated rank, then earliest transaction start, then earliest request. A call whose grant, cut to
//! its bundle's memory quota, does not fit the budget stops the walk: every call behind it waits. A
//! call that fits the budget but not its bundle's quota in bytes, or finds no free worker of its
//! bundle, waits, and every later call of its bundle with it; calls of other bundles pass. Every
//! other call runs, occupying every free worker of its bundle, whatever its caller holds. A call
//! that does not run at once waits, or is refused as overloaded, and the queue is left as it was.

use std::collections::BTreeMap;

/// Whose a request is, by a number no other caller has, and how it asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct By {
    pub caller: u64,
    pub asks: Asks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asks {
    /// As a new call.
    New,
    /// As a call that ran before.
    Again,
    /// Past the bounds.
    Past,
}

/// What bounds a queue: its calls and their bytes.
type Bounds = (usize, usize);

/// Returns the case that refuses a request holding `bytes` by `by` of a queue within `bounds`
/// whose calls are `held`, each its caller and bytes.
fn refuses(
    (entries, byte_bound): Bounds,
    held: &[(u64, usize)],
    by: By,
    bytes: usize,
    met: &mut Met,
) -> Option<Case> {
    if by.asks == Asks::Past {
        return None;
    }
    if bytes * 2 > byte_bound {
        return Some(Case::TooLarge);
    }
    let sum = |calls: Vec<usize>| (calls.len() + 1, calls.iter().sum::<usize>() + bytes);
    let (calls, all) = sum(held.iter().map(|h| h.1).collect());
    if calls > entries || all > byte_bound {
        return Some(Case::Overloaded);
    }
    let mine = held.iter().filter(|h| h.0 == by.caller);
    let (my_calls, my_bytes) = sum(mine.map(|h| h.1).collect());
    let case = if my_calls > entries - calls {
        Case::ShareOfCalls
    } else if my_bytes > byte_bound - all {
        Case::ShareOfBytes
    } else {
        return None;
    };
    if by.asks == Asks::Again {
        met.meet(Case::PastItsShare, 1);
        return None;
    }
    Some(case)
}

/// A call as the queue orders it: class and rank, higher first, then start and sequence,
/// earlier first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Call {
    caller: u64,
    class: u8,
    rank: u8,
    start: u64,
    seq: u64,
    grant: usize,
    /// The bytes the call holds while it waits.
    bytes: usize,
    bundle: Option<usize>,
}

impl Call {
    fn before(&self, other: &Call) -> bool {
        (other.class, other.rank, self.start, self.seq)
            < (self.class, self.rank, other.start, other.seq)
    }
}

/// What the queue answers a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The call runs at once, occupying this many workers of its bundle.
    Runs(usize),
    Waits,
    Overloaded,
    TooLarge,
}

impl Answer {
    fn of(refused: Option<Case>) -> Answer {
        match refused {
            None => Answer::Waits,
            Some(Case::TooLarge) => Answer::TooLarge,
            Some(_) => Answer::Overloaded,
        }
    }
}

/// A case the rules name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Case {
    Waits,
    AdmittedOnRelease,
    /// A call was refused that would have passed the whole bound.
    Overloaded,
    /// A call was refused that the whole bound had room for, for its caller's share of the calls.
    ShareOfCalls,
    /// As `ShareOfCalls`, for the share of the bytes alone.
    ShareOfBytes,
    /// A call that ran before waits where a new one of its caller would be refused.
    PastItsShare,
    TooLarge,
    QuotaBytesWait,
    QuotaWorkersWait,
    /// A call ran past an earlier call of another bundle its quota held.
    OtherBundlePassed,
    /// A call ran while an earlier call of its class stating a lower rank waited.
    LowerRankPassed,
}

/// How often the queue met each case.
#[derive(Clone, Debug, Default)]
pub struct Met(BTreeMap<Case, usize>);

impl Met {
    pub fn count(&self, case: Case) -> usize {
        self.0.get(&case).copied().unwrap_or(0)
    }

    /// Add the counts of `other` to these.
    pub fn add(&mut self, other: &Met) {
        for (case, n) in &other.0 {
            *self.0.entry(*case).or_default() += n;
        }
    }

    fn meet(&mut self, case: Case, n: usize) {
        *self.0.entry(case).or_default() += n;
    }
}

/// The queue of the calls not yet started: its bounds and each call in it.
#[derive(Debug)]
pub struct Unstarted {
    bounds: Bounds,
    /// The sequence, caller and bytes of each call.
    held: Vec<(u64, u64, usize)>,
    met: Met,
}

impl Unstarted {
    /// Returns an empty queue of at most `bounds` calls and bytes.
    pub fn new(bounds: (usize, usize)) -> Unstarted {
        Unstarted {
            bounds,
            held: Vec::new(),
            met: Met::default(),
        }
    }

    pub fn met(&self) -> &Met {
        &self.met
    }

    /// Answer the call `seq` holding `bytes`, admitted by `by`: it waits or is refused.
    pub fn admit(&mut self, seq: u64, by: By, bytes: usize) -> Answer {
        let held: Vec<_> = self.held.iter().map(|h| (h.1, h.2)).collect();
        let case = refuses(self.bounds, &held, by, bytes, &mut self.met);
        self.met.meet(case.unwrap_or(Case::Waits), 1);
        if case.is_none() {
            self.held.push((seq, by.caller, bytes));
        }
        Answer::of(case)
    }

    /// Take the call `seq` out of the queue: it started or was stopped.
    pub fn leave(&mut self, seq: u64) {
        let before = self.held.len();
        self.held.retain(|h| h.0 != seq);
        assert_eq!(before - 1, self.held.len(), "call {seq} is in the queue");
    }
}

/// The queue: its budget, its bounds, the bundles' quotas, the running calls with the workers
/// each occupies, and the waiting calls in order.
#[derive(Debug)]
pub struct Queue {
    limit: usize,
    bounds: Bounds,
    /// Each bundle's most bytes its running calls' grants hold together and most workers they
    /// occupy, each unbounded when `None`.
    quotas: Vec<(Option<usize>, Option<usize>)>,
    running: Vec<(Call, usize)>,
    waiting: Vec<Call>,
    met: Met,
}

impl Queue {
    /// Returns an empty queue over a budget of `limit` bytes, holding at most `bounds` waiting
    /// calls and bytes, whose bundle `b` has the quota `quotas[b]` of
    /// bytes and workers.
    pub fn new(
        limit: usize,
        bounds: (usize, usize),
        quotas: Vec<(Option<usize>, Option<usize>)>,
    ) -> Queue {
        Queue {
            limit,
            bounds,
            quotas,
            running: Vec::new(),
            waiting: Vec::new(),
            met: Met::default(),
        }
    }

    pub fn met(&self) -> &Met {
        &self.met
    }

    /// Returns each running call's sequence, grant and the workers it occupies.
    pub fn running(&self) -> Vec<(u64, usize, usize)> {
        let grant = |c: &Call| self.grant(c);
        self.running
            .iter()
            .map(|(c, w)| (c.seq, grant(c), *w))
            .collect()
    }

    /// Returns the sequence of each waiting call, in the queue's order.
    pub fn waiting(&self) -> Vec<u64> {
        self.waiting.iter().map(|c| c.seq).collect()
    }

    /// Answer a request by `by` of the call `seq` of class `class`, stating `rank`, whose
    /// transaction began at `start`, asking `grant` bytes and holding `bytes` while it waits, of
    /// `bundle` if any; run every call the rules then let run.
    pub fn request(
        &mut self,
        seq: u64,
        by: By,
        (class, rank, start): (u8, u8, u64),
        (grant, bytes): (usize, usize),
        bundle: Option<usize>,
    ) -> Answer {
        let c = Call {
            caller: by.caller,
            class,
            rank,
            start,
            seq,
            grant,
            bytes,
            bundle,
        };
        let held: Vec<_> = self.waiting.iter().map(|w| (w.caller, w.bytes)).collect();
        let mut met = Met::default();
        let refused = refuses(self.bounds, &held, by, c.bytes, &mut met);
        if refused == Some(Case::TooLarge) {
            self.met.meet(Case::TooLarge, 1);
            return Answer::TooLarge;
        }
        let (running, waiting) = (self.running.clone(), self.waiting.clone());
        let at = self.waiting.iter().position(|w| c.before(w));
        self.waiting.insert(at.unwrap_or(self.waiting.len()), c);
        let ran = self.walk();
        if let Some((_, workers)) = ran.iter().find(|(r, _)| r.seq == c.seq) {
            return Answer::Runs(*workers);
        }
        if refused.is_some() {
            // Restore the queue a refused call never joined.
            (self.running, self.waiting) = (running, waiting);
        }
        self.met.add(&met);
        self.met.meet(refused.unwrap_or(Case::Waits), 1);
        Answer::of(refused)
    }

    /// End the running call `seq`, running every call the rules then let run.
    pub fn release(&mut self, seq: u64) {
        let before = self.running.len();
        self.running.retain(|(r, _)| r.seq != seq);
        assert_eq!(before - 1, self.running.len(), "call {seq} runs");
        let ran = self.walk();
        self.met.meet(Case::AdmittedOnRelease, ran.len());
    }

    /// Withdraw the waiting call `seq`, running every call the rules then let run.
    pub fn withdraw(&mut self, seq: u64) {
        self.waiting.retain(|w| w.seq != seq);
        self.walk();
    }

    /// Returns the grant `c` takes: its own, cut to its bundle's memory quota.
    fn grant(&self, c: &Call) -> usize {
        let quota = c.bundle.and_then(|b| self.quotas[b].0);
        quota.map_or(c.grant, |q| c.grant.min(q))
    }

    /// Walk the waiting calls in order, running each the rules let run.
    fn walk(&mut self) -> Vec<(Call, usize)> {
        let mut ran = Vec::new();
        let mut held_back: Vec<Call> = Vec::new();
        let mut i = 0;
        while i < self.waiting.len() {
            let c = self.waiting[i];
            if held_back.iter().any(|h| h.bundle == c.bundle) {
                i += 1;
                continue;
            }
            let grant = self.grant(&c);
            let granted: usize = self.running.iter().map(|(r, _)| self.grant(r)).sum();
            if granted + grant > self.limit {
                break;
            }
            if let Some(b) = c.bundle {
                let mine = self.running.iter().filter(|(r, _)| r.bundle == Some(b));
                let (bytes, busy) = mine.fold((0, 0), |(n, w), (r, k)| (n + self.grant(r), w + k));
                let (most_bytes, most_workers) = self.quotas[b];
                let wait = if most_bytes.is_some_and(|most| bytes + grant > most) {
                    Some(Case::QuotaBytesWait)
                } else if most_workers.is_some_and(|most| busy >= most) {
                    Some(Case::QuotaWorkersWait)
                } else {
                    None
                };
                if let Some(case) = wait {
                    self.met.meet(case, 1);
                    held_back.push(c);
                    i += 1;
                    continue;
                }
            }
            let workers = c
                .bundle
                .and_then(|b| self.quotas[b].1)
                .map_or(0, |most| most - self.busy(c.bundle));
            self.met.meet(Case::OtherBundlePassed, held_back.len());
            let lower = |w: &Call| w.class == c.class && w.rank < c.rank && w.start < c.start;
            let passed = usize::from(self.waiting.iter().any(lower));
            self.met.meet(Case::LowerRankPassed, passed);
            self.waiting.remove(i);
            self.running.push((c, workers));
            ran.push((c, workers));
        }
        ran
    }

    fn busy(&self, bundle: Option<usize>) -> usize {
        let mine = self.running.iter().filter(|(r, _)| r.bundle == bundle);
        mine.map(|(_, k)| k).sum()
    }
}
