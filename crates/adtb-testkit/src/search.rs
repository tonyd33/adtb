//! Search a workload's failure paths: fail each op it submits, take each image a crash at each of
//! its device events can leave, or act once at each op.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use crate::profile::{assert_reached, count, every_case, spread};
use adtb_sim::{Action, Config, Numbered, Outcome, Plan, Sim, SimRuntime, Struck};
use adtb_sys::runtime::{IoError, OpKind};

use crate::{crash, process};

pub type Files = BTreeMap<String, Vec<u8>>;

/// How many times the images a crash search draws around a rename, where the order of names counts.
const RENAME_IMAGES: usize = 4;

fn is_bulk(kind: OpKind) -> bool {
    matches!(kind, OpKind::Read | OpKind::Write | OpKind::Size)
}

fn numbered(kinds: &[OpKind], pick: impl Fn(OpKind) -> bool) -> Vec<u64> {
    (0..kinds.len() as u64)
        .filter(|&i| pick(kinds[i as usize]))
        .collect()
}

/// Returns each rename and the ops beside it, up to `most` of the ops that change no bytes and two
/// of those that do or only read.
fn around_renames(kinds: &[OpKind], most: u64) -> BTreeSet<u64> {
    let last = kinds.len() as u64;
    let renames = numbered(kinds, |kind| kind == OpKind::Rename);
    let mut out: BTreeSet<u64> = renames
        .into_iter()
        .flat_map(|at| [at.saturating_sub(1), at, at + 1])
        .filter(|&at| at < last)
        .collect();
    out.extend(spread(&numbered(kinds, |k| !is_bulk(k)), count(most)));
    out.extend(spread(&numbered(kinds, is_bulk), count(2)));
    out
}

/// How many ops of each kind a failure search fails, as [`count`] sizes it.
const PER_KIND: u64 = 1;

/// Returns each kind of `kinds` once.
fn distinct(kinds: &[OpKind]) -> BTreeSet<OpKind> {
    kinds.iter().copied().collect()
}

/// Picks the op a search at every name fails every op from, by its kind and path.
pub type Tail<'a> = &'a dyn Fn(OpKind, Option<&str>) -> bool;

/// Returns whether an op is a rename, the default start of a search's every-op tail.
fn is_rename(kind: OpKind, _: Option<&str>) -> bool {
    kind == OpKind::Rename
}

/// Returns the number of the first op of `ops` that `tail` accepts, or their count when none is.
fn tail_start(ops: &Numbered, tail: Tail<'_>) -> usize {
    let paths = ops.paths().iter().map(Option::as_deref);
    ops.kinds()
        .iter()
        .zip(paths)
        .position(|(&k, p)| tail(k, p))
        .unwrap_or(ops.kinds().len())
}

/// Returns whether an op of `kind` makes, removes, renames or forces a name.
fn names(kind: OpKind) -> bool {
    matches!(
        kind,
        OpKind::CreateNew
            | OpKind::CreateDir
            | OpKind::Remove
            | OpKind::RemoveDir
            | OpKind::Rename
            | OpKind::SyncDir
    )
}

/// Returns the op numbers a search at every name fails: every op that [`names`], and every op from
/// op `tail` on.
fn every_named(kinds: &[OpKind], tail: usize) -> BTreeSet<u64> {
    let mut out: BTreeSet<u64> = numbered(kinds, names).into_iter().collect();
    out.extend(tail as u64..kinds.len() as u64);
    out
}

/// Which failure runs a search makes and how it judges them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The workload finishes after every failure; the profile `deep` fails at every name.
    Finishing,
    /// The process may crash on a failure; the profile `deep` fails at every name.
    Fatal,
    /// The process may crash on a failure, and every profile fails at every name.
    FatalAtEveryName,
}

impl Mode {
    fn at_every_name(self) -> bool {
        self == Mode::FatalAtEveryName || every_case()
    }
}

/// Returns the op numbers to fail: [`around_renames`]'s, and when `mode` fails at every name
/// [`every_named`]'s from op `tail` and [`PER_KIND`] of each kind, evenly spread.
fn chosen_ops(kinds: &[OpKind], most: u64, mode: Mode, tail: usize) -> Vec<u64> {
    let mut out = around_renames(kinds, most);
    if !mode.at_every_name() {
        return out.into_iter().collect();
    }
    for kind in distinct(kinds) {
        out.extend(spread(&numbered(kinds, |k| k == kind), count(PER_KIND)));
    }
    out.extend(every_named(kinds, tail));
    out.into_iter().collect()
}

/// Returns the op numbers to start a second run at: [`around_renames`]'s, and under the profile
/// `deep` each op that changes no bytes.
fn chosen_starts(kinds: &[OpKind], most: u64) -> Vec<u64> {
    let mut out = around_renames(kinds, most);
    if every_case() {
        out.extend(numbered(kinds, |k| !is_bulk(k)));
    }
    out.into_iter().collect()
}

/// One workload run with a failure at one op.
#[derive(Debug)]
pub struct Failed<T> {
    /// The number of the failed op.
    pub at: u64,
    pub struck: Struck,
    /// What the workload returned.
    pub out: T,
    /// The device after the workload, as a reader sees it.
    pub files: Files,
    dirs: BTreeSet<String>,
}

/// Returns the ops `workload` numbers on a device holding `files`, run with no fault.
fn eligible_ops<T>(files: &Files, seed: u64, workload: &dyn Fn(&SimRuntime) -> T) -> Numbered {
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        workload(&rt);
    });
    sim.numbered()
}

/// Returns the error the failure search fails an op of `kind` with.
fn failure(kind: OpKind) -> IoError {
    match kind {
        OpKind::Write | OpKind::Allocate => IoError::Full,
        _ => IoError::Failed,
    }
}

/// Run `workload` on a device holding `files` failing each chosen op, and give `check` each result.
///
/// Preconditions:
/// - `workload` calls [`SimRuntime::arm`] where the search starts and [`SimRuntime::disarm`]
///   where it ends, and is deterministic for a seed up to the failure. A plan of its own panics.
pub fn each_failure<T>(
    files: &Files,
    seed: u64,
    most: u64,
    workload: &dyn Fn(&SimRuntime) -> T,
    check: &mut dyn FnMut(Failed<T>),
) {
    failure_runs(
        files,
        seed,
        most,
        (&[], &is_rename),
        workload,
        Mode::Finishing,
        &mut |failed| {
            check(Failed {
                at: failed.at,
                struck: failed.struck,
                out: failed.out.expect("the workload finishes"),
                files: failed.files,
                dirs: failed.dirs,
            });
        },
    );
}

/// Search failures as [`each_failure`] does, accepting typed fatal I/O after the simulator's
/// crash lifecycle. Return `None` instead of a workload result when the process crashes.
/// Fail the positions [`chosen_ops`] samples, with the first, the last and `also`.
pub fn each_fatal_failure<T>(
    files: &Files,
    seed: u64,
    most: u64,
    also: &[u64],
    workload: &dyn Fn(&SimRuntime) -> T,
    check: &mut dyn FnMut(Failed<Option<T>>),
) {
    failure_runs(
        files,
        seed,
        most,
        (also, &is_rename),
        workload,
        Mode::Fatal,
        check,
    );
}

/// Search failures as [`each_fatal_failure`] does, with the ops `also` names, failing in every
/// profile each op that makes, removes, renames or forces a name and each op from the first one
/// `tail` accepts on.
pub fn each_fatal_failure_at_every_name<T>(
    files: &Files,
    seed: u64,
    most: u64,
    (also, tail): (&[u64], Tail<'_>),
    workload: &dyn Fn(&SimRuntime) -> T,
    check: &mut dyn FnMut(Failed<Option<T>>),
) {
    failure_runs(
        files,
        seed,
        most,
        (also, tail),
        workload,
        Mode::FatalAtEveryName,
        check,
    );
}

#[expect(clippy::too_many_arguments, reason = "group its arguments")]
fn failure_runs<T>(
    files: &Files,
    seed: u64,
    most: u64,
    (also, tail): (&[u64], Tail<'_>),
    workload: &dyn Fn(&SimRuntime) -> T,
    mode: Mode,
    check: &mut dyn FnMut(Failed<Option<T>>),
) {
    let fatal = mode != Mode::Finishing;
    let ops = eligible_ops(files, seed, workload);
    let kinds = ops.kinds();
    assert!(!kinds.is_empty(), "the workload arms the search");
    let total = kinds.len();
    let tail = tail_start(&ops, tail);
    let mut positions: BTreeSet<_> = chosen_ops(kinds, most, mode, tail).into_iter().collect();
    if fatal {
        positions.extend([0, (total - 1) as u64]);
        positions.extend(also);
    }
    let mut struck_at: BTreeMap<u64, OpKind> = BTreeMap::new();
    for at in positions {
        let mut sim = Sim::with_files(seed, Config::default(), files.clone());
        let error = failure(kinds[at as usize]);
        sim.own_plan(
            "search::each_failure",
            Plan::new().at(at, Action::Fail(error)),
        );
        let mut out = None;
        let body = |rt: SimRuntime| {
            out = Some(workload(&rt));
        };
        let outcome = if fatal {
            crash::run_process(&mut sim, Box::new(body))
        } else {
            sim.run(body)
        };
        match outcome {
            Outcome::Finished => assert!(out.is_some(), "the workload returns"),
            Outcome::Crashed => {
                assert!(fatal, "the workload finishes");
                out = None;
            }
        }
        let failed = sim
            .numbered()
            .struck()
            .cloned()
            .unwrap_or_else(|| panic!("op {at} of {total} came up in the workload"));
        struck_at.insert(at, failed.kind());
        check(Failed {
            at,
            struck: failed,
            out,
            files: sim.files(),
            dirs: sim.dirs(),
        });
    }
    if !mode.at_every_name() {
        return;
    }
    for at in every_named(kinds, tail) {
        assert_eq!(
            Some(&kinds[at as usize]),
            struck_at.get(&at),
            "op {at} of {total}, which a search at every name fails, failed as numbered"
        );
    }
    for kind in distinct(kinds) {
        let present = numbered(kinds, |k| k == kind);
        let reached = present
            .iter()
            .filter(|at| struck_at.get(at) == Some(&kind))
            .count();
        assert_reached(
            &format!("a failed {kind:?}"),
            reached,
            present.len().min(count(PER_KIND) as usize),
        );
    }
}

/// Run `workload` once and give `check` each image a crash at each chosen device event after it arms
/// the search can leave, up to `images` for each event, with the event's number. Fail unless the
/// images include one `published` accepts and one it does not. Returns the old and new name of
/// each rename a crash just after which was checked.
#[expect(clippy::too_many_arguments, reason = "group its arguments")]
pub fn each_crash<T>(
    files: &Files,
    seed: u64,
    most: u64,
    images: usize,
    workload: Box<dyn FnOnce(&SimRuntime) -> T + '_>,
    published: &dyn Fn(&Files) -> bool,
    check: &mut dyn FnMut(usize, Files),
) -> Vec<(String, String)> {
    let (mut before, mut after) = (0, 0);
    let run = |rt: &SimRuntime| {
        workload(rt);
        Vec::new()
    };
    let renamed = each_crash_image(
        files,
        seed,
        most,
        images,
        Box::new(run),
        &mut |at, image| {
            if published(&image) {
                after += 1;
            } else {
                before += 1;
            }
            check(at, image);
        },
    );
    assert_reached("an image before the result is published", before, 1);
    assert_reached("an image with the result published", after, 1);
    renamed
}

/// A workload that returns the armed device events a crash search must include.
pub type ArmedEvents<'a> = Box<dyn FnOnce(&SimRuntime) -> Vec<usize> + 'a>;

/// Run `workload` once and give `check` each image a crash at each chosen device event after it arms
/// the search can leave, up to `images` for each event, with the event's number. The chosen events
/// include each armed one `workload` returns. Returns the old and new name of each rename a crash
/// just after which was checked.
pub fn each_crash_image(
    files: &Files,
    seed: u64,
    most: u64,
    images: usize,
    workload: ArmedEvents<'_>,
    check: &mut dyn FnMut(usize, Files),
) -> Vec<(String, String)> {
    each_crash_image_under(
        Config::default(),
        files,
        seed,
        most,
        images,
        workload,
        check,
    )
}

/// Search as [`each_crash_image`] does, running `workload` under `config`.
#[expect(clippy::too_many_arguments, reason = "group its arguments")]
pub fn each_crash_image_under(
    config: Config,
    files: &Files,
    seed: u64,
    most: u64,
    images: usize,
    workload: ArmedEvents<'_>,
    check: &mut dyn FnMut(usize, Files),
) -> Vec<(String, String)> {
    let mut each = |at, drawn: Vec<Files>| drawn.into_iter().for_each(|image| check(at, image));
    crash_images(config, files, seed, (most, images), workload, &mut each)
}

/// Search as [`each_crash_image`] does, but give `check` an image that chosen events one after
/// another can leave once, with the first and the last of them. A write leaves the image that
/// loses every unforced write as it was, and a force the one that keeps them all.
///
/// A check that asks more of an image the more events came before the crash asks it of the last,
/// one that asks less, of the first.
pub fn each_distinct_crash_image(
    files: &Files,
    seed: u64,
    most: u64,
    images: usize,
    workload: ArmedEvents<'_>,
    check: &mut dyn FnMut(RangeInclusive<usize>, Files),
) {
    let mut held: Vec<(usize, Files)> = Vec::new();
    let mut last = 0;
    let mut each = |at, drawn: Vec<Files>| {
        let mut next: Vec<(usize, Files)> = Vec::new();
        for image in drawn {
            if next.iter().any(|(_, held)| *held == image) {
                continue;
            }
            let first = held.iter().position(|(_, held)| *held == image);
            next.push(first.map_or((at, image), |i| held.swap_remove(i)));
        }
        for (first, image) in std::mem::replace(&mut held, next) {
            check(first..=last, image);
        }
        last = at;
    };
    let config = Config::default();
    crash_images(config, files, seed, (most, images), workload, &mut each);
    for (first, image) in held {
        check(first..=last, image);
    }
}

/// Run `workload` once under `config` and give `each` the images a crash at each chosen device
/// event can leave, as [`each_crash_image`] chooses and draws them, in the order of the events.
/// Returns the renames a crash just after which was drawn.
fn crash_images(
    config: Config,
    files: &Files,
    seed: u64,
    (most, images): (u64, usize),
    workload: ArmedEvents<'_>,
    each: &mut dyn FnMut(usize, Vec<Files>),
) -> Vec<(String, String)> {
    let mut sim = Sim::with_files(seed, config, files.clone());
    sim.record();
    let also = process::run(&mut sim, |rt| workload(&rt));
    let first = sim.numbered().armed_at();
    let recording = sim.recording();
    let every: Vec<u64> = (first as u64..=recording.len() as u64).collect();
    let renames = recording.renames();
    let around: BTreeSet<u64> = renames
        .iter()
        .flat_map(|&(at, _, _)| [at as u64 - 1, at as u64, at as u64 + 1])
        .filter(|at| every.contains(at))
        .collect();
    let points: BTreeSet<u64> = if every_case() {
        every.iter().copied().collect()
    } else {
        around
            .iter()
            .copied()
            .chain(spread(&every, count(most)))
            .chain(also.iter().map(|&at| at as u64))
            .collect()
    };
    for at in &also {
        assert!(every.contains(&(*at as u64)), "event {at} is armed");
    }
    let mut crashes = recording.crashes();
    for &at in &points {
        let drawn = if around.contains(&at) {
            images * RENAME_IMAGES
        } else {
            images
        };
        each(at as usize, crashes.images(at as usize, drawn, at));
    }
    renames
        .into_iter()
        .filter(|(at, _, _)| points.contains(&(*at as u64)))
        .map(|(_, from, to)| (from.to_owned(), to.to_owned()))
        .collect()
}

/// Run `workload` once with no op to act at, to count, then once per chosen op with its number. The
/// workload plans its own action at that number with [`SimRuntime::plan`].
pub fn each_start(
    files: &Files,
    seed: u64,
    most: u64,
    workload: &dyn Fn(&SimRuntime, Option<u64>),
    after: &mut dyn FnMut(u64, Files),
) {
    let ops = eligible_ops(files, seed, &|rt: &SimRuntime| workload(rt, None));
    let kinds = ops.kinds();
    assert!(!kinds.is_empty(), "the workload arms the search");
    let total = kinds.len();
    for at in chosen_starts(kinds, most) {
        let mut sim = Sim::with_files(seed, Config::default(), files.clone());
        process::run(&mut sim, |rt| workload(&rt, Some(at)));
        assert!(
            sim.numbered().struck().is_some(),
            "op {at} of {total} came up in the workload"
        );
        after(at, sim.files());
    }
}
