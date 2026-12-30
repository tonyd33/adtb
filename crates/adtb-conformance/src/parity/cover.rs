//! Which engine scripts of a run go over the wire too: each that shows, in process, what no
//! script before it did.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use adtb_wire::wire::{Limits, Reader, ResultType};

use super::{Completion, Item, Outcome, Run, Tally};

/// Why a case is run in process alone when it shows nothing new.
pub(crate) const COVERED: &str = "it shows nothing that a case before it does not";

/// What the cases decided so far showed, and which they are, by their place in the run. Cases are
/// decided in the order of their places, so that a run leaves out the same ones each time.
#[derive(Debug, Default)]
pub(crate) struct Cover {
    decided: Mutex<Decided>,
    turn: Condvar,
}

#[derive(Debug, Default)]
struct Decided {
    shown: BTreeSet<String>,
    /// The first place not decided, and those after it that are.
    next: usize,
    after: BTreeSet<usize>,
}

impl Cover {
    /// Returns whether the case at `place`, which shows `shown`, shows nothing new, once each case
    /// before it is decided.
    fn leaves_out(&self, place: usize, shown: Vec<String>) -> bool {
        let mut decided = self.decided.lock().unwrap_or_else(PoisonError::into_inner);
        while decided.next < place {
            decided = (self.turn.wait(decided)).unwrap_or_else(PoisonError::into_inner);
        }
        let before = decided.shown.len();
        decided.shown.extend(shown);
        let out = decided.shown.len() == before;
        self.passed(place, decided);
        out
    }

    /// Let the cases after `place` be decided.
    fn passed(&self, place: usize, mut decided: MutexGuard<'_, Decided>) {
        decided.after.insert(place);
        while let Some(first) = decided.after.first().copied()
            && first <= decided.next
        {
            decided.after.pop_first();
            decided.next = decided.next.max(first + 1);
        }
        self.turn.notify_all();
    }
}

thread_local! {
    static CASE: RefCell<Option<(Arc<Cover>, usize)>> = const { RefCell::new(None) };
}

/// Returns what `run` returns, the case at `place` of a run over `cover`, where there is one.
pub(crate) fn covering<T>(cover: Option<&Arc<Cover>>, place: usize, run: impl FnOnce() -> T) -> T {
    struct Done<'c>(Option<&'c Arc<Cover>>, usize);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            CASE.set(None);
            if let Some(cover) = self.0 {
                let decided = cover.decided.lock();
                cover.passed(self.1, decided.unwrap_or_else(PoisonError::into_inner));
            }
        }
    }
    CASE.set(cover.map(|c| (c.clone(), place)));
    let _done = Done(cover, place);
    run()
}

/// Returns the parity of the case running on this thread, observed as `run` in process from steps
/// that show `steps`, when it is not to run over the wire.
pub(crate) fn left_out(run: &Run, steps: impl Iterator<Item = String>) -> Option<Tally> {
    let (cover, place) = CASE.with(|c| c.borrow().clone())?;
    let mut all = shown(run);
    all.extend(steps);
    cover.leaves_out(place, all).then(|| Tally {
        skipped: run.skipped.clone(),
        alone: Some(COVERED.to_owned()),
        ..Tally::default()
    })
}

/// Returns what `run` shows: each operation with its outcome and the one before it, and each pair
/// of type formers that stand together in a result's type.
fn shown(run: &Run) -> Vec<String> {
    let mut out = Vec::new();
    let mut last = "first".to_owned();
    let mut within = "";
    for o in &run.observed {
        let outcome = match &o.outcome {
            Outcome::Failed { shown, .. } => format!("fails {}", words(shown).join(" ")),
            Outcome::Unbound(why) => format!("unbound {}", words(why).join(" ")),
            Outcome::Bound => "bound".to_owned(),
            Outcome::Opened => "opened".to_owned(),
            Outcome::Unsent => "unsent".to_owned(),
            Outcome::Unrun(_) => "unrun".to_owned(),
            Outcome::Done {
                items,
                completion,
                attempts,
            } => {
                for item in items {
                    out.extend(typed(item));
                }
                let many = |n: usize| ["none", "one", "many"][n.min(2)];
                let rows = items.iter().map(|i| i.rows.len()).max().unwrap_or(0);
                let ordered = items.iter().any(|i| i.ordered == Some(true));
                let completed = match completion {
                    Some(Completion::Read(_)) => "read",
                    Some(Completion::Commit(_)) => "commit",
                    Some(Completion::Neither) => "neither",
                    None => "unstated",
                };
                format!(
                    "done {completed} attempts {attempts:?} results {} rows {} ordered {ordered}",
                    many(items.len()),
                    many(rows),
                )
            }
        };
        out.push(format!("{last} then {}", o.op));
        out.push(format!("{} {outcome}{within}", o.op));
        within = match (o.op, &o.outcome) {
            ("Begin", Outcome::Opened) => " within a transaction",
            ("Commit" | "Rollback", _) => "",
            _ => within,
        };
        last = format!("{} {}", o.op, outcome.split(' ').next().unwrap_or_default());
    }
    out
}

/// Returns each pair of type formers that stand one after the other in the type of `item`.
fn typed(item: &Item) -> Vec<String> {
    let described = item.result_type.as_deref();
    let described = described.and_then(|b| {
        let limits = Limits {
            bytes: b.len(),
            items: b.len().saturating_add(1),
        };
        ResultType::read(&mut Reader::new(b, limits)).ok()
    });
    let text = match (&item.ty, &described) {
        (Some(ty), _) => format!("{ty:?}"),
        (None, Some(described)) => format!("{described:?}"),
        (None, None) => return vec!["a type that does not read".to_owned()],
    };
    let formers = words(&text);
    let pairs = formers.windows(2).map(|p| format!("{} of {}", p[0], p[1]));
    pairs.chain(formers.first().cloned()).collect()
}

/// Returns the debug form of `value`, its texts and digits left out.
pub(crate) fn shape(value: &impl Debug) -> String {
    let mut bare = unquoted(&format!("{value:?}"));
    bare.retain(|c| !c.is_ascii_digit());
    bare
}

/// Returns `text` without what stands in quotes.
fn unquoted(text: &str) -> String {
    let text = text.replace("\\\"", "");
    text.split('"').step_by(2).collect::<Vec<_>>().join(" ")
}

/// Returns the capitalised names of `text` outside quotes.
pub(crate) fn words(text: &str) -> Vec<String> {
    (unquoted(text).split(|c: char| !c.is_alphanumeric()))
        .filter(|w| w.starts_with(|c: char| c.is_ascii_uppercase()))
        .map(str::to_owned)
        .collect()
}
