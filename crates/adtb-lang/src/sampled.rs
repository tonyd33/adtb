//! Count the hits of the front end's caches and choose which of them to check against the
//! result computed again.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The share of hits checked: one in this many.
const EVERY: u64 = 16;

thread_local! {
    static EVERY_HIT: Cell<bool> = const { Cell::new(false) };
    /// The hits of each sampler on this thread, by its index.
    static HITS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// The hits of one cache, and how many of them were checked.
#[derive(Debug)]
pub(crate) struct Sampler {
    index: usize,
    checked: AtomicU64,
}

impl Sampler {
    const fn new(index: usize) -> Sampler {
        Sampler {
            index,
            checked: AtomicU64::new(0),
        }
    }

    /// Count a hit on this thread. Returns whether to check it: every hit inside
    /// [`checking_every_hit`], and after [`sample_hits`] the first hit of this cache on the
    /// thread and every sixteenth after.
    pub(crate) fn due(&self) -> bool {
        let n = HITS.with(|h| {
            let mut h = h.borrow_mut();
            if h.len() <= self.index {
                h.resize(self.index + 1, 0);
            }
            h[self.index] += 1;
            h[self.index] - 1
        });
        let due = EVERY_HIT.with(Cell::get)
            || (SAMPLING.load(Ordering::Relaxed) && n.is_multiple_of(EVERY));
        if due {
            self.checked.fetch_add(1, Ordering::Relaxed);
        }
        due
    }

    /// Returns how many hits this process checked.
    pub(crate) fn checked(&self) -> u64 {
        self.checked.load(Ordering::Relaxed)
    }
}

/// The hits of the build memo of a source.
pub(crate) static BUILDS: Sampler = Sampler::new(0);

/// The builds of a migration's model that extend the one before.
pub(crate) static EXTENDED: Sampler = Sampler::new(1);

/// The uses of a logged migration's held replay.
pub(crate) static REPLAYS: Sampler = Sampler::new(2);

/// The declarations judged alone.
pub(crate) static ALONE: Sampler = Sampler::new(3);

/// The schemas of the steps of a migration's operators.
pub(crate) static STEPS: Sampler = Sampler::new(4);

/// The models a source holds of its declarations.
pub(crate) static LIFTED: Sampler = Sampler::new(5);

/// The copies of a migration's text no operator since the build that named them may name otherwise.
pub(crate) static NAMED: Sampler = Sampler::new(6);

/// Returns how many hits of each cache this process checked, by what a check of one compares.
pub fn checked() -> [(&'static str, u64); 7] {
    [
        (
            "a source's build memo hit checked against an uncached build",
            &BUILDS,
        ),
        (
            "a model's build extending the one before checked against a build of the whole",
            &EXTENDED,
        ),
        (
            "a held replay of a logged migration checked against the migration applied again",
            &REPLAYS,
        ),
        (
            "a declaration judged alone checked against the judging of the whole",
            &ALONE,
        ),
        ("a step's schema checked against its source's", &STEPS),
        (
            "a source's model checked against its declarations lifted",
            &LIFTED,
        ),
        (
            "the names held for a copy checked against a later build's",
            &NAMED,
        ),
    ]
    .map(|(what, hits)| (what, hits.checked()))
}

/// Whether hits outside [`checking_every_hit`] are sampled, as they are in every unit test of this
/// crate.
static SAMPLING: AtomicBool = AtomicBool::new(cfg!(test));

/// Sample the hits every thread of this process makes from now on.
pub fn sample_hits() {
    SAMPLING.store(true, Ordering::Relaxed);
}

/// Run `f`, checking every hit this thread makes while it runs.
pub fn checking_every_hit<T>(f: impl FnOnce() -> T) -> T {
    let was = EVERY_HIT.with(|e| e.replace(true));
    let out = f();
    EVERY_HIT.with(|e| e.set(was));
    out
}
