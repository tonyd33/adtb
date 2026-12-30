//! The parity of each case, its run on the engine compared with a run through the client: the
//! differences listed as known and the cases listed as compared short, and the counts over a run.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use serde_json::{Value as Json, json};

use crate::parity::cover::COVERED;
use crate::parity::{Export, Message, Tally};
use crate::{Compared, Found};

use super::{Case, shown};

/// Each difference of a case's runs, by section: a defect, or a difference a ruling makes.
const DIFFERS: &str = include_str!("../../parity-differs.txt");

/// Each difference of a case's replay against `adtb serve` from its run over the simulated
/// network, by section: a defect, or a difference a ruling makes.
const SERVE_DIFFERS: &str = include_str!("../../serve-differs.txt");

/// Each case whose parity does not compare every operation of both runs, with how far it does.
const REACH: &str = include_str!("../../parity-reach.txt");

/// Each case `--export` leaves out of the traces, with why.
const UNEXPORTED: &str = include_str!("../../export-unexported.txt");

/// Each operation a replay may take long over, with why.
const SLOW: &str = include_str!("../../replay-slow.txt");

/// How far the parity of a case that `parity-reach.txt` does not list compares.
const EVERY: &str = "every operation";

/// What the reach of a case with no parity starts with, as `parity-reach.txt` states it.
const ALONE: &str = "in process only: ";

static LISTS: LazyLock<Result<Lists, String>> = LazyLock::new(read_lists);

/// Returns `t` as JSON.
pub(super) fn encode(t: &Tally) -> Json {
    json!({
        "both": t.both,
        "compared": t.compared,
        "skipped": t.skipped,
        "messages": t.messages.iter().map(|m| m.name()).collect::<Vec<_>>(),
        "differences": t.differences,
        "alone": t.alone,
        "cut": t.cut,
        "typed": t.typed,
        "export": match &t.export {
            None => Json::Null,
            Some(Export::Traced { ops, cut }) => json!({"traced": [ops, cut]}),
            Some(Export::Unexported(why)) => json!({"unexported": why}),
            Some(Export::Failed(why)) => json!({"failed": why}),
        },
    })
}

/// Returns the tally [`encode`] wrote, or `None` when it does not read.
pub(super) fn decode(all: &Json) -> Option<Tally> {
    let skipped = (all["skipped"].as_object()?.iter())
        .map(|(k, v)| Some((k.clone(), usize::try_from(v.as_u64()?).ok()?)))
        .collect::<Option<_>>()?;
    let messages = (all["messages"].as_array()?.iter())
        .map(|m| {
            Message::ALL
                .into_iter()
                .find(|x| Some(x.name()) == m.as_str())
        })
        .collect::<Option<_>>()?;
    let lined = |d: &Json| {
        let line = usize::try_from(d.get(0)?.as_u64()?).ok()?;
        Some((line, d.get(1)?.as_str()?.to_owned()))
    };
    let differences = (all["differences"].as_array()?.iter())
        .map(lined)
        .collect::<Option<_>>()?;
    let alone = match &all["alone"] {
        Json::Null => None,
        a => Some(a.as_str()?.to_owned()),
    };
    let cut = match &all["cut"] {
        Json::Null => None,
        c => Some(lined(c)?),
    };
    let e = &all["export"];
    let export = match (e, e.get("traced"), e.get("unexported"), e.get("failed")) {
        (Json::Null, ..) => None,
        (_, Some(t), None, None) => Some(Export::Traced {
            ops: usize::try_from(t.get(0)?.as_u64()?).ok()?,
            cut: t.get(1)?.as_str().map(str::to_owned),
        }),
        (_, None, Some(Json::String(w)), None) => Some(Export::Unexported(w.clone())),
        (_, None, None, Some(Json::String(w))) => Some(Export::Failed(w.clone())),
        _ => return None,
    };
    Some(Tally {
        export,
        typed: usize::try_from(all["typed"].as_u64()?).ok()?,
        both: all["both"].as_bool()?,
        compared: usize::try_from(all["compared"].as_u64()?).ok()?,
        skipped,
        messages,
        differences,
        alone,
        cut,
    })
}

/// One difference `parity-differs.txt` or `serve-differs.txt` lists: its case, the line and
/// message the comparison states it with, and the ruling that makes it expected, none for a
/// defect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Listed {
    case: &'static str,
    line: usize,
    message: &'static str,
    ruling: Option<&'static str>,
    /// Whether a replay against `adtb serve` agrees with the run in process at this line where
    /// the parity lists a difference, or may agree or differ.
    agrees: Agrees,
}

/// How a replay against `adtb serve` compares with the run in process at a listed line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Agrees {
    No,
    Yes,
    Either,
}

/// What the two lists hold.
struct Lists {
    differs: Vec<Listed>,
    serve: Vec<Listed>,
    /// How far the parity of each case it names compares.
    reach: BTreeMap<&'static str, &'static str>,
    /// Why `--export` leaves out each case it names.
    unexported: BTreeMap<&'static str, &'static str>,
    /// Why a replay may take long over an operation, by case and line.
    slow: BTreeMap<&'static str, BTreeMap<usize, &'static str>>,
}

fn read_lists() -> Result<Lists, String> {
    let serve = read_differs("serve-differs.txt", SERVE_DIFFERS)?;
    for (i, d) in serve.iter().enumerate() {
        let mixed = serve[..i].iter().any(|e| {
            (e.case, e.line) == (d.case, d.line)
                && (e.agrees != d.agrees || d.agrees == Agrees::Yes)
        });
        if mixed {
            return Err(format!(
                "serve-differs.txt: {} is listed at line {} as agreeing or of two kinds",
                d.case, d.line
            ));
        }
    }
    Ok(Lists {
        differs: read_differs("parity-differs.txt", DIFFERS)?,
        serve,
        reach: read_reach()?,
        unexported: read_unexported()?,
        slow: read_slow()?,
    })
}

/// Returns each line of `text`, the file `name`, that is neither blank nor a comment starting
/// `#`, with what to say of it when it does not read.
fn entries(
    name: &'static str,
    text: &'static str,
) -> impl Iterator<Item = (&'static str, impl Fn(&str) -> String)> {
    (text.lines().enumerate())
        .filter(|(_, line)| !line.trim().is_empty() && !line.starts_with('#'))
        .map(move |(n, line)| (line, move |why: &str| format!("{name}:{}: {why}", n + 1)))
}

/// Returns each difference the list `name` holds, or the first line it cannot read.
///
/// A line is blank, a comment starting `#`, a section head `[defects]` or `[ruling: REASON]`, or
/// `CASE: differs at line N: MESSAGE` in a section. `serve-differs.txt` also takes a section head
/// `[question: REASON]`, one or more differences awaiting a ruling, `CASE: agrees at line N: MESSAGE` and
/// `CASE: varies at line N: MESSAGE`.
fn read_differs(name: &'static str, text: &'static str) -> Result<Vec<Listed>, String> {
    let serve = name == "serve-differs.txt";
    let mut section: Option<Option<&'static str>> = None;
    let mut out: Vec<Listed> = Vec::new();
    // The question of the last section head, until the section lists a difference.
    let mut empty: Option<String> = None;
    for (line, unread) in entries(name, text) {
        if let Some(question) = empty.take_if(|_| line.starts_with('[')) {
            return Err(question);
        }
        if line == "[defects]" {
            section = Some(None);
            continue;
        }
        if let Some(reason) = line
            .strip_prefix("[ruling: ")
            .and_then(|r| r.strip_suffix(']'))
        {
            section = Some(Some(reason));
            continue;
        }
        if let Some(question) = (line.strip_prefix('['))
            .and_then(|r| r.strip_suffix(']'))
            .filter(|r| serve && r.starts_with("question: "))
        {
            section = Some(Some(question));
            empty = Some(unread("a question that lists no difference"));
            continue;
        }
        let Some(ruling) = section else {
            return Err(unread("a difference outside a section"));
        };
        let kinds = [
            (": differs at line ", Agrees::No),
            (": agrees at line ", Agrees::Yes),
            (": varies at line ", Agrees::Either),
        ];
        let split = (kinds.into_iter())
            .filter(|(_, a)| serve || *a == Agrees::No)
            .find_map(|(sep, a)| line.split_once(sep).map(|(c, r)| (c, r, a)));
        let Some((case, rest, agrees)) = split else {
            return Err(unread("no `CASE: differs at line N: MESSAGE`"));
        };
        let Some((at, message)) = rest.split_once(": ") else {
            return Err(unread("no message after the line"));
        };
        let Ok(at) = at.parse() else {
            return Err(unread("a line that is no number"));
        };
        empty = None;
        out.push(Listed {
            case,
            line: at,
            message,
            ruling,
            agrees,
        });
    }
    empty.map_or(Ok(out), Err)
}

/// Returns how far the parity of each case `parity-reach.txt` lists compares, or the first line
/// it cannot read.
///
/// A line is blank, a comment starting `#`, or `CASE: in process only: WHY` or
/// `CASE: up to line N: KIND`.
fn read_reach() -> Result<BTreeMap<&'static str, &'static str>, String> {
    let mut out = BTreeMap::new();
    for (line, unread) in entries("parity-reach.txt", REACH) {
        let Some((case, reach)) = line.split_once(": ") else {
            return Err(unread("no `CASE: REACH`"));
        };
        if !(reach.starts_with(ALONE) || reach.starts_with("up to line ")) {
            return Err(unread(
                "a reach not stated as `in process only: WHY` or `up to line N: KIND`",
            ));
        }
        if out.insert(case, reach).is_some() {
            return Err(unread("a case listed twice"));
        }
    }
    Ok(out)
}

/// Returns why `--export` leaves out each case `export-unexported.txt` lists, or the first line
/// it cannot read.
///
/// A line is blank, a comment starting `#`, or `CASE: WHY`.
fn read_unexported() -> Result<BTreeMap<&'static str, &'static str>, String> {
    let mut out = BTreeMap::new();
    for (line, unread) in entries("export-unexported.txt", UNEXPORTED) {
        let Some((case, why)) = line.split_once(": ") else {
            return Err(unread("no `CASE: WHY`"));
        };
        if out.insert(case, why).is_some() {
            return Err(unread("a case listed twice"));
        }
    }
    Ok(out)
}

/// Returns why a replay may take long over each operation `replay-slow.txt` lists, by case and
/// line, or the first line it cannot read.
///
/// A line is blank, a comment starting `#`, or `CASE: line N: WHY`.
fn read_slow() -> Result<BTreeMap<&'static str, BTreeMap<usize, &'static str>>, String> {
    let mut out: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for (line, unread) in entries("replay-slow.txt", SLOW) {
        let read = line.split_once(": line ").and_then(|(case, rest)| {
            let (at, why) = rest.split_once(": ")?;
            Some((case, at.parse().ok()?, why))
        });
        let Some((case, at, why)) = read else {
            return Err(unread("no `CASE: line N: WHY`"));
        };
        if out.entry(case).or_default().insert(at, why).is_some() {
            return Err(unread("a line listed twice"));
        }
    }
    Ok(out)
}

fn lists() -> Result<&'static Lists, &'static str> {
    LISTS.as_ref().map_err(String::as_str)
}

/// How a replay of a case against `adtb serve` differs at one line, as the lists state it.
#[cfg(feature = "scripts")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServeLine {
    /// It differs with exactly these messages.
    Differs(Vec<&'static str>),
    /// It agrees, or differs with each of its messages one of these.
    Varies(Vec<&'static str>),
    /// It differs as the parity over the simulated network lists, with these messages: each states
    /// the same in process and the same form over the wire.
    Parity(Vec<&'static str>),
}

/// Returns how a replay of case `case` against `adtb serve` differs at each line before
/// `before`, every line when `None`, a line absent where it agrees: as `serve-differs.txt` lists
/// it at the line, else as `parity-differs.txt` does; or the first line they cannot read.
#[cfg(feature = "scripts")]
pub(crate) fn serve_listed(
    case: &str,
    before: Option<usize>,
) -> Result<BTreeMap<usize, ServeLine>, &'static str> {
    let l = lists()?;
    let of_case = |d: &&Listed| d.case == case && before.is_none_or(|b| d.line < b);
    let mut out: BTreeMap<usize, ServeLine> = BTreeMap::new();
    for d in l.differs.iter().filter(of_case) {
        if !l.serve.iter().any(|s| s.case == case && s.line == d.line) {
            match out.entry(d.line).or_insert(ServeLine::Parity(Vec::new())) {
                ServeLine::Differs(m) | ServeLine::Varies(m) | ServeLine::Parity(m) => {
                    m.push(d.message);
                }
            }
        }
    }
    for d in l.serve.iter().filter(of_case) {
        let line = match d.agrees {
            Agrees::Yes => continue,
            Agrees::No => out.entry(d.line).or_insert(ServeLine::Differs(Vec::new())),
            Agrees::Either => out.entry(d.line).or_insert(ServeLine::Varies(Vec::new())),
        };
        match line {
            ServeLine::Differs(m) | ServeLine::Varies(m) | ServeLine::Parity(m) => {
                m.push(d.message);
            }
        }
    }
    Ok(out)
}

/// Returns the reason of each `[question: REASON]` section of `serve-differs.txt` that lists a
/// difference, or the first line the lists cannot read.
#[cfg(feature = "scripts")]
pub(crate) fn serve_questions() -> Result<BTreeSet<&'static str>, &'static str> {
    Ok((lists()?.serve.iter())
        .filter_map(|d| d.ruling.filter(|r| r.starts_with("question: ")))
        .collect())
}

/// Returns why a replay of case `case` may take long over the operations at each line
/// `replay-slow.txt` lists, or the first line the lists cannot read.
#[cfg(feature = "scripts")]
pub(crate) fn slow(case: &str) -> Result<BTreeMap<usize, &'static str>, &'static str> {
    Ok(lists()?.slow.get(case).cloned().unwrap_or_default())
}

/// Returns the name of each case `parity-differs.txt`, `serve-differs.txt`, `parity-reach.txt`,
/// `export-unexported.txt` or `replay-slow.txt` lists, as the runner names a case, or the first
/// line they cannot read.
pub fn listed_cases() -> Result<BTreeSet<&'static str>, &'static str> {
    let l = lists()?;
    let differ = l.differs.iter().chain(&l.serve).map(|d| d.case);
    let named = l.reach.keys().chain(l.unexported.keys());
    let named = named.chain(l.slow.keys()).copied();
    Ok(differ.chain(named).collect())
}

/// Returns the name of each case of `cases` an export writes a trace of: each but those
/// `export-unexported.txt` leaves out and those `parity-reach.txt` lists as run in process only.
/// Returns the first line the lists cannot read when one does not.
#[cfg(feature = "scripts")]
pub(crate) fn traced<'c>(
    cases: impl IntoIterator<Item = &'c Case>,
) -> Result<BTreeSet<String>, &'static str> {
    let l = lists()?;
    let alone = |at: &str| l.reach.get(at).is_some_and(|r| r.starts_with(ALONE));
    Ok((cases.into_iter())
        .map(|c| shown(&c.root, &c.path))
        .filter(|at| !l.unexported.contains_key(at.as_str()) && !alone(at))
        .collect())
}

/// Returns how far the parity `t` compares, as `parity-reach.txt` states it, `None` for every
/// operation.
fn reach(t: &Tally) -> Option<String> {
    match (&t.alone, &t.cut) {
        (Some(why), _) => Some(format!("{ALONE}{why}")),
        (None, Some((line, kind))) => Some(format!("up to line {line}: {kind}")),
        (None, None) => None,
    }
}

/// Returns whether `t` is that of a case left out of a covering run over the wire.
pub(super) fn covered(t: &Tally) -> bool {
    t.alone.as_deref() == Some(COVERED)
}

/// Returns the differences of `t`, the parity of `case`, as the runner reports them, with the
/// differences listed for it when they are those `t` found.
///
/// A case `parity-differs.txt` lists passes only while its differences are exactly those
/// listed, every case only while its parity compares as far as `parity-reach.txt` states, and
/// with `--export` only while the export leaves it out as `export-unexported.txt` states. A case a
/// covering run left out of the wire is held to none of these.
pub(super) fn found(case: &Case, t: &Tally) -> (Vec<Found>, Vec<Listed>) {
    if covered(t) {
        return (Vec::new(), Vec::new());
    }
    let at = shown(&case.root, &case.path);
    let lists = lists().ok();
    let listed: Vec<Listed> = (lists.iter().flat_map(|l| &l.differs))
        .filter(|l| l.case == at)
        .copied()
        .collect();
    let mut out = Vec::new();
    let mut passes = Vec::new();
    if listed.is_empty() {
        out.extend(t.differences.iter().map(|(line, m)| {
            Found::at(
                (*line > 0).then_some(*line),
                format!("{at}:{line}: parity: {m}"),
            )
        }));
    } else {
        let shown = |line: usize, m: &str| format!("differs at line {line}: {m}");
        let mut want: Vec<String> = listed.iter().map(|l| shown(l.line, l.message)).collect();
        let mut got: Vec<String> = (t.differences.iter()).map(|(l, m)| shown(*l, m)).collect();
        want.sort();
        got.sort();
        if want == got {
            passes = listed;
        } else {
            let head = format!("{at}:0: parity: the differences are not those listed");
            let mut f = Found::at(None, head);
            f.rows = Some(Compared {
                expected: want,
                actual: got,
            });
            out.push(f);
        }
    }
    if let Some(export) = &t.export {
        let want = lists.and_then(|l| l.unexported.get(at.as_str()).copied());
        let got = match export {
            Export::Unexported(why) => Some(why.as_str()),
            Export::Traced { .. } | Export::Failed(_) => None,
        };
        if want != got {
            let head = format!("{at}:0: export: the case is not left out as listed");
            let mut f = Found::at(None, head);
            let shown = |why: Option<&str>| why.unwrap_or("exported").to_owned();
            f.values = Some(Compared {
                expected: shown(want),
                actual: shown(got),
            });
            out.push(f);
        }
    }
    let want = lists.and_then(|l| l.reach.get(at.as_str()).copied());
    let got = reach(t);
    if want != got.as_deref() {
        let head = format!("{at}:0: parity: the comparison does not reach as listed");
        let mut f = Found::at(None, head);
        f.values = Some(Compared {
            expected: want.unwrap_or(EVERY).to_owned(),
            actual: got.unwrap_or_else(|| EVERY.to_owned()),
        });
        out.push(f);
    }
    (out, passes)
}

/// What a parity run counted over its cases.
#[derive(Clone, Debug, Default)]
pub struct Counts {
    /// The cases whose parity ran.
    pub cases: usize,
    /// The cases run both ways.
    pub both: usize,
    /// The counts of every case, summed.
    pub all: Tally,
    /// The cases not run both ways, by why.
    pub alone: BTreeMap<String, usize>,
    /// The cases whose comparison stopped at an operation no run past is comparable, by its kind.
    pub cut: BTreeMap<String, usize>,
    /// The cases that differ as listed with a difference listed as a defect.
    pub defects: usize,
    /// The cases that differ as listed with a difference listed by a ruling, by its reason.
    pub ruled: BTreeMap<&'static str, usize>,
    /// For an export: the cases exported, the operations they hold, the cases cut short by the
    /// kind of step that cut them, the cases not exported by why, and each export that failed.
    pub exported: usize,
    pub exported_ops: usize,
    pub export_cut: BTreeMap<String, usize>,
    pub unexported: BTreeMap<String, usize>,
    pub export_failed: Vec<String>,
}

impl Counts {
    /// Add case `t`, which passes by the differences `listed`.
    pub(super) fn add(&mut self, t: &Tally, listed: &[Listed]) {
        self.cases += 1;
        self.both += usize::from(t.both);
        self.all.add(t);
        if let Some(why) = &t.alone {
            *self.alone.entry(why.clone()).or_default() += 1;
        }
        if let Some((_, kind)) = &t.cut {
            *self.cut.entry(kind.clone()).or_default() += 1;
        }
        match &t.export {
            Some(Export::Traced { ops, cut }) => {
                self.exported += 1;
                self.exported_ops += ops;
                if let Some(k) = cut {
                    *self.export_cut.entry(k.clone()).or_default() += 1;
                }
            }
            Some(Export::Unexported(why)) => *self.unexported.entry(why.clone()).or_default() += 1,
            Some(Export::Failed(why)) => self.export_failed.push(why.clone()),
            None => {}
        }
        let sections: BTreeSet<Option<&'static str>> = listed.iter().map(|l| l.ruling).collect();
        for s in sections {
            match s {
                Some(r) => *self.ruled.entry(r).or_default() += 1,
                None => self.defects += 1,
            }
        }
    }
}

/// Returns the parity's counts, with each problem of the run: a list that does not read, no
/// operation compared while a case ran both ways or had a step with a wire form, and when
/// `floor`, each message of the parity table no case sent and an export of calls that checked no
/// call's result type.
pub(super) fn summary(c: &Counts, floor: bool) -> (String, Vec<String>) {
    let mut out = format!(
        "parity: {} of {} cases run both ways, {} operations compared\n",
        c.both, c.cases, c.all.compared
    );
    let line = |out: &mut String, head: &str, each: Vec<String>| {
        writeln!(out, "parity: {head}: {}", each.join(", ")).expect("a string takes text");
    };
    let counted = |m: &BTreeMap<String, usize>| m.iter().map(|(k, n)| format!("{k} {n}")).collect();
    line(
        &mut out,
        "cases run only in process, by why",
        counted(&c.alone),
    );
    line(
        &mut out,
        "steps with no wire form, by kind",
        counted(&c.all.skipped),
    );
    line(
        &mut out,
        "cases compared up to an operation, by kind",
        counted(&c.cut),
    );
    let sent = |m: &Message| {
        let s = if c.all.messages.contains(m) {
            "sent"
        } else {
            "unsent"
        };
        format!("{} {s}", m.name())
    };
    line(
        &mut out,
        "messages",
        Message::ALL.iter().map(sent).collect(),
    );
    let ruled = c
        .ruled
        .iter()
        .map(|(r, n)| format!("{n} by `{r}`"))
        .collect();
    line(
        &mut out,
        &format!("cases differing as listed: {} defects", c.defects),
        ruled,
    );
    if c.exported + c.unexported.len() + c.export_failed.len() > 0 {
        writeln!(
            out,
            "export: {} cases exported, {} operations",
            c.exported, c.exported_ops
        )
        .expect("a string takes text");
        line(
            &mut out,
            "export: cases cut short, by kind",
            counted(&c.export_cut),
        );
        line(
            &mut out,
            "export: cases not exported, by why",
            counted(&c.unexported),
        );
        writeln!(
            out,
            "export: {} calls of a bundle whose result type the server gives is the descriptor's",
            c.all.typed
        )
        .expect("a string takes text");
    }
    let mut problems = Vec::new();
    problems.extend(c.export_failed.iter().map(|f| format!("export: {f}")));
    if floor
        && c.exported + c.unexported.len() > 0
        && c.all.messages.contains(&Message::Call)
        && c.all.typed == 0
    {
        problems.push("export: calls were sent and no call's result type was checked".into());
    }
    if let Err(e) = lists() {
        problems.push(format!("parity: {e}"));
    }
    let formed = c.cases - c.alone.values().sum::<usize>();
    if formed > 0 && (c.both == 0 || c.all.compared == 0) {
        problems.push(format!(
            "parity: {formed} cases have a step with a wire form, and no operation was compared"
        ));
    }
    if floor {
        for m in Message::ALL.iter().filter(|m| !c.all.messages.contains(m)) {
            problems.push(format!("parity: no case sends {}", m.name()));
        }
    }
    (out, problems)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::runner::Format;

    const CASE: &str =
        "scripts/api/verify-or-deferrable-read-on-a-thread-holding-a-writer-is-refused.test";

    fn case() -> Case {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../adtb-sim/scripts");
        let path = root.join(CASE.trim_start_matches("scripts/"));
        Case {
            format: Format::Scripts,
            root,
            path,
            name: String::new(),
        }
    }

    fn heads(found: &[Found]) -> Vec<&str> {
        found.iter().map(|f| f.head.as_str()).collect()
    }

    /// A section awaiting a ruling states what it is about, so one that lists nothing is refused.
    #[test]
    fn a_question_that_lists_no_difference_is_refused() {
        let read = |text| read_differs("serve-differs.txt", text).map(|all| all.len());
        let listed = "[question: q]\na.test: differs at line 1: Call: x\n[defects]\n";
        assert_eq!(Ok(1), read(listed));
        for (text, line) in [
            ("[question: q]\n", 1),
            ("[question: q]\n# a comment\n\n[defects]\n", 1),
            (
                "[question: p]\na.test: differs at line 1: Call: x\n[question: q]\n",
                3,
            ),
        ] {
            let why = format!("serve-differs.txt:{line}: a question that lists no difference");
            assert_eq!(Err(why), read(text), "{text}");
        }
    }

    /// A listed case passes with exactly its listed differences and reach, and fails on any
    /// difference added, dropped or changed and on a comparison cut short or run in process only.
    #[test]
    fn a_listed_case_fails_on_any_change_of_its_differences_or_its_reach() {
        let listed: Vec<(usize, String)> = (lists().expect("the lists read").differs.iter())
            .filter(|l| l.case == CASE)
            .map(|l| (l.line, l.message.to_owned()))
            .collect();
        assert!(
            listed.len() > 1,
            "{CASE} is listed with several differences"
        );
        let tally = |differences: Vec<(usize, String)>| Tally {
            both: true,
            differences,
            ..Tally::default()
        };
        let (got, passes) = found(&case(), &tally(listed.clone()));
        assert_eq!(
            (Vec::<&str>::new(), listed.len()),
            (heads(&got), passes.len())
        );
        let differs = format!("{CASE}:0: parity: the differences are not those listed");
        let mut added = listed.clone();
        added.push((50, "Commit: completes later".into()));
        let mut changed = listed.clone();
        changed[0].1.push('!');
        for d in [added, listed[1..].to_vec(), changed] {
            let (got, passes) = found(&case(), &tally(d.clone()));
            assert_eq!(
                (vec![differs.as_str()], 0),
                (heads(&got), passes.len()),
                "{d:?}"
            );
        }
        let reach = format!("{CASE}:0: parity: the comparison does not reach as listed");
        let cut = Tally {
            cut: Some((40, "after a Fault step".into())),
            ..tally(listed)
        };
        let alone = Tally {
            both: false,
            alone: Some("no step has a wire form".into()),
            ..Tally::default()
        };
        for t in [cut, alone] {
            let (got, _) = found(&case(), &t);
            assert!(heads(&got).contains(&reach.as_str()), "{t:?}");
        }
    }
}
