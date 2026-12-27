//! The door a switch of the database shuts while it waits for its moment: what would begin a
//! transaction waits at it, and what the switch waits for passes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adtb_sys::lock::{Lock, LockGuard};

use crate::ranks;
use crate::runtime::{Instant, Runtime};

/// The door of a database, which every engine its switches open in turn shares.
pub(super) struct Door<R: Runtime> {
    rt: R,
    /// How many closings stand, for a look that takes no lock while none does.
    closings: AtomicUsize,
    state: Lock<State>,
}

adtb_sys::debug_name!([R: Runtime] Door<R>);

#[derive(Debug, Default)]
struct State {
    next: u64,
    /// The number of the next place.
    places: u64,
    /// The closings that stand, each with whether it holds back every step of a worker too.
    shut: BTreeMap<u64, bool>,
    waiting: BTreeMap<u64, Waits>,
}

#[derive(Debug)]
struct Waits {
    /// The first closing it does not wait for.
    before: u64,
    /// When it last came to the door.
    came: Instant,
}

/// How long a place stands since it was last looked from. A place whose holder does not come back
/// then keeps no switch from its moment.
const LAPSES: Duration = Duration::from_secs(1);

/// A place at the door, which only the closings that stood as it was taken hold back. Each later
/// closing waits until it has been let go or has lapsed.
#[derive(Debug)]
struct Place<R: Runtime> {
    door: Arc<Door<R>>,
    number: u64,
}

/// How a call or a step of a worker comes to the door, with its place there while it waits.
#[derive(Debug)]
pub(super) struct Entrance<R: Runtime> {
    begins: bool,
    place: Option<Place<R>>,
}

/// The entrance of one handle, shared by the threads that look from it. A clone has one of its own.
#[derive(Debug)]
pub(super) struct OwnEntrance<R: Runtime>(Lock<Entrance<R>>);

/// A closing of the door, which opens it as it drops.
#[derive(Debug)]
pub(super) struct Closing<R: Runtime> {
    door: Arc<Door<R>>,
    number: u64,
}

impl<R: Runtime> Door<R> {
    pub(super) fn new(rt: R) -> Arc<Door<R>> {
        Arc::new(Door {
            rt,
            closings: AtomicUsize::new(0),
            state: Lock::default(),
        })
    }

    fn state(&self) -> LockGuard<'_, State> {
        self.state.lock(&self.rt)
    }

    /// Shut the door until the returned closing drops.
    pub(super) fn shut(self: &Arc<Self>) -> Closing<R> {
        self.closings.fetch_add(1, Ordering::SeqCst);
        let mut s = self.state();
        let number = s.next;
        s.next += 1;
        s.shut.insert(number, false);
        Closing {
            door: self.clone(),
            number,
        }
    }

    /// Returns whether a closing stands.
    pub(super) fn is_shut(&self) -> bool {
        self.closings.load(Ordering::SeqCst) > 0
    }

    /// Returns whether a closing holds back every step of a worker.
    pub(super) fn holds_steps(&self) -> bool {
        self.is_shut() && self.state().shut.values().any(|steps| *steps)
    }
}

impl Waits {
    fn lapsed(&self, now: Instant) -> bool {
        now.saturating_since(self.came) > LAPSES
    }
}

impl<R: Runtime> Entrance<R> {
    /// Returns how what begins a transaction comes to the door.
    #[must_use]
    pub(super) fn beginning() -> Entrance<R> {
        Entrance {
            begins: true,
            place: None,
        }
    }

    /// Returns how what is part of an open transaction, or ends within one step, comes to the
    /// door, which never holds it back.
    #[must_use]
    pub(super) fn within() -> Entrance<R> {
        Entrance {
            begins: false,
            place: None,
        }
    }

    /// Returns whether `door` lets it pass, taking a place when it does not.
    pub(super) fn passes(&mut self, door: &Arc<Door<R>>) -> bool {
        if !self.begins || (self.place.is_none() && !door.is_shut()) {
            return true;
        }
        let came = door.rt.now();
        let mut s = door.state();
        let Some(first) = s.shut.first_key_value().map(|(number, _)| *number) else {
            return true;
        };
        let before = s.next;
        let number = match &self.place {
            Some(p) => p.number,
            None => s.places,
        };
        s.places = s.places.max(number + 1);
        let w = s.waiting.entry(number).or_insert(Waits { before, came });
        if w.lapsed(came) {
            w.before = before;
        }
        w.came = came;
        let passes = first >= w.before;
        drop(s);
        if self.place.is_none() {
            self.place = Some(Place {
                door: door.clone(),
                number,
            });
        }
        passes
    }

    /// Let go of its place, once it is in.
    pub(super) fn entered(&mut self) {
        self.place = None;
    }
}

impl<R: Runtime> OwnEntrance<R> {
    /// Returns the entrance of what begins a transaction.
    pub(super) fn beginning() -> OwnEntrance<R> {
        OwnEntrance(Lock::ranked(ranks::ENTRANCE, Entrance::beginning()))
    }

    /// Come to the door by `comes`, one thread at a time.
    ///
    /// Precondition: `comes` waits for nothing.
    pub(super) fn come<T>(&self, rt: &R, comes: impl FnOnce(&mut Entrance<R>) -> T) -> T {
        comes(&mut self.0.lock(rt))
    }
}

impl<R: Runtime> Clone for OwnEntrance<R> {
    fn clone(&self) -> Self {
        OwnEntrance::beginning()
    }
}

impl<R: Runtime> Drop for Place<R> {
    fn drop(&mut self) {
        self.door.state().waiting.remove(&self.number);
    }
}

impl<R: Runtime> Closing<R> {
    /// Returns whether something that came to the door before this closing has yet to go in.
    pub(super) fn is_behind(&self) -> bool {
        let now = self.door.rt.now();
        let s = self.door.state();
        (s.waiting.values()).any(|w| w.before <= self.number && !w.lapsed(now))
    }

    /// Hold back every step of a worker from now on when `held`, else none.
    pub(super) fn hold_steps(&self, held: bool) {
        self.door.state().shut.insert(self.number, held);
    }
}

impl<R: Runtime> Drop for Closing<R> {
    fn drop(&mut self) {
        self.door.state().shut.remove(&self.number);
        self.door.closings.fetch_sub(1, Ordering::SeqCst);
    }
}
