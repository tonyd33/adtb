//! Parity of the in-process API and the wire: each case runs twice on the simulator, once with
//! every step in process and once with each step that has a wire form sent through the Rust
//! client to a server in the same simulated process, and the outcome of each operation of the
//! two runs is compared.
//!
//! An operation's outcome is the ResultType body of each result and its rows in the wire
//! encoding, in order when the in-process result is ordered and as a multiset otherwise; or the
//! refusal, as the wire encoding of its value of the prelude sum `Error`, or a handshake's
//! refusal by its reason; with the completion and the attempts where the in-process API states
//! them. A completion is a read at a snapshot or a commit, at the rank of its position among the
//! commit positions the run's operations reported, and so is a position a refusal names: the
//! wire run commits its peer mappings and its server the audit rows of its logins and calls, which
//! the run in process does not, so these positions compare by order and not by value. Rows are
//! compared by value.
//!
//! The in-process run is the case's own run on the engine, which notes the outcome of each
//! operation of a step with a wire form as it makes it; the wire run makes the case again with
//! those steps sent through the client, up to the last such step. A step with no wire form runs
//! in process in both runs and is counted by its kind. A step that acts on what lies elsewhere in
//! the wire run, its pages, I/O or processes, or a session or call named by its key, ends the
//! comparison: the operations after it are not compared, and the case is counted by its kind.
//!
//! A call refused at its bundle in process agrees with the Hello of the fresh connection it goes
//! over refused for the same reason, which carries no field.
//!
//! Limits:
//! - Both runs encode rows with `api::wire::to_wire`, so a defect of the value encoder makes the
//!   same bytes on both sides and the parity cannot see it.
//! - The wire run writes a peer mapping of each role that exists before it first connects as it, so
//!   the only peer it sends that no rule matches is one of a role that does not exist.

#[cfg(feature = "scripts")]
mod canon;
#[cfg(feature = "scripts")]
pub(crate) mod cover;
#[cfg(feature = "scripts")]
mod files;
#[cfg(feature = "scripts")]
mod note;
#[cfg(feature = "scripts")]
pub(crate) mod side;
#[cfg(feature = "scripts")]
mod wire;

use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "scripts")]
pub(crate) use files::{checked, error_parts, in_txn};
#[cfg(feature = "scripts")]
pub(crate) use note::{
    at, note, noted_begin, noted_commit, noted_end, noted_in, noted_text, noting, recorded,
};
#[cfg(not(feature = "scripts"))]
pub(crate) use unnoted::{at, noted_begin, noted_end, noted_in, noted_text};
/// The client id of the program an engine script stands for: its role sessions' request ids,
/// and the Hello of each connection of its wire run, carry it.
#[cfg(feature = "scripts")]
pub(crate) const CLIENT: [u8; 16] = *b"adtb-script-run\x01";
#[cfg(feature = "scripts")]
pub(crate) use wire::{
    Conn, Sent, WireLeg, call_item, client, drained, ended, failed, laid, left, refused, replied,
    type_hex, unbound, unbroken,
};

/// The cover of an engine built without the `scripts` feature, which makes no parity run.
#[cfg(not(feature = "scripts"))]
pub(crate) mod cover {
    use std::sync::Arc;

    #[derive(Debug, Default)]
    pub(crate) struct Cover;

    pub(crate) const COVERED: &str = "";

    pub(crate) fn covering<T>(_: Option<&Arc<Cover>>, _: usize, run: impl FnOnce() -> T) -> T {
        run()
    }
}

/// The notes of an engine built without the `scripts` feature, which makes no parity run.
#[cfg(not(feature = "scripts"))]
mod unnoted {
    use adtb::runtime::Runtime;
    use adtb::{AdHocTransaction, Database, DynRows, Error, TextResults};

    pub(crate) fn at(_: Option<usize>) {}

    pub(crate) fn noted_text<R: Runtime>(_: &Database<R>, _: &Result<TextResults, Error>) {}

    pub(crate) fn noted_in<R: Runtime>(
        _: &AdHocTransaction<'_, R>,
        _: &Result<Vec<DynRows>, Error>,
    ) {
    }

    pub(crate) fn noted_begin<R: Runtime>(_: &Result<AdHocTransaction<'_, R>, Error>) {}

    pub(crate) fn noted_end(_: &'static str, _: &Result<(), Error>) {}
}

/// A message of the parity table of the server protocol, of the milestone 10 set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Message {
    HelloBinding,
    Call,
    CallText,
    Begin,
    CallInTxn,
    Commit,
    Rollback,
    BeginAdHoc,
    CallTextInTxn,
    Cancel,
}

impl Message {
    pub const ALL: [Message; 10] = [
        Message::HelloBinding,
        Message::Call,
        Message::CallText,
        Message::Begin,
        Message::CallInTxn,
        Message::Commit,
        Message::Rollback,
        Message::BeginAdHoc,
        Message::CallTextInTxn,
        Message::Cancel,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Message::HelloBinding => "Hello binding",
            Message::Call => "Call",
            Message::CallText => "CallText",
            Message::Begin => "Begin",
            Message::CallInTxn => "Call with txn",
            Message::Commit => "Commit",
            Message::Rollback => "Rollback",
            Message::BeginAdHoc => "Begin in an ad hoc session",
            Message::CallTextInTxn => "CallText with txn",
            Message::Cancel => "Cancel",
        }
    }
}

/// A position on the database's history.
#[cfg(feature = "scripts")]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Pos {
    pub(crate) epoch: u64,
    pub(crate) lsn: u64,
    pub(crate) history: u64,
}

/// `(EPOCH, LSN, HISTORY)`, as `parity-differs.txt` states a position.
#[cfg(feature = "scripts")]
impl std::fmt::Debug for Pos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({}, {}, {})", self.epoch, self.lsn, self.history)
    }
}

#[cfg(feature = "scripts")]
/// How an operation completed, where the in-process API states it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Completion {
    Read(Pos),
    Commit(Pos),
    Neither,
}

#[cfg(feature = "scripts")]
/// One result: the body of its ResultType, none for a registered call's, and its elements in the
/// wire encoding, in the order they came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub(crate) result_type: Option<Vec<u8>>,
    pub(crate) rows: Vec<Vec<u8>>,
    /// Whether the rows come in the order of an `order by`, as the in-process result states.
    pub(crate) ordered: Option<bool>,
    /// The type the rows read at when no ResultType describes them.
    pub(crate) ty: Option<adtb_wire::wire::Type>,
    /// Why the in-process rows have no wire encoding, `rows` then holding an empty one per row.
    pub(crate) unread: Option<String>,
}

#[cfg(feature = "scripts")]
/// What one operation returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Refused or failed with the error whose value of the prelude sum `Error` has this wire
    /// encoding, shown as the run can show it.
    Failed {
        value: Vec<u8>,
        shown: String,
    },
    /// A handshake or bind refused, by the reason the table of refusals before Ready names.
    Unbound(String),
    Bound,
    Opened,
    Done {
        items: Vec<Item>,
        completion: Option<Completion>,
        attempts: Option<u64>,
    },
    /// The client refused the request before it sent any of it.
    Unsent,
    /// The run could not make the operation, for this reason.
    Unrun(String),
}

#[cfg(feature = "scripts")]
/// One operation of a step and its outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Observed {
    pub(crate) line: usize,
    pub(crate) op: &'static str,
    pub(crate) outcome: Outcome,
}

#[cfg(feature = "scripts")]
/// What one run of a case observed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Run {
    pub(crate) observed: Vec<Observed>,
    /// The keys the texts of the case state.
    pub(crate) given: BTreeSet<[u8; 16]>,
    /// The steps with no wire form, by kind.
    pub(crate) skipped: BTreeMap<String, usize>,
    pub(crate) messages: BTreeSet<Message>,
    /// The command that runs only in process, by each line whose text is one.
    pub(crate) local: BTreeMap<usize, &'static str>,
    /// Why the run stopped short, when it did.
    pub(crate) stopped: Option<String>,
    /// Each operation the client made, as a trace states it.
    pub(crate) sent: Vec<serde_json::Value>,
    /// Each bundle file registered, with the log it is checked over.
    pub(crate) bundles: Vec<(Vec<String>, String)>,
    /// The files a setup run left.
    pub(crate) files: BTreeMap<String, Vec<u8>>,
    /// The wall clock a setup run ended at.
    pub(crate) ended: Option<std::time::SystemTime>,
    /// The roles a setup run set a password for.
    pub(crate) roles: Vec<String>,
    /// The bundle files the last open of the run deployed.
    pub(crate) deployed: Vec<String>,
    /// The file the last open of the run opened.
    pub(crate) database: Option<String>,
    /// The open settings of the last open of a setup run, `NAME=VALUE`.
    pub(crate) settings: Vec<String>,
}

#[cfg(feature = "scripts")]
/// Returns the password a trace's client proves role `role` with.
pub(crate) fn password(role: &str) -> String {
    format!("trace-{role}")
}

#[cfg(feature = "scripts")]
/// Each file setting that bounds by the clock what a client asks for and is by default shorter than
/// a replay may take, with a value none reaches.
const CLOCKED: [(&str, &str); 2] = [
    ("TransactionLimit", "{ limit: None }"),
    ("StreamIdleLimit", "{ limit: 1d }"),
];

#[cfg(feature = "scripts")]
/// Returns whether one of `bodies`, the texts of a case's steps, sets the file setting `name` or
/// reads the file settings, and so observes the value it has.
fn observes(bodies: &[String], name: &str) -> bool {
    bodies.iter().any(|body| {
        let (tokens, _) = adtb_lang::lex::lex(body);
        let words: Vec<&str> = tokens.iter().map(|t| &body[t.span.range()]).collect();
        (words.windows(3))
            .any(|w| w == ["set", "setting", name] || w == ["catalog", "::", "settings"])
    })
}

#[cfg(feature = "scripts")]
/// Make `db`, which a setup run leaves, ready to serve to a replay of the case whose steps hold the
/// texts `bodies` and whose run over the wire is `wire`: set the owner and each role it connects as
/// their passwords, and lift each limit of [`CLOCKED`] whose value the case does not observe.
/// Returns the roles whose password is set, or why it is not ready.
pub(crate) fn prepared<R: adtb::runtime::Runtime>(
    db: &adtb::Database<R>,
    bodies: &[String],
    wire: &[serde_json::Value],
) -> Result<Vec<String>, String> {
    for (setting, value) in CLOCKED.iter().filter(|(name, _)| !observes(bodies, name)) {
        let text = format!("set setting {setting} = {value}");
        db.query_text(&text, &[], &adtb::CallOptions::default())
            .map_err(|e| format!("`{text}` is refused: {}", crate::refusal_text(&e)))?;
    }
    let connects = |role: &str| role == "owner" || wire.iter().any(|op| op["role"] == role);
    passwords_set(db, connects)
}

#[cfg(feature = "scripts")]
/// Set each role of `db` that `connects` its [`password`]. Returns those roles, or why one is not
/// set.
fn passwords_set<R: adtb::runtime::Runtime>(
    db: &adtb::Database<R>,
    connects: impl Fn(&str) -> bool,
) -> Result<Vec<String>, String> {
    let roles = "from r in catalog::roles select r.name";
    let named = db
        .query_text(roles, &[], &adtb::CallOptions::default())
        .map_err(|e| format!("the roles do not read: {}", crate::refusal_text(&e)))?;
    let mut out = Vec::new();
    for row in named.items.into_iter().flatten() {
        let Ok(adtb::Value::Text(role)) = row else {
            return Err(format!("a role's name reads as {row:?}"));
        };
        let role = role.to_string();
        if !connects(&role) {
            continue;
        }
        db.role_authority()
            .set_password(&role, &password(&role))
            .map_err(|e| {
                format!(
                    "the password of `{role}` is not set: {}",
                    crate::refusal_text(&e)
                )
            })?;
        out.push(role);
    }
    Ok(out)
}

#[cfg(feature = "scripts")]
/// Returns each open setting `db` was opened with that `adtb serve --option` takes, `NAME=VALUE` as
/// `sys::process_options` shows it, or why they do not read.
pub(crate) fn open_settings<R: adtb::runtime::Runtime>(
    db: &adtb::Database<R>,
) -> Result<Vec<String>, String> {
    let shown = r#"from o in sys::process_options select o.name ++ "=" ++ o.value"#;
    let rows = db
        .query_text(shown, &[], &adtb::CallOptions::default())
        .map_err(|e| format!("the open settings do not read: {}", crate::refusal_text(&e)))?;
    let mut out = Vec::new();
    for row in rows.items.into_iter().flatten() {
        let Ok(adtb::Value::Text(setting)) = row else {
            return Err(format!("an open setting reads as {row:?}"));
        };
        let name = setting.split_once('=').map_or(&*setting, |(name, _)| name);
        let named = adtb::OpenSetting::named(name)
            .ok_or_else(|| format!("`{name}` is shown as an open setting and is none"))?;
        if named.takes_text() {
            out.push(setting.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// Each command that runs only in process.
#[cfg(feature = "scripts")]
const LOCAL: [&str; 3] = ["compact into", "apply migrations", "restore"];

#[cfg(feature = "scripts")]
impl Run {
    /// Take `text`, one of the case's at `line`, for the keys it states and whether a server runs it.
    pub(crate) fn state(&mut self, line: usize, text: &str) {
        let local = (LOCAL.into_iter()).find(|command| text.trim_start().starts_with(command));
        self.local.extend(local.map(|command| (line, command)));
        self.given.extend(canon::stated(text));
    }

    pub(crate) fn observe(&mut self, line: usize, op: &'static str, outcome: Outcome) {
        self.observed.push(Observed { line, op, outcome });
    }

    pub(crate) fn skip(&mut self, kind: &str) {
        *self.skipped.entry(kind.to_owned()).or_default() += 1;
    }
}

/// What the parity of one case found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    /// Whether the case had a step with a wire form, and so ran both ways.
    pub both: bool,
    /// The operations compared.
    pub compared: usize,
    /// The steps with no wire form, by kind.
    pub skipped: BTreeMap<String, usize>,
    pub messages: BTreeSet<Message>,
    /// Each difference, `LINE: MESSAGE`.
    pub differences: Vec<(usize, String)>,
    /// Why the case did not run both ways, when it did not.
    pub alone: Option<String>,
    /// The line the comparison stopped at, as no run past it is comparable, and the kind of
    /// operation there.
    pub cut: Option<(usize, String)>,
    /// What an export of the case's trace wrote, for an export.
    pub export: Option<Export>,
    /// For an export, the calls of the run over the wire whose result type the server gave
    /// equals the one their bundle's descriptor gives.
    pub typed: usize,
}

/// What the export of one case's trace wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Export {
    /// The trace, of this many operations, ended at a step of this kind when cut.
    Traced { ops: usize, cut: Option<String> },
    /// No trace, for a setup step of this kind or this reason.
    Unexported(String),
    /// The export failed, for this reason.
    Failed(String),
}

impl Tally {
    /// Add `other`'s counts to these.
    pub fn add(&mut self, other: &Tally) {
        self.both |= other.both;
        self.compared += other.compared;
        self.typed += other.typed;
        for (k, n) in &other.skipped {
            *self.skipped.entry(k.clone()).or_default() += n;
        }
        self.messages.extend(other.messages.iter().copied());
    }
}

#[cfg(feature = "scripts")]
/// Returns what comparing the in-process run `process` with the wire run `wire` finds.
pub(crate) fn compared(process: &Run, wire: &Run) -> Tally {
    let mut t = Tally {
        both: true,
        skipped: process.skipped.clone(),
        messages: wire.messages.clone(),
        ..Tally::default()
    };
    for (run, side) in [(process, "in process"), (wire, "over the wire")] {
        if let Some(why) = &run.stopped {
            t.differences
                .push((0, format!("the run {side} stops: {why}")));
        }
    }
    let both = &canon::uuids(&process.observed) & &canon::uuids(&wire.observed);
    let given = &both | &process.given;
    let ps = ranked(&process.observed, &given);
    let ws = ranked(&wire.observed, &given);
    for i in 0..ps.len().max(ws.len()) {
        match (ps.get(i), ws.get(i)) {
            (Some(p), Some(w)) if p.line == w.line && p.op == w.op => {
                if let Outcome::Done { items, .. } = &p.outcome
                    && items.iter().any(|i| i.unread.is_some())
                {
                    t.cut = Some((
                        p.line,
                        format!("{}: a result with no wire encoding in process", p.op),
                    ));
                    break;
                }
                t.compared += 1;
                let raw = (&process.observed[i].outcome, &wire.observed[i].outcome);
                let local = process.local.get(&p.line).is_some_and(|command| {
                    let refused = shown(&w.outcome);
                    refused.starts_with(
                        r#"refused {"ctor":"Rejected","fields":{"reason":{"ctor":"Invalid","#,
                    ) && refused.contains(&format!("`{command}`"))
                        && refused.contains("in process")
                });
                if local || canon::refused_at_bind(raw.0, raw.1) {
                    continue;
                }
                if let Some(d) = differs(&p.outcome, &w.outcome) {
                    t.differences.push((p.line, format!("{}: {d}", p.op)));
                }
            }
            (p, w) => {
                let at = p.or(w).map_or(0, |o| o.line);
                let shown = |o: Option<&Observed>| {
                    o.map_or_else(
                        || "nothing".into(),
                        |o| format!("{} at line {}", o.op, o.line),
                    )
                };
                t.differences.push((
                    at,
                    format!(
                        "the runs part: in process {}, over the wire {}",
                        shown(p),
                        shown(w)
                    ),
                ));
                break;
            }
        }
    }
    t
}

#[cfg(feature = "scripts")]
/// Returns `observed` in canonical form, the keys `given` by value, with each position replaced by its rank: how many commit
/// positions the operations reported lie below it, and for a snapshot, how many lie at it. The
/// wire run's server commits audit rows between them, so a snapshot lies at or past the last
/// commit it sees, and a position an error names at or before the next.
fn ranked(observed: &[Observed], given: &BTreeSet<[u8; 16]>) -> Vec<Observed> {
    let commits: Vec<Pos> = observed
        .iter()
        .filter_map(|o| match o.outcome {
            Outcome::Done {
                completion: Some(Completion::Commit(p)),
                ..
            } => Some(p),
            _ => None,
        })
        .collect();
    // The histories of two databases of one case are in no order.
    let place = |p: &Pos| (p.epoch, p.lsn);
    let rank = |p: Pos| commits.iter().filter(|c| place(c) < place(&p)).count() as u64;
    let at = |p: Pos| commits.iter().filter(|c| place(c) == place(&p)).count() as u64;
    canon::canonical(observed, given, &rank)
        .into_iter()
        .map(|mut o| {
            if let Outcome::Done {
                completion: Some(c),
                ..
            } = &mut o.outcome
            {
                *c = match *c {
                    Completion::Read(p) => Completion::Read(Pos {
                        epoch: rank(p) + at(p),
                        lsn: 0,
                        history: 0,
                    }),
                    Completion::Commit(p) => Completion::Commit(Pos {
                        epoch: rank(p),
                        lsn: 0,
                        history: 0,
                    }),
                    Completion::Neither => Completion::Neither,
                };
            }
            o
        })
        .collect()
}

#[cfg(feature = "scripts")]
/// Returns how the wire outcome `w` differs from the in-process outcome `p`, if it does. A
/// completion or attempts the in-process API does not state is not compared.
fn differs(p: &Outcome, w: &Outcome) -> Option<String> {
    match (p, w) {
        (
            Outcome::Done {
                items: pi,
                completion: pc,
                attempts: pa,
            },
            Outcome::Done {
                items: wi,
                completion: wc,
                attempts: wa,
            },
        ) => {
            if pi.len() != wi.len() {
                return Some(format!(
                    "{} results in process, {} over the wire",
                    pi.len(),
                    wi.len()
                ));
            }
            for (n, (a, b)) in pi.iter().zip(wi).enumerate() {
                if let Some(d) = items_differ(a, b) {
                    return Some(format!("result {}: {d}", n + 1));
                }
            }
            if pc.is_some() && pc != wc {
                return Some(format!("completes {pc:?} in process, {wc:?} over the wire"));
            }
            if pa.is_some() && pa != wa {
                return Some(format!("{pa:?} attempts in process, {wa:?} over the wire"));
            }
            None
        }
        (Outcome::Failed { value: a, .. }, Outcome::Failed { value: b, .. }) if a == b => None,
        (p, w) if p == w => None,
        (p, w) => Some(halves(&shown(p), &shown(w))),
    }
}

/// The keys of a manifest's lines whose value moves with the format, the log or the clock.
#[cfg(feature = "scripts")]
const MOVING: [&str; 16] = [
    "catalog_version",
    "checkpoint",
    "checksum",
    "damage_list_page",
    "end",
    "end_time",
    "file_id",
    "file_pages",
    "format",
    "lives_page",
    "log_block",
    "page_formats",
    "parent",
    "quarantine_page",
    "snapshot",
    "start",
];

/// Returns `text` with the name of each value that moves in its place, and the values by name: a
/// line of [`MOVING`] or a part of a manifest, and a number of six digits or more, such as a
/// log position or the id of a transaction.
#[cfg(feature = "scripts")]
fn moving(text: &str) -> (String, BTreeMap<String, Vec<String>>) {
    let mut held = BTreeMap::<String, Vec<String>>::new();
    let mut hide = |name: &str, value: &str| {
        (held.entry(name.to_owned()).or_default()).push(value.to_owned());
        name.to_owned()
    };
    let mut line = |line: &str| match line.split_once(' ') {
        Some((key, value)) if MOVING.contains(&key) => hide(key, value),
        Some(("part", value)) => hide("part", value),
        _ => (line.split_inclusive(|c: char| !c.is_alphanumeric()))
            .map(|piece| {
                let word = piece.trim_end_matches(|c: char| !c.is_alphanumeric());
                if word.len() < 6 || word.contains(|c: char| !c.is_ascii_digit()) {
                    return piece.to_owned();
                }
                hide("number", word) + &piece[word.len()..]
            })
            .collect(),
    };
    let lines: Vec<String> = text.split("\\n").map(&mut line).collect();
    (lines.join("\\n"), held)
}

/// Returns the message that `p` in process is `w` over the wire, each value that moves by its
/// name, and the names both hold with other values.
#[cfg(feature = "scripts")]
fn halves(p: &str, w: &str) -> String {
    let ((p, held), (w, other)) = (moving(p), moving(w));
    let differs = |name: &&String| other.get(*name).is_some_and(|o| *o != held[*name]);
    let names: Vec<&str> = held.keys().filter(differs).map(String::as_str).collect();
    let names = match names[..] {
        [] => String::new(),
        _ => format!(", which differ in {}", names.join(", ")),
    };
    format!("{p} in process, {w} over the wire{names}")
}

#[cfg(feature = "scripts")]
fn items_differ(p: &Item, w: &Item) -> Option<String> {
    if p.result_type != w.result_type {
        return Some(format!(
            "ResultType {} in process, {} over the wire",
            hex_opt(p.result_type.as_deref()),
            hex_opt(w.result_type.as_deref())
        ));
    }
    let (mut a, mut b) = (p.rows.clone(), w.rows.clone());
    if p.ordered != Some(true) {
        for rows in [&mut a, &mut b] {
            rows.sort_by_cached_key(|r| (moving(&String::from_utf8_lossy(r)).0, r.clone()));
        }
    }
    (a != b).then(|| {
        let each = |rows: &[Vec<u8>]| {
            let shown = rows.iter().map(|r| String::from_utf8_lossy(r));
            shown.collect::<Vec<_>>().join(", ")
        };
        format!(
            "rows {}",
            halves(&format!("[{}]", each(&a)), &format!("[{}]", each(&b)))
        )
    })
}

#[cfg(feature = "scripts")]
fn shown(o: &Outcome) -> String {
    match o {
        Outcome::Failed { shown, .. } => format!("refused {shown}"),
        Outcome::Unbound(r) => format!("refused before Ready with {r}"),
        Outcome::Bound => "bound".into(),
        Outcome::Opened => "a transaction opened".into(),
        Outcome::Done { items, .. } => format!("{} results", items.len()),
        Outcome::Unsent => "refused by the client before it is sent".into(),
        Outcome::Unrun(why) => format!("not run: {why}"),
    }
}

#[cfg(feature = "scripts")]
pub(crate) use adtb_testkit::hex;

#[cfg(feature = "scripts")]
fn hex_opt(bytes: Option<&[u8]>) -> String {
    bytes.map_or_else(|| "none".into(), hex)
}
