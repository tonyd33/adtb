use std::cell::RefCell;
use std::collections::BTreeMap;
use std::panic::Location;

use super::Step;
use crate::steps::READS;
use crate::storage::{Damage, PageError, Pid};

/// Where a step runs: the source place of the call that runs it, and the step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Site {
    file: &'static str,
    line: u32,
    step: Step,
    /// The page a [`Step::Read`] reads.
    page: Option<Pid>,
}

impl Site {
    pub fn step(self) -> Step {
        self.step
    }

    /// Returns the name of the file the site is in, without its directory.
    pub fn file_name(self) -> &'static str {
        self.file.rsplit(['/', '\\']).next().unwrap_or(self.file)
    }
}

/// One run of a step: its site, the how-many-th run of that site on this thread since the
/// last [`reached`], and whether it was failed.
pub type Run = (Site, usize, bool);

#[derive(Default)]
struct State {
    fail: Option<(Site, usize)>,
    runs: BTreeMap<Site, usize>,
    reached: Vec<Run>,
    watching: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Count and fail the runs of steps on this thread from now on.
fn watch(s: &mut State) {
    s.watching = true;
    READS.set(|page| run(Step::Read, Some(Pid::from_raw(page))));
}

/// Fail run `occurrence` of `site` on this thread, counting from 0 at the last [`reached`].
pub fn fail(site: Site, occurrence: usize) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        watch(&mut s);
        s.fail = Some((site, occurrence));
    });
}

/// Returns whether the run [`fail`] named on this thread has not been failed yet.
pub fn pending() -> bool {
    STATE.with(|s| s.borrow().fail.is_some())
}

/// Returns every run of a step but [`Step::Read`] on this thread since the last call, and starts
/// the count of every step again. No run is counted or failed on a thread before its first call
/// or [`fail`].
pub fn reached() -> Vec<Run> {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        watch(&mut s);
        s.runs.clear();
        let mut reached = std::mem::take(&mut s.reached);
        reached.retain(|(site, ..)| site.step != Step::Read);
        reached
    })
}

/// Returns every run of [`Step::Read`] on this thread since the last [`reached`] and since the
/// last run of `step` after it, with its page, none when no run of `step` was reached.
pub fn reads_after(step: Step) -> Vec<(Pid, Run)> {
    STATE.with(|s| {
        let s = s.borrow();
        let last = s.reached.iter().rposition(|(site, ..)| site.step == step);
        let after = last.map_or(&[][..], |last| &s.reached[last..]);
        after
            .iter()
            .filter_map(|run| Some((run.0.page?, *run)))
            .collect()
    })
}

#[track_caller]
pub fn struck(step: Step) -> bool {
    run(step, None)
}

/// Count a run of `step` at its caller's place, a read of `page` when it is one. Returns whether
/// a test failed it.
#[track_caller]
fn run(step: Step, page: Option<Pid>) -> bool {
    let at = Location::caller();
    let site = Site {
        file: at.file(),
        line: at.line(),
        step,
        page,
    };
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if !s.watching {
            return false;
        }
        let n = *s.runs.entry(site).and_modify(|n| *n += 1).or_insert(0);
        let struck = s.fail == Some((site, n));
        if struck {
            s.fail = None;
        }
        s.reached.push((site, n, struck));
        struck
    })
}

/// Returns a read the device refused when a test failed this run of `step` at its caller's place.
#[track_caller]
pub fn injected(step: Step) -> Option<PageError> {
    struck(step).then_some(PageError {
        pid: Pid::NONE,
        damage: Damage::Unreadable,
    })
}
