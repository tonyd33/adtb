//! A model of the query memory budget's admission queue, written from its stated rules over a
//! plain list of calls in the queue's order, for tests that judge the engine's queue by it.
//!
//! The rules: a call is refused as too large when its bytes alone pass the queue's byte bound.
//! The queue is walked in order, highest class first, then highest stated rank, then earliest
//! transaction start, then earliest request. A call whose grant, cut to its bundle's memory
//! quota, does not fit the budget stops the walk: every call behind it waits. A call that fits
//! the budget but not its bundle's quota in bytes, or finds no free worker of its bundle, waits,
//! and every later call of its bundle with it; calls of other bundles pass. Every other call
//! runs, occupying every free worker of its bundle. A call that does not run at once is refused
//! as overloaded when the queue already held its bound of calls or the call's bytes would pass
//! its byte bound, and the queue is left as it was; else it waits.

use std::collections::BTreeMap;

/// A call as the queue orders it: class and rank, higher first, then start and sequence,
/// earlier first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Call {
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

/// A case the rules name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Case {
    Waits,
    AdmittedOnRelease,
    Overloaded,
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

/// The queue: its budget, its bounds, the bundles' quotas, the running calls with the workers
/// each occupies, and the waiting calls in order.
#[derive(Debug)]
pub struct Queue {
    limit: usize,
    entries: usize,
    byte_bound: usize,
    /// Each bundle's most bytes its running calls' grants hold together and most workers they
    /// occupy, each unbounded when `None`.
    quotas: Vec<(Option<usize>, Option<usize>)>,
    running: Vec<(Call, usize)>,
    waiting: Vec<Call>,
    met: Met,
}

impl Queue {
    /// Returns an empty queue over a budget of `limit` bytes, holding at most `entries` waiting
    /// calls and `byte_bound` of their bytes, whose bundle `b` has the quota `quotas[b]` of
    /// bytes and workers.
    pub fn new(
        limit: usize,
        (entries, byte_bound): (usize, usize),
        quotas: Vec<(Option<usize>, Option<usize>)>,
    ) -> Queue {
        Queue {
            limit,
            entries,
            byte_bound,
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

    /// Answer a request of the call `seq` of class `class`, stating `rank`, whose transaction
    /// began at `start`, asking `grant` bytes and holding `bytes` while it waits, of `bundle`
    /// if any; run every call the rules then let run.
    pub fn request(
        &mut self,
        seq: u64,
        (class, rank, start): (u8, u8, u64),
        (grant, bytes): (usize, usize),
        bundle: Option<usize>,
    ) -> Answer {
        let c = Call {
            class,
            rank,
            start,
            seq,
            grant,
            bytes,
            bundle,
        };
        if c.bytes > self.byte_bound {
            self.met.meet(Case::TooLarge, 1);
            return Answer::TooLarge;
        }
        let held: usize = self.waiting.iter().map(|w| w.bytes).sum();
        let full = self.waiting.len() >= self.entries || held + c.bytes > self.byte_bound;
        let (running, waiting) = (self.running.clone(), self.waiting.clone());
        let at = self.waiting.iter().position(|w| c.before(w));
        self.waiting.insert(at.unwrap_or(self.waiting.len()), c);
        let ran = self.walk();
        if let Some((_, workers)) = ran.iter().find(|(r, _)| r.seq == c.seq) {
            return Answer::Runs(*workers);
        }
        if full {
            // Restore the queue a refused call never joined.
            (self.running, self.waiting) = (running, waiting);
            self.met.meet(Case::Overloaded, 1);
            return Answer::Overloaded;
        }
        self.met.meet(Case::Waits, 1);
        Answer::Waits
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
