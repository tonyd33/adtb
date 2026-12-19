//! Device ops a script fails until a `heal`.

use adtb::runtime::{IoError, OpKind};
use adtb_sim::{Action, Match, OpLog, Plan, Planned, SimRuntime};

use super::fault::{self, Page};
use super::session::Differs;
use super::{Head, Step};

/// The device ops a `fail` step fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Fail {
    /// Each op of the kind on the path, or with one `*` on a path starting with the text before
    /// it and ending with the text after it, failing as the device full when `full`, else as the
    /// device refusing it.
    Ops {
        kind: OpKind,
        path: String,
        full: bool,
    },
    /// Each read of the database file covering the page.
    Page(Page),
}

pub(super) fn fail(rest: &str) -> Option<Head> {
    if let Some(page) = rest.strip_prefix("page ") {
        return Some(Head::Fail(Fail::Page(Page::parse(page)?)));
    }
    let (kind, rest) = rest.split_once(' ')?;
    let kind = match kind {
        "read" => OpKind::Read,
        kind => fault::op_kind(kind)?,
    };
    let (path, full) = match rest.strip_suffix(" full") {
        Some(path) => (path, true),
        None => (rest, false),
    };
    let stars = path.matches('*').count();
    (!path.is_empty() && !path.contains(' ') && stars <= 1).then(|| {
        Head::Fail(Fail::Ops {
            kind,
            path: path.to_owned(),
            full,
        })
    })
}

/// A failure a `fail` step planted, with the ops it matched since.
struct Planted {
    step: Step,
    ops: Match,
    error: IoError,
    log: OpLog,
}

/// The failures planted and not yet healed.
#[derive(Default)]
pub(super) struct Failing {
    planted: Vec<Planted>,
}

impl Failing {
    /// Plan each failure on `rt`, the runtime of a process starting.
    pub(super) fn start(&self, rt: &SimRuntime) {
        for p in &self.planted {
            rt.extend(Plan::new().rule(p.ops.clone(), Action::Fail(p.error)));
        }
    }

    /// Fail each op `ops` matches with `error` from now on, in this process and each later one.
    pub(super) fn plant(&mut self, rt: &SimRuntime, step: &Step, ops: Match, error: IoError) {
        let log = rt.logged(ops.clone());
        rt.extend(Plan::new().rule(ops.clone(), Action::Fail(error)));
        self.planted.push(Planted {
            step: step.clone(),
            ops,
            error,
            log,
        });
    }

    /// Drop every failure, planting none in a later process. Returns a difference for each failure
    /// no op met.
    pub(super) fn heal(&mut self) -> Vec<Differs> {
        std::mem::take(&mut self.planted)
            .into_iter()
            .filter(|p| {
                !p.log
                    .entries()
                    .iter()
                    .any(|e| e.planned() == Some(Planned::Fail(p.error)))
            })
            .map(|p| Differs::at(&p.step, "no op meets the failure"))
            .collect()
    }
}
