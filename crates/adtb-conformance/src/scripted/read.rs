//! Read an engine script into steps, each `use` replaced by its fixture's steps.

use std::fs;
use std::path::Path;
use std::time::Duration;

use adtb_testkit::script::{Rows, blocks};

use super::checked::Checked;
use super::fail;
use super::fault::{self, Edit, Fault};
use super::session::starts_process;
use super::{Act, CtorName, Head, Knob, Step, Until, shown};

/// Returns the size `n` states, `Some(None)` for `default`, or `None` when it states none.
fn size(n: &str) -> Option<Option<usize>> {
    match n {
        "default" => Some(None),
        n => n.parse().ok().map(Some),
    }
}

fn option(rest: &str) -> Option<Head> {
    Some(match rest.split_once(' ').unwrap_or((rest, "")) {
        ("query_memory_bytes", "default") => Head::QueryMemory(None),
        ("query_memory_bytes", bytes) => Head::QueryMemory(Some(bytes.parse().ok()?)),
        ("workers", n) => Head::Knob(Knob::Workers, size(n)?),
        ("per_query_memory_bytes", n) => Head::Knob(Knob::PerQueryMemory, size(n)?),
        ("morsel_rows", n) => Head::Knob(Knob::MorselRows, size(n)?),
        ("range_pages", n) => Head::Knob(Knob::RangePages, size(n)?),
        ("spill_bytes", n) => Head::Knob(Knob::SpillBytes, size(n)?),
        ("fix_rounds", n) => Head::Knob(Knob::FixRounds, size(n)?),
        ("lock_tuples", n) => Head::Knob(Knob::LockTuples, size(n)?),
        ("lock_pages", n) => Head::Knob(Knob::LockPages, size(n)?),
        ("lock_ranges", n) => Head::Knob(Knob::LockRanges, size(n)?),
        ("lock_total", n) => Head::Knob(Knob::LockTotal, size(n)?),
        ("segment_size", n) => Head::Knob(Knob::SegmentSize, Some(n.parse().ok()?)),
        ("page_size", n) => {
            let bytes = size(n)?;
            u32::try_from(bytes.unwrap_or(0)).ok()?;
            Head::Knob(Knob::PageSize, bytes)
        }
        ("archive", "") => Head::Archive(None),
        ("archive", path) if !path.contains(' ') => Head::Archive(Some(path.to_owned())),
        ("file_root", path) if !path.is_empty() && !path.contains(' ') => {
            Head::FileRoot(path.to_owned())
        }
        ("export_roots", paths) => {
            Head::ExportRoots(paths.split_whitespace().map(str::to_owned).collect())
        }
        ("file_roots", paths) => {
            Head::FileRoots(paths.split_whitespace().map(str::to_owned).collect())
        }
        _ => return None,
    })
}

/// A reader of the rest of a directive's line after its first word.
type Reader = fn(&str) -> Option<Head>;

/// The directives, each by its first word.
const DIRECTIVES: [(&str, Reader); 57] = [
    ("mkdir", |rest| fault::file_edit(rest, fault::FileEdit::Dir)),
    ("spoil", fault::spoil),
    ("remove", |rest| {
        fault::file_edit(rest, fault::FileEdit::Remove)
    }),
    ("seed", |rest| Some(Head::Seed(rest.parse().ok()?))),
    ("use", |rest| valued(rest).map(Head::Use)),
    ("option", option),
    ("migrate", migrate),
    ("close", close),
    ("reopen", |rest| {
        let reading = rest.strip_prefix("reading");
        Some(Head::Reopen {
            reading: reading.is_some(),
            refused: refused(reading.unwrap_or(rest).trim_start())?,
        })
    }),
    ("schema", schema),
    ("role", |rest| valued(rest).map(Head::Role)),
    ("drop", drop_role),
    ("log", |rest| rest.is_empty().then_some(Head::Log)),
    ("bundle", bundle),
    ("call", call),
    ("advance", |rest| Some(Head::Advance(duration(rest)?))),
    ("grant", |rest| grant(false, rest)),
    ("revoke", |rest| grant(true, rest)),
    ("register", register),
    ("host", |rest| (!rest.is_empty()).then(|| host(rest))),
    ("loose", |rest| named(rest).map(Head::Loose)),
    ("begin", begin),
    ("commit", commit),
    ("rollback", rollback),
    ("run", |rest| rest.is_empty().then_some(Head::Run)),
    ("query", |rest| {
        rowsort(rest).map(|rowsort| Head::Query { rowsort })
    }),
    ("command", |rest| {
        rowsort(rest).map(|rowsort| Head::Command { rowsort })
    }),
    ("plan", |rest| rest.is_empty().then_some(Head::Plan)),
    ("error", |rest| valued(rest).map(Head::Error)),
    ("adhoc", |rest| {
        Some(Head::Adhoc(rest.strip_prefix("error ")?.to_owned()))
    }),
    ("failed", |rest| valued(rest).map(Head::Failed)),
    ("fatal", |rest| valued(rest).map(Head::Fatal)),
    ("retry", |rest| valued(rest).map(Head::Retry)),
    ("mark", fault::mark),
    ("restamp", fault::restamp),
    ("raw", |rest| match rest {
        "catalog rows" => Some(Head::Raw(None)),
        rest => fault::heap_words(rest, |r, c| {
            Head::Raw(Some(CtorName {
                relation: r,
                ctor: c,
            }))
        }),
    }),
    ("unseed", |rest| {
        let name = rest.trim();
        (!name.is_empty() && !name.contains(' '))
            .then(|| Head::Plant(adtb::testing::Plant::Unseed(name.to_owned())))
    }),
    ("damage", |rest| fault::fault(Fault::Damage, rest)),
    ("unreadable", |rest| fault::fault(Fault::Unreadable, rest)),
    ("flip", |rest| fault::fault(Fault::Flip, rest)),
    ("lose", |rest| fault::fault(Fault::Lose, rest)),
    ("tear", |rest| fault::fault(Fault::Tear, rest)),
    ("free", |rest| fault::fault(Fault::Free, rest)),
    ("arm", fault::arm),
    ("scribble", |rest| fault::edit(Edit::Scribble, rest)),
    ("leak", |rest| fault::edit(Edit::Leak, rest)),
    ("crash", |rest| Some(Head::Crash(fault::crash_at(rest)?))),
    ("fail", fail::fail),
    ("heal", |rest| rest.is_empty().then_some(Head::Heal)),
    ("name", |rest| Some(Head::Name(fault::Page::parse(rest)?))),
    ("restore", fault::restore),
    ("prove", fault::prove),
    ("probe", fault::probe),
    ("submit", |rest| task("submit", rest)),
    ("supply", |rest| task("supply", rest)),
    ("observe", |rest| task("observe", rest)),
    ("cancel", |rest| task("cancel", rest)),
];

/// Returns the first word of each directive.
pub fn directive_words() -> impl Iterator<Item = &'static str> {
    DIRECTIVES.iter().map(|(word, _)| *word)
}

/// Returns the prefixes and head of the directive `line` states, or `None` when it states none.
fn directive(line: &str) -> Option<(Prefix<'_>, Head)> {
    let (prefix, line) = prefixed(line);
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let (_, read) = DIRECTIVES.iter().find(|(w, _)| *w == word)?;
    let head = read(rest)?;
    prefix.admits(&head).then_some((prefix, head))
}

/// Returns `rest` when it states something.
fn valued(rest: &str) -> Option<String> {
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// Returns whether `rest` states `rowsort`, or `None` when it states anything else.
fn rowsort(rest: &str) -> Option<bool> {
    match rest {
        "" => Some(false),
        "rowsort" => Some(true),
        _ => None,
    }
}

/// Returns the refusal `rest` states as `refused VALUE`, `Some(None)` when it is empty.
fn refused(rest: &str) -> Option<Option<String>> {
    match rest.strip_prefix("refused ") {
        Some(v) => Some(Some(v.to_owned())),
        None => rest.is_empty().then_some(None),
    }
}

fn migrate(rest: &str) -> Option<Head> {
    if let Some(rest) = rest.strip_prefix("stored") {
        return Some(Head::Migrate {
            at: None,
            refused: refused(rest.trim_start())?,
            stored: true,
        });
    }
    Some(match rest.strip_prefix("at ") {
        Some(at) => {
            let (v, rest) = at.split_once(' ').unwrap_or((at, ""));
            Head::Migrate {
                at: Some(v.parse().ok().filter(|&v| v > 0)?),
                refused: refused(rest)?,
                stored: false,
            }
        }
        None => Head::Migrate {
            at: None,
            refused: refused(rest)?,
            stored: false,
        },
    })
}

fn schema(rest: &str) -> Option<Head> {
    let (rest, refused) = match rest.strip_prefix("refused ") {
        Some(v) => ("", Some(v.to_owned())),
        None => split(rest, " refused "),
    };
    let fixture = match rest {
        "" => None,
        rest => Some(named(rest.strip_prefix("use ")?)?),
    };
    Some(Head::Schema { fixture, refused })
}

fn drop_role(rest: &str) -> Option<Head> {
    let (name, error) = split(rest.strip_prefix("role ")?, " error ");
    Some(Head::DropRole {
        name: named(name)?,
        error,
    })
}

fn grant(revoke: bool, rest: &str) -> Option<Head> {
    Some(Head::Grant {
        revoke,
        error: match rest {
            "" => None,
            rest => Some(rest.strip_prefix("error ")?.to_owned()),
        },
    })
}

fn register(rest: &str) -> Option<Head> {
    let (rest, error) = refusal(rest)?;
    let (header, fixture) = bundled(rest)?;
    Some(Head::Register {
        header,
        fixture,
        error,
    })
}

/// Returns the head of `host` with names `rest`, `none` naming none.
fn host(rest: &str) -> Head {
    match rest {
        "none" => Head::Host(Vec::new()),
        names => Head::Host(names.split(' ').map(str::to_owned).collect()),
    }
}

/// Returns `rest` before `sep` and the text after it, or `rest` whole.
fn split<'a>(rest: &'a str, sep: &str) -> (&'a str, Option<String>) {
    match rest.split_once(sep) {
        Some((rest, v)) => (rest, Some(v.to_owned())),
        None => (rest, None),
    }
}

/// Returns `rest` before its refusal and the failure the refusal states: `error VALUE` as
/// `Rejected { reason: VALUE }`, `retry VALUE` as `Retry` and `fatal VALUE` as `Fatal`. Returns
/// `None` for more than one.
fn refusal(rest: &str) -> Option<(&str, Option<String>)> {
    let mut out = (rest, None);
    for (word, class) in [
        (" error ", "Rejected"),
        (" retry ", "Retry"),
        (" fatal ", "Fatal"),
    ] {
        if let Some((before, reason)) = out.0.split_once(word) {
            if out.1.is_some() {
                return None;
            }
            out = (before, Some(format!("{class} {{ reason: {reason} }}")));
        }
    }
    Some(out)
}

/// Returns the header and the fixture `use` names of a bundle's directive.
fn bundled(rest: &str) -> Option<(String, Option<String>)> {
    let (header, fixture) = match rest.strip_prefix("use ") {
        Some(name) => ("", Some(name.to_owned())),
        None => split(rest, " use "),
    };
    (!fixture.as_ref().is_some_and(|f| f.contains(' '))).then(|| (header.to_owned(), fixture))
}

fn bundle(rest: &str) -> Option<Head> {
    let (rest, refused) = split(rest, " refused ");
    let (header, fixture) = bundled(rest)?;
    Some(Head::Bundle {
        header,
        fixture,
        refused,
    })
}

fn begin(rest: &str) -> Option<Head> {
    let (rest, error) = refusal(rest)?;
    let (read_only, rest) = flag(rest, "read only ");
    let (deferrable, rest) = flag(rest, "deferrable ");
    let (name, id) = split(rest, " id ");
    Some(Head::Begin {
        name: named(name)?,
        read_only,
        deferrable,
        id: match id {
            Some(i) => Some(named(&i)?),
            None => None,
        },
        error,
    })
}

fn commit(rest: &str) -> Option<Head> {
    let (rest, error) = refusal(rest)?;
    let (name, position) = split(rest, " position ");
    Some(Head::Commit {
        name: named(name)?,
        position: match position {
            Some(p) => Some(named(&p)?),
            None => None,
        },
        error,
    })
}

fn close(rest: &str) -> Option<Head> {
    let error = match rest {
        "" => None,
        rest => match refusal(&format!(" {rest}"))? {
            ("", Some(error)) => Some(error),
            _ => return None,
        },
    };
    Some(Head::Close { error })
}

fn rollback(rest: &str) -> Option<Head> {
    let (rest, error) = refusal(rest)?;
    Some(Head::Rollback {
        name: named(rest)?,
        error,
    })
}

fn call(rest: &str) -> Option<Head> {
    let (rest, error) = refusal(rest)?;
    let mut words = rest.split(' ');
    let name = words.next().filter(|n| !n.is_empty())?;
    let ordinal = words.next().map(str::parse).transpose().ok()?;
    let (committed, rowsort) = match words.collect::<Vec<_>>()[..] {
        [] => (false, false),
        ["committed"] => (true, false),
        ["rowsort"] => (false, true),
        ["committed", "rowsort"] => (true, true),
        _ => return None,
    };
    let rows = ordinal.is_some() && error.is_none();
    (rows || !(committed || rowsort)).then(|| Head::Call {
        name: name.to_owned(),
        ordinal,
        committed,
        rowsort,
        error,
    })
}

/// Returns the head of the task directive `word` with the rest of its line `rest`.
fn task(word: &str, rest: &str) -> Option<Head> {
    let (rest, error) = refusal(rest)?;
    let (name, arg) = rest.split_once(' ').unwrap_or((rest, ""));
    let act = match (word, arg, error) {
        ("submit", arg, error) => Act::Submit {
            call: submitted(arg)?,
            error,
        },
        ("supply", "drained", None) => Act::Drained,
        ("supply", n, None) => Act::Supply(n.parse().ok()?),
        ("observe", "", Some(error)) => Act::Observe(Until::Failed(error)),
        ("observe", stop, None) => Act::Observe(match stop {
            "batch" => Until::Batch,
            "end" => Until::End,
            "read" => Until::Read,
            "committed" => Until::Committed,
            "incomplete" => Until::Incomplete,
            _ => return None,
        }),
        ("cancel", "", None) => Act::Cancel,
        ("cancel", "drop", None) => Act::Drop,
        ("cancel", idle, None) => Act::Idle(duration(idle.strip_prefix("idle ")?)?),
        _ => return None,
    };
    Some(Head::Task {
        name: named(name)?,
        act,
    })
}

/// Returns the registered call `arg` names as `call NAME ORDINAL`, `Some(None)` when it is empty.
fn submitted(arg: &str) -> Option<Option<(String, u32)>> {
    if arg.is_empty() {
        return Some(None);
    }
    match call(arg.strip_prefix("call ")?)? {
        Head::Call {
            name,
            ordinal: Some(ordinal),
            committed: false,
            rowsort: false,
            error: None,
        } => Some(Some((name, ordinal))),
        _ => None,
    }
}

fn flag<'a>(rest: &'a str, word: &str) -> (bool, &'a str) {
    rest.strip_prefix(word)
        .map_or((false, rest), |rest| (true, rest))
}

fn named(name: &str) -> Option<String> {
    (!name.is_empty() && !name.contains(' ')).then(|| name.to_owned())
}

/// Returns the duration `text` states as a count of `s`, `m`, `h` or `d`.
fn duration(text: &str) -> Option<Duration> {
    if let Some(ms) = text.strip_suffix("ms") {
        return Some(Duration::from_millis(ms.parse().ok()?));
    }
    let unit = match text.chars().last()? {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return None,
    };
    let count: u64 = text[..text.len() - 1].parse().ok()?;
    Some(Duration::from_secs(count.checked_mul(unit)?))
}

/// The prefixes of a directive.
#[derive(Default)]
struct Prefix<'a> {
    txn: Option<&'a str>,
    cancelled: bool,
    role: Option<&'a str>,
    request: Option<u64>,
    assert: Option<&'a str>,
}

/// Returns the `in NAME [cancelled]`, `as ROLE`, `request N` and `assert VALUE` prefixes of
/// `line`, in that order, and the directive after them.
fn prefixed(line: &str) -> (Prefix<'_>, &str) {
    let mut p = Prefix::default();
    let mut line = line;
    if let Some((txn, rest)) = line.strip_prefix("in ").and_then(|r| r.split_once(' ')) {
        (p.txn, line) = (Some(txn), rest);
        if let Some(rest) = line.strip_prefix("cancelled ") {
            (p.cancelled, line) = (true, rest);
        }
    }
    if let Some((role, rest)) = line.strip_prefix("as ").and_then(|r| r.split_once(' ')) {
        (p.role, line) = (Some(role), rest);
    }
    let numbered = line
        .strip_prefix("request ")
        .and_then(|r| r.split_once(' '));
    if let Some((n, rest)) = numbered.and_then(|(n, rest)| Some((n.parse().ok()?, rest))) {
        (p.request, line) = (Some(n), rest);
    }
    if let Some(rest) = line.strip_prefix("assert ") {
        let end = value_end(rest);
        (p.assert, line) = (Some(&rest[..end]), rest[end..].trim_start());
    }
    (p, line)
}

/// Returns the length of the value `text` begins: up to the first space outside brackets and
/// quotes that no `{` follows.
fn value_end(text: &str) -> usize {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for (i, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if quoted => {}
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth = depth.saturating_sub(1),
            ' ' if depth == 0 && !text[i..].trim_start().starts_with('{') => return i,
            _ => {}
        }
    }
    text.len()
}

impl Prefix<'_> {
    /// Returns whether these prefixes may stand before `head`.
    fn admits(&self, head: &Head) -> bool {
        let sent = matches!(
            head,
            Head::Run | Head::Query { .. } | Head::Error(_) | Head::Failed(_)
        );
        let call = matches!(
            head,
            Head::Call {
                ordinal: Some(_),
                ..
            }
        );
        let role = sent
            || matches!(
                head,
                Head::Call { .. } | Head::Grant { .. } | Head::Register { .. }
            );
        let txn = self.role.is_none()
            && self.assert.is_none()
            && (sent
                || call
                || matches!(
                    head,
                    Head::Plan | Head::ProbePlan | Head::Fatal(_) | Head::Retry(_)
                ));
        let assert = sent || call || matches!(head, Head::Begin { .. });
        let failed = !matches!(head, Head::Failed(_)) || self.role.is_some();
        let cancelled = matches!(head, Head::Error(_) | Head::Call { error: Some(_), .. });
        let submit = matches!(
            head,
            Head::Task {
                act: Act::Submit { .. },
                ..
            }
        );
        let request = (self.role.is_some() && (sent || call)) || (submit && self.role.is_none());
        failed
            && (self.request.is_none() || request)
            && (!self.cancelled || cancelled)
            && (self.role.is_none() || role)
            && (self.txn.is_none() || txn)
            && (self.assert.is_none() || assert)
    }
}

impl Head {
    /// Returns whether the directive may take a body or none.
    fn free(&self) -> bool {
        matches!(
            self,
            Head::Call {
                ordinal: Some(_),
                ..
            } | Head::Migrate { at: Some(_), .. }
                | Head::Task {
                    act: Act::Submit { call: Some(_), .. },
                    ..
                }
                | Head::Schema {
                    fixture: Some(_),
                    ..
                }
        )
    }

    /// Returns whether the directive leaves the open database alone: it states what a later open
    /// takes, moves the clock, works on files beside those of a database, or is an `adhoc` text,
    /// which a script gives there to meet the files a restore wrote.
    fn leaves_open(&self) -> bool {
        matches!(
            self,
            Head::QueryMemory(_)
                | Head::ExportRoots(_)
                | Head::FileRoots(_)
                | Head::FileRoot(_)
                | Head::Archive(_)
                | Head::Knob(..)
                | Head::Files(_)
                | Head::Log
                | Head::Bundle { .. }
                | Head::Host(_)
                | Head::Advance(_)
                | Head::Restore(_)
                | Head::Prove { .. }
                | Head::Adhoc(_)
        )
    }

    /// Returns whether expected rows follow the directive.
    fn takes_rows(&self) -> bool {
        match self {
            Head::Query { .. }
            | Head::Command { .. }
            | Head::Plan
            | Head::ProbePlan
            | Head::ProbeChecks(_)
            | Head::ProbeWire
            | Head::ProbeArrow
            | Head::ProbeLocks(_)
            | Head::ProbeChecked(_)
            | Head::Probe(_)
            | Head::Call {
                ordinal: Some(_),
                error: None,
                ..
            } => true,
            Head::Restore(r) => !r.refused(),
            Head::Task {
                act: Act::Observe(until),
                ..
            } => *until != Until::Batch,
            Head::Prove { want, .. } => want.is_none(),
            _ => false,
        }
    }
}

/// Returns whether the directive `line` states is followed by expected rows.
pub(super) fn takes_rows(line: &str) -> Rows {
    if directive(line).is_some_and(|(_, head)| head.takes_rows()) {
        Rows::Required
    } else {
        Rows::Never
    }
}

/// Returns whether `line` states a directive.
pub(super) fn starts(line: &str) -> bool {
    directive(line).is_some()
}

/// Returns the steps of the script at `path`, its fixtures under `root`.
///
/// Returns an error for a script holding no directive but `seed` and `use`, and for one with a step
/// on the open database after a restore, which later opens leave for the restored file.
pub(super) fn script(root: &Path, path: &Path) -> Result<Vec<Step>, String> {
    let steps = read(root, path, &mut Vec::new())?;
    if steps
        .iter()
        .all(|s| s.via.is_some() || matches!(s.head, Head::Seed(_)))
    {
        return Err(format!(
            "{}: the script holds no directive but `seed` and `use`",
            shown(root, path)
        ));
    }
    let mut restored = false;
    for s in &steps {
        if starts_process(&s.head) || matches!(s.head, Head::Close { .. }) {
            restored = false;
        } else if restored && !s.head.leaves_open() {
            return Err(format!(
                "{}:{}: the step runs on the database that was open before the `restore`: \
                 `reopen` opens the restored file",
                shown(root, path),
                s.line
            ));
        }
        restored |= matches!(&s.head, Head::Restore(r) if !r.refused());
    }
    Ok(steps)
}

/// Returns the steps of the file at `path`, each `use` replaced by its fixture's steps under
/// `root`, `uses` naming the fixtures being read.
fn read(root: &Path, path: &Path, uses: &mut Vec<String>) -> Result<Vec<Step>, String> {
    let at = shown(root, path);
    let text = fs::read_to_string(path).map_err(|e| format!("{at}: {e}"))?;
    let found = blocks(&text, &starts, &takes_rows)
        .map_err(|u| format!("{at}:{}: {}", u.line(), u.message()))?;
    let mut out = Vec::new();
    for b in found {
        let Some((prefix, mut head)) = directive(b.head()) else {
            return Err(format!(
                "{at}:{}: `{}` is not a directive",
                b.line(),
                b.head()
            ));
        };
        let bodied = matches!(
            head,
            Head::Migrate { .. }
                | Head::Log
                | Head::Run
                | Head::Query { .. }
                | Head::Command { .. }
                | Head::Plan
                | Head::ProbePlan
                | Head::ProbeWire
                | Head::ProbeArrow
                | Head::Error(_)
                | Head::Adhoc(_)
                | Head::Failed(_)
                | Head::Fatal(_)
                | Head::Retry(_)
                | Head::Grant { .. }
                | Head::Loose(_)
                | Head::Task {
                    act: Act::Submit { call: None, .. },
                    ..
                }
                | Head::Edit {
                    edit: Edit::Scribble,
                    ..
                }
                | Head::Raw(..)
        ) || matches!(
            &head,
            Head::Bundle { fixture: None, .. }
                | Head::Register { fixture: None, .. }
                | Head::Schema { fixture: None, .. }
                | Head::ProbeChecked(Checked::Adhoc(..))
        );
        let free = head.free();
        if !free && bodied == b.body().trim().is_empty() {
            let needs = if bodied { "a body" } else { "no body" };
            return Err(format!("{at}:{}: `{}` takes {needs}", b.line(), b.head()));
        }
        let line = b.line();
        let body =
            fixture_body(root, &mut head, b.body()).map_err(|e| format!("{at}:{line}: {e}"))?;
        if let Head::Use(name) = &head {
            if uses.contains(name) {
                return Err(format!(
                    "{at}:{}: `use` cycle: {} -> {name}",
                    line,
                    uses.join(" -> ")
                ));
            }
            uses.push(name.clone());
            let fixture = root.join("fixtures").join(format!("{name}.fixture"));
            let steps = read(root, &fixture, uses).map_err(|e| format!("{at}:{line}: {e}"))?;
            uses.pop();
            out.extend(steps.into_iter().map(|s| Step {
                via: s.via.or(Some((s.at, s.line))),
                at: at.clone(),
                line,
                ..s
            }));
            continue;
        }
        if matches!(head, Head::Seed(_)) && !out.is_empty() {
            return Err(format!("{at}:{line}: `seed` is the first directive"));
        }
        out.push(Step {
            at: at.clone(),
            line,
            via: None,
            role: prefix.role.map(str::to_owned),
            txn: prefix.txn.map(str::to_owned),
            cancelled: prefix.cancelled,
            request: prefix.request,
            assert: prefix.assert.map(str::to_owned),
            head,
            body,
            rows: b.rows().to_vec(),
        });
    }
    Ok(out)
}

/// Returns the body of a step of `head` written with `body`, a bundle's fixture in its place.
/// A schema's fixture name in `head` becomes the fixture's text.
fn fixture_body(root: &Path, head: &mut Head, body: &str) -> Result<String, String> {
    let read = |name: &str, extension: &str| {
        let fixture = root.join("fixtures").join(format!("{name}.{extension}"));
        fs::read_to_string(&fixture).map_err(|e| format!("{}: {e}", shown(root, &fixture)))
    };
    match head {
        Head::Bundle {
            fixture: Some(name),
            ..
        }
        | Head::Register {
            fixture: Some(name),
            ..
        } => read(name, "bundle"),
        Head::Schema {
            fixture: Some(name),
            ..
        } => {
            *name = read(name, "schema")?;
            Ok(body.to_owned())
        }
        _ => Ok(body.to_owned()),
    }
}

/// Returns the migrations of `body`, each starting at a `module` line.
pub(super) fn migrations(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in body.lines() {
        if line.starts_with("module ") || out.is_empty() {
            out.push(String::new());
        }
        let cur = out.last_mut().expect("a migration");
        cur.push_str(line);
        cur.push('\n');
    }
    out
}
