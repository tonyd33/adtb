//! Steps on a task kept by name: submitted as the owner, given capacity, observed, and
//! cancelled, expired or dropped.

use std::collections::BTreeMap;

use adtb::{Completion, Database, Pins, TaskOptions};
use adtb_sim::SimRuntime;

use super::role::{OWNER, Results, Stop, Typed, requested, taken};
use super::session::{Differs, arguments, call_rows, refused, settled};
use super::{Act, Step, Until};

/// Each task kept, by name, with each result it handed out.
pub(super) type Tasks = BTreeMap<String, (adtb::Task<SimRuntime>, Results)>;

/// Do `act` to task `name` of `tasks` as `step` states.
pub(super) fn acted(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    tasks: &mut Tasks,
    step: &Step,
    name: &String,
    act: &Act,
) -> Result<(), Differs> {
    let (task, results) = match (act, tasks.get_mut(name)) {
        (Act::Submit { call, error }, None) => {
            let args = match call {
                Some(_) => arguments(db, step)?,
                None => Vec::new(),
            };
            let authority = db.role_authority();
            let opts = TaskOptions {
                request: requested(step)?,
                ..TaskOptions::default()
            };
            let got = authority
                .session(OWNER)
                .and_then(|s| match call {
                    None => s.submit_text(&step.body, &[], opts),
                    Some((bundle, ordinal)) => authority
                        .bind(&s, bundle, &Pins::default())?
                        .submit(*ordinal, args, opts),
                })
                .map(|task| tasks.insert(name.clone(), (task, Vec::new())));
            let got = got.map(|_| Vec::new()).map_err(|e| refused(&e));
            return settled(step, error.clone(), got, "the submit differs");
        }
        (Act::Submit { .. }, Some(_)) => {
            return Err(Differs::at(step, "the task is submitted already"));
        }
        (_, None) => return Err(Differs::at(step, "no task of the name is submitted")),
        (_, Some(kept)) => kept,
    };
    let want = match act {
        Act::Observe(want) => want,
        Act::Supply(n) => {
            task.supply(*n);
            return Ok(());
        }
        Act::Drained => {
            task.drained();
            return Ok(());
        }
        Act::Cancel => {
            task.cancel();
            return Ok(());
        }
        Act::Idle(limit) => {
            task.expire_idle(*limit);
            return Ok(());
        }
        Act::Drop => {
            tasks.remove(name);
            return Ok(());
        }
        Act::Submit { .. } => unreachable!("a submit returns above"),
    };
    for result in results.iter_mut() {
        result.rows.clear();
    }
    let got = match taken(rt, task, results, *want == Until::Batch) {
        Stop::Batch => Until::Batch,
        Stop::End => Until::End,
        Stop::Done(Completion::Read { .. }) => Until::Read,
        Stop::Done(Completion::Committed {
            incomplete: false, ..
        }) => Until::Committed,
        Stop::Done(Completion::Committed { .. }) => Until::Incomplete,
        Stop::Done(Completion::Failed(e)) => Until::Failed(refused(&e)),
        Stop::Done(
            Completion::Begun { .. } | Completion::Provisional { .. } | Completion::RolledBack,
        ) => {
            let what = "the task completes as a request of an interactive transaction, which no \
                        script submits";
            return Err(Differs::at(step, what));
        }
    };
    if got != *want {
        let differs = Differs::at(step, "the task stops otherwise");
        return Err(differs.values(shown(want), shown(&got)));
    }
    match results.last() {
        _ if got == Until::Batch => Ok(()),
        Some(Typed {
            form,
            ordered,
            rows,
            ..
        }) => call_rows(step, form, *ordered, rows.clone(), false),
        None => settled(step, None, Ok(Vec::new()), "the rows differ"),
    }
}

/// Returns the stop word of `until`, or its failure in textual syntax.
fn shown(until: &Until) -> String {
    match until {
        Until::Failed(e) => e.clone(),
        stop => format!("{stop:?}").to_lowercase(),
    }
}
