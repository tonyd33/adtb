//! Faults a script plants on the device and the engine, restores of a dump or backup, and probes
//! of the marks, the damage records and the device's files.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use adtb::runtime::{AlignedBuf, Done, Io, IoError, Op, OpKind, OpenFor, Runtime, Threads};
use adtb::testing::{
    Damage, Gate, LogFinding, LogProblem, Object, Pid, Plant, Quarantine, Testing,
};
use adtb::{
    ArchiveTarget, Database, Log, OpenOptions, Position, RestorePoint, Value, proof_in, prove_in,
    restore_report_in,
};
use adtb_lang::evolve::Source;
use adtb_lang::textual::{Form, print};
use adtb_lang::types::Base;
use adtb_sim::{Action, Match, OpLog, Plan, Planned, SimRuntime};

use super::checked;
use super::fail::{Fail, Failing};
use super::pages::{self, Names};
use super::raw;
use super::role::{Sent, Typed};
use super::session::{Differs, refused, settled};
use super::{CtorName, Head, Step};

/// The bytes of a page of every file the engine creates.
const PAGE_SIZE: usize = 8192;

/// The byte of a page a flip inverts, inside its body.
const FLIPPED: usize = 300;

/// A page named by the structure that holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Page {
    /// The first data page of the heap of a constructor, by relation and constructor name, as
    /// each variant of two names.
    Heap(String, String),
    /// The root of the directory of the heap of a constructor.
    Directory(String, String),
    /// The first page of the store of the large values of the heap of a constructor.
    Large(String, String),
    /// The first data page of the history heap of a constructor.
    History(String, String),
    /// The first page of the store of the large values of the history heap of a constructor.
    HistoryLarge(String, String),
    /// The root of the history key index of a relation.
    HistoryIndex { relation: String },
    /// The root of an index, by its clause as the schema writes it.
    Index { relation: String, clause: String },
    /// The root page of the catalog.
    Catalog,
    /// The root page of the commit log.
    CommitLog,
    /// The first page of the commit log's directory.
    CommitLogDirectory,
    /// The first data page of the heap of the catalog's own rows.
    CatalogRows,
    /// The status page of the commit log holding the newest transaction ids.
    Status,
}

impl Page {
    pub(super) fn parse(text: &str) -> Option<Page> {
        Some(match text.split_once(' ').unwrap_or((text, "")) {
            ("heap", rest) => heap_words(rest, Page::Heap)?,
            ("directory", rest) => heap_words(rest, Page::Directory)?,
            ("large", rest) => heap_words(rest, Page::Large)?,
            ("history", rest) => match rest.split_once(' ')? {
                ("index", relation) if !relation.contains(' ') => Page::HistoryIndex {
                    relation: relation.to_owned(),
                },
                ("large", rest) => heap_words(rest, Page::HistoryLarge)?,
                _ => heap_words(rest, Page::History)?,
            },
            ("index", rest) => {
                let (relation, clause) = rest.split_once(' ')?;
                Page::Index {
                    relation: relation.to_owned(),
                    clause: clause.to_owned(),
                }
            }
            ("catalog", "") => Page::Catalog,
            ("catalog", "rows") => Page::CatalogRows,
            ("commit", "log") => Page::CommitLog,
            ("commit", "log directory") => Page::CommitLogDirectory,
            ("status", "") => Page::Status,
            _ => return None,
        })
    }

    pub(super) fn pid(&self, t: Testing<'_, SimRuntime>) -> Result<Pid, String> {
        self.found(t)
            .map_err(|e| format!("the page `{self}` names is not found: {e}"))
    }

    fn found(&self, t: Testing<'_, SimRuntime>) -> Result<Pid, String> {
        let (object, root) = match self {
            Page::Heap(relation, ctor) => {
                (t.heap(relation, ctor).ok_or("no such constructor")?, false)
            }
            Page::Directory(relation, ctor) => {
                (t.heap(relation, ctor).ok_or("no such constructor")?, true)
            }
            Page::Large(relation, ctor) => {
                (t.large(relation, ctor).ok_or("no such constructor")?, false)
            }
            Page::History(relation, ctor) => {
                (t.history(relation, ctor).ok_or("no history heap")?, false)
            }
            Page::HistoryLarge(relation, ctor) => (
                t.history_large(relation, ctor).ok_or("no history heap")?,
                false,
            ),
            Page::HistoryIndex { relation } => (
                t.history_index(relation).ok_or("no history key index")?,
                true,
            ),
            Page::Index { relation, clause } => {
                (t.index(relation, clause).ok_or("no such index")?, true)
            }
            Page::Catalog => (Object::Catalog, true),
            Page::CommitLog => return Ok(t.transactions().commit_log().root()),
            Page::CommitLogDirectory => {
                let first = t
                    .transactions()
                    .commit_log()
                    .directory_pages()
                    .first()
                    .copied();
                return first.ok_or_else(|| "the commit log has no directory page".into());
            }
            Page::CatalogRows => (Object::CatalogRows, false),
            Page::Status => {
                let log = t.transactions().commit_log();
                let last = log.status_pages().values().next_back().copied();
                return last.ok_or_else(|| "the commit log has no status page".into());
            }
        };
        let found = if root {
            t.root(object).map(Some)
        } else {
            t.pages(object).map(|p| p.first().copied())
        };
        found
            .map_err(|e| format!("{e:?}"))?
            .ok_or_else(|| "it holds no page".into())
    }
}

/// Returns `named` of the relation and constructor `rest` names, two words.
pub(super) fn heap_words<T>(rest: &str, named: impl FnOnce(String, String) -> T) -> Option<T> {
    let (relation, ctor) = rest.split_once(' ')?;
    (!ctor.contains(' ')).then(|| named(relation.to_owned(), ctor.to_owned()))
}

impl fmt::Display for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Page::Heap(relation, ctor) => write!(f, "heap {relation} {ctor}"),
            Page::Directory(relation, ctor) => write!(f, "directory {relation} {ctor}"),
            Page::Large(relation, ctor) => write!(f, "large {relation} {ctor}"),
            Page::History(relation, ctor) => write!(f, "history {relation} {ctor}"),
            Page::HistoryLarge(relation, ctor) => write!(f, "history large {relation} {ctor}"),
            Page::HistoryIndex { relation } => write!(f, "history index {relation}"),
            Page::Index { relation, clause } => write!(f, "index {relation} {clause}"),
            Page::Catalog => f.write_str("catalog"),
            Page::CommitLog => f.write_str("commit log"),
            Page::CommitLogDirectory => f.write_str("commit log directory"),
            Page::CatalogRows => f.write_str("catalog rows"),
            Page::Status => f.write_str("status"),
        }
    }
}

/// What a fault does to its page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fault {
    /// Refuse every later read of the page as failing its checksum, recording the damage.
    Damage,
    /// Refuse every later read of the page as the device failing to read it, recording the
    /// damage.
    Unreadable,
    /// Invert a byte of the page's body on the device once the process closes the file.
    Flip,
    /// Lose every later write of the process that covers the page.
    Lose,
    /// Tear the next write that covers the page.
    Tear,
    /// Free the page in the allocation bitmap, whatever still names it.
    Free,
    /// Refuse the page as `Damage` does once the next open begins applying its migrations.
    Armed,
}

/// What an edit does to the pages of the file, given its page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Edit {
    /// Edit the page as the step's body states, keeping its checksum valid.
    Scribble,
    /// Allocate a page of the page's kind and owner that no structure names.
    Leak,
}

/// An object a mark names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Marked {
    Database,
    Heap(String, String),
    Index { relation: String, clause: String },
}

/// Where a process crashes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CrashAt {
    /// At the first op of the kind on the path, before it completes.
    Op(OpKind, String),
    /// At the device op after the next N, before it completes.
    After(u64),
}

/// A change a script makes to the device's files with no database open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FileEdit {
    /// The byte at the offset of the file at the path, or of the one whose path starts with it,
    /// inverted, its middle one with none.
    Spoil(String, Option<usize>),
    /// Every file whose path starts with the prefix removed.
    Remove(String),
    /// The directory created.
    Dir(String),
}

/// Returns the head of the spoil `rest` states: a path, then `at N` for the byte at offset N.
pub(super) fn spoil(rest: &str) -> Option<Head> {
    let (path, at) = match rest.split_once(" at ") {
        Some((path, at)) => (path, Some(at.trim().parse().ok()?)),
        None => (rest, None),
    };
    file_edit(path, |path| FileEdit::Spoil(path, at))
}

/// Returns the head of an edit of the one path `rest` names.
pub(super) fn file_edit(rest: &str, edit: impl FnOnce(String) -> FileEdit) -> Option<Head> {
    let path = rest.trim();
    (!path.is_empty() && !path.contains(' ')).then(|| Head::Files(edit(path.to_owned())))
}

/// Make `edit` on the device.
pub(super) fn edit_files(rt: &SimRuntime, step: &Step, edit: &FileEdit) -> Result<(), Differs> {
    let mut io = rt.io();
    let mut done = |op| complete(rt, &mut io, op).map_err(|e| Differs::at(step, e));
    match edit {
        FileEdit::Spoil(path, at) => {
            let paths = files(rt, path);
            let path = match &paths[..] {
                [one] => one,
                [whole, ..] if whole == path => whole,
                _ => return Err(Differs::at(step, "no one file starts with the prefix")),
            };
            let len = rt.files()[path].len();
            let open = Op::Open {
                path: path.clone(),
                how: OpenFor::Writing,
            };
            let Done::Opened { file, .. } = done(open)?.0 else {
                return Err(Differs::at(step, "the open answers no file"));
            };
            let read = Op::Read {
                file,
                offset: 0,
                buf: AlignedBuf::zeroed(len),
            };
            let mut bytes = done(read)?.1.map(|b| b.to_vec()).unwrap_or_default();
            let Some(byte) = bytes.get_mut(at.unwrap_or(len / 2)) else {
                return Err(Differs::at(step, "the read returns too few bytes"));
            };
            *byte ^= 0xff;
            let buf = AlignedBuf::from_slice(&bytes);
            done(Op::Write {
                file,
                offset: 0,
                buf,
            })?;
            done(Op::Sync { file })?;
            done(Op::Close { file })?;
        }
        FileEdit::Dir(dir) => {
            done(Op::CreateDir { dir: dir.clone() })?;
        }
        FileEdit::Remove(prefix) => {
            let paths = files(rt, prefix);
            if paths.is_empty() {
                return Err(Differs::at(step, "no file starts with the prefix"));
            }
            for path in paths {
                done(Op::Remove { path })?;
            }
        }
    }
    Ok(())
}

/// What a probe prints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Probed {
    Marks,
    Damage,
    /// The rows of the run of `verify` that holds the database.
    Holding,
    /// The directory positions and pages of the heap of a constructor, with each page's slots
    /// unless `pages` only.
    Heap {
        relation: String,
        ctor: String,
        pages: bool,
    },
    /// The number of chunks the large-value store of the heap of a constructor holds, by relation
    /// and constructor name.
    Large(String, String),
    /// The device's files whose path begins with the text.
    Files(String),
    /// The structures the catalog names for the relations of the engine's modules when true, else
    /// of the others.
    Catalog(bool),
    /// The names of the text of the logged migration of this number.
    Names(u64),
    /// The abort records this open did not write.
    Aborts,
    /// What the transactions of the open database hold.
    Transactions,
    /// The counters the database's metrics report for the constructors of the relation, by its
    /// qualified name.
    Metrics(String),
}

/// A restore of the dump or backup at `source` to the new file `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Restore {
    source: String,
    to: String,
    /// The point, `None` for the latest: `version N` or a position.
    at: Option<String>,
    /// The error the restore is refused with, in textual syntax.
    want: Option<String>,
}

impl Restore {
    /// Returns whether the restore states a refusal.
    pub(super) fn refused(&self) -> bool {
        self.want.is_some()
    }

    /// Returns the refusal the restore states, to place positions and instants in.
    pub(super) fn want_mut(&mut self) -> Option<&mut String> {
        self.want.as_mut()
    }

    /// Returns the point the restore states, to place positions in.
    pub(super) fn at_mut(&mut self) -> Option<&mut String> {
        self.at.as_mut()
    }
}

pub(super) fn mark(rest: &str) -> Option<Head> {
    Some(Head::Mark(marked(rest)?))
}

pub(super) fn restamp(rest: &str) -> Option<Head> {
    let (version, hex) = rest.strip_prefix("migration ")?.split_once(' ')?;
    let version = version.parse().ok()?;
    let hash = match hex {
        "none" => None,
        _ if hex.len() == 64 => {
            let mut hash = [0; 32];
            for (b, pair) in hash.iter_mut().zip(hex.as_bytes().chunks(2)) {
                *b = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
            }
            Some(hash)
        }
        _ => return None,
    };
    Some(Head::Plant(Plant::Restamp { version, hash }))
}

pub(super) fn fault(fault: Fault, rest: &str) -> Option<Head> {
    Some(Head::Fault {
        fault,
        page: Page::parse(rest)?,
    })
}

pub(super) fn arm(rest: &str) -> Option<Head> {
    fault(Fault::Armed, rest.strip_prefix("damage ")?)
}

pub(super) fn edit(edit: Edit, rest: &str) -> Option<Head> {
    Some(Head::Edit {
        edit,
        page: Page::parse(rest)?,
    })
}

pub(super) fn restore(rest: &str) -> Option<Head> {
    Some(Head::Restore(restored(rest)?))
}

pub(super) fn probe(rest: &str) -> Option<Head> {
    Some(Head::Probe(
        match rest.split_once(' ').unwrap_or((rest, "")) {
            ("marks", "") => Probed::Marks,
            ("damage", "") => Probed::Damage,
            ("holding", "verify") => Probed::Holding,
            ("heap", rest) => {
                let (rest, pages) = match rest.strip_suffix(" pages") {
                    Some(rest) => (rest, true),
                    None => (rest, false),
                };
                heap_words(rest, |relation, ctor| Probed::Heap {
                    relation,
                    ctor,
                    pages,
                })?
            }
            ("large", rest) => heap_words(rest, Probed::Large)?,
            ("files", prefix) => Probed::Files(prefix.to_owned()),
            ("catalog", "") => Probed::Catalog(false),
            ("catalog", "engine") => Probed::Catalog(true),
            ("names", n) => Probed::Names(n.parse().ok()?),
            ("aborts", "") => Probed::Aborts,
            ("transactions", "") => Probed::Transactions,
            ("metrics", relation) if !relation.is_empty() && !relation.contains(' ') => {
                Probed::Metrics(relation.to_owned())
            }
            ("plan", "") => return Some(Head::ProbePlan),
            ("wire", "") => return Some(Head::ProbeWire),
            ("arrow", "") => return Some(Head::ProbeArrow),
            ("checks", name) if !name.is_empty() => {
                return Some(Head::ProbeChecks(name.to_owned()));
            }
            ("locks", name) if !name.is_empty() && !name.contains(' ') => {
                return Some(Head::ProbeLocks(name.to_owned()));
            }
            (word @ ("type" | "kernel" | "normal"), rest) => {
                return checked::probed(word, rest).map(Head::ProbeChecked);
            }
            _ => return None,
        },
    ))
}

fn marked(rest: &str) -> Option<Marked> {
    Some(match Page::parse(rest) {
        _ if rest == "database" => Marked::Database,
        Some(Page::Heap(relation, ctor)) => Marked::Heap(relation, ctor),
        Some(Page::Index { relation, clause }) => Marked::Index { relation, clause },
        _ => return None,
    })
}

pub(super) fn crash_at(rest: &str) -> Option<CrashAt> {
    if let Some(n) = rest.strip_prefix("after ") {
        return Some(CrashAt::After(n.parse().ok()?));
    }
    let (kind, path) = rest.strip_prefix("at ")?.split_once(' ')?;
    let kind = op_kind(kind)?;
    (!path.contains(' ')).then(|| CrashAt::Op(kind, path.to_owned()))
}

/// Returns the kind of device op `word` names, `read` aside.
pub(super) fn op_kind(word: &str) -> Option<OpKind> {
    Some(match word {
        "open" => OpKind::Open,
        "create_new" => OpKind::CreateNew,
        "write" => OpKind::Write,
        "allocate" => OpKind::Allocate,
        "sync" => OpKind::Sync,
        "sync_dir" => OpKind::SyncDir,
        "remove" => OpKind::Remove,
        "remove_dir" => OpKind::RemoveDir,
        "rename" => OpKind::Rename,
        "create_dir" => OpKind::CreateDir,
        _ => return None,
    })
}

/// Returns `rest` before ` error VALUE` or ` fatal VALUE`, and the refusal it states.
fn refusal(rest: &str) -> (&str, Option<String>) {
    match rest.split_once(" error ") {
        Some((rest, v)) => (rest, Some(format!("Rejected {{ reason: {v} }}"))),
        None => match rest.split_once(" fatal ") {
            Some((rest, v)) => (rest, Some(format!("Fatal {{ reason: {v} }}"))),
            None => (rest, None),
        },
    }
}

pub(super) fn prove(rest: &str) -> Option<Head> {
    let (source, want) = refusal(rest);
    (!source.is_empty() && !source.contains(' ')).then(|| Head::Prove {
        source: source.to_owned(),
        want,
    })
}

fn restored(rest: &str) -> Option<Restore> {
    let (rest, want) = refusal(rest);
    let (rest, at) = match rest.split_once(" at ") {
        Some((rest, at)) => (rest, Some(at.to_owned())),
        None => (rest, None),
    };
    let (source, to) = rest.split_once(" to ")?;
    let word = |w: &str| !w.is_empty() && !w.contains(' ');
    (word(source) && word(to)).then(|| Restore {
        source: source.to_owned(),
        to: to.to_owned(),
        at,
        want,
    })
}

/// Returns the restore point `at` states: `version N`, or a position in textual syntax.
fn point(at: Option<&str>) -> Option<RestorePoint> {
    let Some(at) = at else {
        return Some(RestorePoint::Latest);
    };
    if let Some(v) = at.strip_prefix("version ") {
        return Some(RestorePoint::Version(v.parse().ok()?));
    }
    let fields = at.strip_prefix("Position { epoch: ")?.strip_suffix(" }")?;
    let (epoch, rest) = fields.split_once(", lsn: ")?;
    let (lsn, history) = rest.split_once(", history: ")?;
    Some(RestorePoint::Position(Position {
        epoch: epoch.parse().ok()?,
        lsn: lsn.parse().ok()?,
        history: history.parse().ok()?,
    }))
}

/// A `flip` step of this process.
struct Flip {
    step: Step,
    pid: Pid,
}

/// A `lose` or `tear` step of this process.
struct Acting {
    step: Step,
    /// The writes it acts on.
    log: OpLog,
    action: Planned,
}

/// The faults a script planted and what they still owe.
pub(super) struct State {
    /// The file each open opens, the last a restore wrote, with the names of its pages.
    opened: Opened,
    flips: Vec<Flip>,
    /// Each `flip` step done, with the reads of its page since.
    reading: Vec<(Step, OpLog)>,
    /// Each `damage` and `unreadable` step of this process, with its page.
    planted: Vec<(Step, Pid)>,
    /// The page of each `arm damage` step, for the next open.
    armed: Vec<Pid>,
    acting: Vec<Acting>,
    /// The `crash` step whose crash this process owes.
    crashing: Option<Step>,
    failing: Failing,
}

/// The file each open opens and what the script names its pages.
struct Opened {
    file: String,
    /// The names of the pages of `file` and the transaction ids the faults named, to print
    /// damage records and findings by.
    names: Names,
}

impl Opened {
    fn new(file: &str) -> Opened {
        Opened {
            file: file.to_owned(),
            names: Names::default(),
        }
    }
}

impl State {
    pub(super) fn new(file: &str) -> State {
        State {
            opened: Opened::new(file),
            flips: Vec::new(),
            reading: Vec::new(),
            planted: Vec::new(),
            armed: Vec::new(),
            acting: Vec::new(),
            crashing: None,
            failing: Failing::default(),
        }
    }

    /// Plan the failures not yet healed on `rt`, the runtime of a process starting.
    pub(super) fn start(&self, rt: &SimRuntime) {
        self.failing.start(rt);
    }

    /// Fail the ops `fail` names from now on, `db` the database open, if any.
    pub(super) fn fail(
        &mut self,
        rt: &SimRuntime,
        db: Option<&Database<SimRuntime>>,
        step: &Step,
        fail: &Fail,
    ) -> Result<(), Differs> {
        let (ops, error) = match fail {
            Fail::Ops { kind, path, full } => {
                let error = if *full {
                    IoError::Full
                } else {
                    IoError::Failed
                };
                let ops = match path.split_once('*') {
                    Some((head, tail)) => Match::kind(*kind).prefixed(head).suffixed(tail),
                    None => Match::kind(*kind).path(path),
                };
                (ops, error)
            }
            Fail::Page(page) => {
                let db = db.ok_or_else(|| Differs::at(step, "no database is open"))?;
                let t = db.testing();
                let pid = page.pid(t).map_err(|e| Differs::at(step, e))?;
                (self.opened.names.name_page(pid, page.to_string()))
                    .map_err(|e| Differs::at(step, e))?;
                let offset = pid.get() * PAGE_SIZE as u64;
                let reads = Match::kind(OpKind::Read).path(&self.opened.file);
                (reads.covers(offset), IoError::Failed)
            }
        };
        self.failing.plant(rt, step, ops, error);
        Ok(())
    }

    /// Fail no op from now on. Returns a difference for each failure no op met, or for a `lose`,
    /// `tear` or crash this process plants, which a heal would drop.
    pub(super) fn heal(&mut self, rt: &SimRuntime, step: &Step) -> Vec<Differs> {
        if !self.acting.is_empty() || self.crashing.is_some() {
            let planted = "a heal drops the `lose`, `tear` or `crash` this process plants";
            return vec![Differs::at(step, planted)];
        }
        rt.plan(Plan::new());
        self.failing.heal()
    }

    /// Make the file of the `schema` step at `line` the one every later open opens, none of its
    /// pages or ids named yet.
    pub(super) fn schema_file(&mut self, line: usize) {
        self.opened = Opened::new(&format!("schema-{line}.adt"));
    }

    /// Returns the file each open opens.
    pub(super) fn file(&self) -> &str {
        &self.opened.file
    }

    /// Returns `text` with each page a fault named written by number, as [`Names::numbered`]
    /// writes it.
    pub(super) fn numbered(&self, text: &str) -> String {
        self.opened.names.numbered(text)
    }

    /// Returns the `crash` step whose crash the process that ended owed, and owes it no more.
    pub(super) fn take_crash(&mut self) -> Option<Step> {
        self.crashing.take()
    }

    /// Run a mark, restamp, fault, edit, crash or probe step.
    pub(super) fn step(
        &mut self,
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
        step: &Step,
    ) -> Result<(), Differs> {
        let t = db.testing();
        let failed = |what: &str, e: &dyn fmt::Debug| Differs::at(step, format!("{what}: {e:?}"));
        match &step.head {
            Head::Mark(marked) => {
                let mark = mark_of(t, marked).map_err(|e| Differs::at(step, e))?;
                t.plant(Plant::Mark(mark))
                    .map(drop)
                    .map_err(|e| failed("the mark is not set", &e))
            }
            Head::Plant(plant) => t
                .plant(plant.clone())
                .map(drop)
                .map_err(|e| failed("the plant is not set", &e)),
            Head::Raw(heap) => {
                let heap = match heap {
                    None => Object::CatalogRows,
                    Some(CtorName { relation, ctor }) => t
                        .heap(relation, ctor)
                        .ok_or_else(|| Differs::at(step, "no such constructor"))?,
                };
                let rows = raw::rows(&step.body).map_err(|e| Differs::at(step, e))?;
                t.plant(Plant::Insert { heap, rows })
                    .map(drop)
                    .map_err(|e| failed("the rows are not written", &e))
            }
            Head::Fault { fault, page } => {
                let pid = page.pid(t).map_err(|e| Differs::at(step, e))?;
                (self.opened.names.name_page(pid, page.to_string()))
                    .map_err(|e| Differs::at(step, e))?;
                self.fault(rt, t, step, *fault, pid)
                    .map_err(|e| failed("the fault is not planted", &e))
            }
            Head::Name(page) => {
                let pid = page.pid(t).map_err(|e| Differs::at(step, e))?;
                (self.opened.names.name_page(pid, page.to_string()))
                    .map_err(|e| Differs::at(step, e))
            }
            Head::Edit { edit, page } => {
                let pid = page.pid(t).map_err(|e| Differs::at(step, e))?;
                (self.opened.names.name_page(pid, page.to_string()))
                    .map_err(|e| Differs::at(step, e))?;
                match edit {
                    Edit::Scribble => {
                        pages::scribble(t, page, pid, &step.body, &mut self.opened.names)
                            .map_err(|e| Differs::at(step, e))?;
                    }
                    Edit::Leak => {
                        let leaked = t
                            .leak(pid)
                            .map_err(|e| failed("no page is allocated", &e))?;
                        (self.opened.names)
                            .name_page(leaked, format!("a page leaked beside {page}"))
                            .map_err(|e| Differs::at(step, e))?;
                    }
                }
                Ok(())
            }
            Head::Crash(at) => {
                if self.crashing.is_some() {
                    return Err(Differs::at(step, "a crash is planted already"));
                }
                crash(rt, at);
                self.crashing = Some(step.clone());
                Ok(())
            }
            Head::Probe(probed) => {
                let got = self.probe(rt, db, probed);
                probe_rows(step, got.map_err(|e| Differs::at(step, e))?)
            }
            _ => unreachable!(
                "state runs only marks, plants, raw rows, faults, edits, crashes and probes"
            ),
        }
    }

    fn fault(
        &mut self,
        rt: &SimRuntime,
        t: Testing<'_, SimRuntime>,
        step: &Step,
        fault: Fault,
        pid: Pid,
    ) -> Result<(), adtb::testing::Failed> {
        let offset = pid.get() * PAGE_SIZE as u64;
        let writes = || {
            Match::kind(OpKind::Write)
                .path(&self.opened.file)
                .covers(offset)
        };
        match fault {
            Fault::Damage | Fault::Unreadable => {
                let damage = match fault {
                    Fault::Damage => Damage::Checksum,
                    _ => Damage::Unreadable,
                };
                t.plant(Plant::Refuse { page: pid, damage })?;
                self.planted.push((step.clone(), pid));
            }
            Fault::Flip => self.flips.push(Flip {
                step: step.clone(),
                pid,
            }),
            Fault::Lose => {
                let log = rt.logged(writes());
                self.acting.push(Acting {
                    step: step.clone(),
                    log,
                    action: Planned::Lose,
                });
                rt.extend(Plan::new().rule(writes(), Action::Lose));
            }
            Fault::Tear => {
                let log = rt.logged(writes());
                self.acting.push(Acting {
                    step: step.clone(),
                    log,
                    action: Planned::Tear,
                });
                let torn = Action::Tear(vec![true], Box::new(|| {}));
                rt.extend(Plan::new().first(writes(), torn));
            }
            Fault::Free => drop(t.plant(Plant::Free(pid))?),
            Fault::Armed => self.armed.push(pid),
        }
        Ok(())
    }

    /// Returns the page of each `arm damage` step, for the open starting, and arms none after.
    pub(super) fn take_armed(&mut self) -> Vec<Pid> {
        std::mem::take(&mut self.armed)
    }

    /// Returns a difference for each `lose` or `tear` of this process that met no write.
    pub(super) fn unmet(&mut self) -> Vec<Differs> {
        let met = |a: &Acting| {
            let entries = a.log.entries();
            entries.iter().any(|e| e.planned() == Some(a.action))
        };
        std::mem::take(&mut self.acting)
            .into_iter()
            .filter(|a| !met(a))
            .map(|Acting { step, .. }| Differs::at(&step, "the fault meets no write"))
            .collect()
    }

    /// Returns a difference for each `damage` of this process no read has met, the database still
    /// open.
    pub(super) fn unmet_damage(&mut self, t: Testing<'_, SimRuntime>) -> Vec<Differs> {
        std::mem::take(&mut self.planted)
            .into_iter()
            .filter(|(_, pid)| !t.probe().refusal_met(*pid))
            .map(|(step, _)| Differs::at(&step, "no read meets the fault"))
            .collect()
    }

    /// Returns a difference for each `damage` and `flip` of the process that crashed, none
    /// judged or done.
    pub(super) fn crashed(&mut self) -> Vec<Differs> {
        let damages = std::mem::take(&mut self.planted)
            .into_iter()
            .map(|(s, _)| s);
        let flips = std::mem::take(&mut self.flips)
            .into_iter()
            .map(|Flip { step: s, .. }| s);
        damages
            .chain(flips)
            .map(|step| Differs::at(&step, "the process crashes with the fault pending"))
            .collect()
    }

    /// Returns a difference for each `flip` no read of the file has met since it was done, and for
    /// each failure not healed that no op met.
    pub(super) fn unread(&mut self) -> Vec<Differs> {
        let mut out = self.failing.heal();
        let reads = std::mem::take(&mut self.reading)
            .into_iter()
            .chain(
                std::mem::take(&mut self.flips)
                    .into_iter()
                    .map(|Flip { step: s, .. }| (s, OpLog::default())),
            )
            .filter(|(_, log)| log.entries().is_empty())
            .map(|(step, _)| Differs::at(&step, "no read meets the fault"));
        out.extend(reads);
        out
    }

    fn probe(
        &self,
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
        probed: &Probed,
    ) -> Result<Vec<String>, String> {
        let t = db.testing();
        Ok(match probed {
            Probed::Marks => {
                let mut names: Vec<String> = t
                    .probe()
                    .marks()
                    .into_iter()
                    .map(|m| t.mark_name(m))
                    .collect();
                names.sort();
                names
            }
            Probed::Damage => {
                let records = t.probe().records();
                let page = |(pid, damage): (&Pid, &Damage)| {
                    format!("{}: {}", self.role(*pid), kind(damage))
                };
                let mut out: Vec<String> = records.pages().iter().map(page).collect();
                out.sort();
                out.extend(
                    records
                        .log()
                        .iter()
                        .map(|f| format!("log: {}", self.problem(f))),
                );
                out.extend(records.full().then(|| "the damage list is full".to_owned()));
                out
            }
            Probed::Files(prefix) => files(rt, prefix),
            Probed::Holding => pages::held(t, &self.opened.names.seen(db))?,
            Probed::Catalog(engine) => t
                .catalog(*engine)
                .unwrap_or_else(|e| vec![format!("the catalog is not read: {e:?}")]),
            Probed::Heap {
                relation,
                ctor,
                pages,
            } => pages::laid(t, relation, ctor, *pages),
            Probed::Large(relation, ctor) => vec![t.chunks(relation, ctor)],
            Probed::Names(n) => logged_names(&t.source(), *n),
            Probed::Transactions => transactions(t),
            Probed::Metrics(relation) => metrics(db, relation)?,
            Probed::Aborts => vec![format!(
                "{} unwritten",
                t.transactions().unrecorded_aborts()
            )],
        })
    }

    /// Returns `sent` with the text of each row written as `probe holding verify` writes it.
    pub(super) fn renamed(&self, db: &Database<SimRuntime>, sent: Sent) -> Result<Sent, String> {
        let Sent::Done(results) = sent else {
            return Ok(sent);
        };
        let seen = self.opened.names.seen(db);
        let mut out = Vec::new();
        for Typed {
            ty,
            form,
            ordered,
            rows,
        } in results
        {
            let rows = rows.into_iter().map(|v| seen.value(v, &ty, &form));
            let rows = rows.collect::<Result<_, _>>()?;
            out.push(Typed {
                ty,
                form,
                ordered,
                rows,
            });
        }
        Ok(Sent::Done(out))
    }

    /// Returns the role a fault named `pid` by.
    fn role(&self, pid: Pid) -> String {
        self.opened.names.role(pid)
    }

    /// Returns the problem of `finding`, a page it names by its role.
    fn problem(&self, finding: &LogFinding) -> String {
        match finding.problem {
            LogProblem::Unlogged { pid, .. } => format!("Unlogged {}", self.role(pid)),
            problem => format!("{problem:?}"),
        }
    }

    /// Drop the plan, then invert a byte of the body of each page a `flip` named, on the device.
    /// Returns why one could not be flipped.
    ///
    /// Preconditions: the database is closed, and `unmet` has judged this process's faults.
    pub(super) fn flip(&mut self, rt: &SimRuntime) -> Result<(), String> {
        rt.plan(Plan::new());
        rt.disarm();
        let flips = std::mem::take(&mut self.flips);
        if flips.is_empty() {
            return Ok(());
        }
        let mut io = rt.io();
        let mut done = |op| complete(rt, &mut io, op);
        let Done::Opened { file, .. } = done(Op::Open {
            path: self.opened.file.clone(),
            how: OpenFor::Writing,
        })?
        .0
        else {
            return Err("the open answers no file".into());
        };
        for Flip { step, pid } in flips {
            let offset = pid.get() * PAGE_SIZE as u64;
            let reads = Match::kind(OpKind::Read)
                .path(&self.opened.file)
                .covers(offset);
            let read = Op::Read {
                file,
                offset,
                buf: AlignedBuf::zeroed(PAGE_SIZE),
            };
            let (_, buf) = done(read)?;
            let mut bytes = buf.ok_or("a read returns its buffer")?.to_vec();
            bytes[FLIPPED] ^= 0xff;
            let buf = AlignedBuf::from_slice(&bytes);
            done(Op::Write { file, offset, buf })?;
            self.reading.push((step, rt.logged(reads)));
        }
        done(Op::Sync { file })?;
        done(Op::Close { file })?;
        Ok(())
    }

    /// Restore as `restore` states, the file of later opens the restored one when it succeeds.
    pub(super) fn restore(
        &mut self,
        rt: &SimRuntime,
        options: &OpenOptions,
        step: &Step,
        restore: &Restore,
    ) -> Result<(), Differs> {
        let point = point(restore.at.as_deref())
            .ok_or_else(|| Differs::at(step, "the restore point is no version or position"))?;
        let options = OpenOptions {
            create: None,
            ..options.clone()
        };
        let got = ArchiveTarget::path(&restore.source).and_then(|source| {
            restore_report_in(rt.clone(), &source, None, &restore.to, point, &options)
        });
        let got = match got {
            Ok(r) => {
                self.opened = Opened::new(&restore.to);
                let dormant = |d: &adtb::Dormant| {
                    format!(
                        "dormant {{ id: {}, grantee: {:?}, privilege: {:?}, target: {:?} }}",
                        d.id,
                        d.grantee,
                        d.privilege.name(),
                        d.target
                    )
                };
                Ok(r.dormant.iter().map(dormant).collect())
            }
            Err(e) => Err(unsummed(&refused(&e))),
        };
        settled(step, restore.want.clone(), got, "the restore differs")
    }
}

/// Run a test restore of the backup at `source`, given no migrations, its refusal compared with
/// `want`, else its proof and the proof it records with the step's rows.
pub(super) fn test_restore(
    rt: &SimRuntime,
    options: &OpenOptions,
    step: &Step,
    source: &str,
    want: &Option<String>,
) -> Result<(), Differs> {
    let got = ArchiveTarget::path(source).and_then(|source| {
        let proved = prove_in(rt.clone(), &source, &Log::default(), options)?;
        Ok(vec![
            format!("{proved:?}"),
            format!("{:?}", proof_in(rt, &source)?),
        ])
    });
    settled(
        step,
        want.clone(),
        got.map_err(|e| refused(&e)),
        "the proof differs",
    )
}

/// Returns the variant of `damage`, without the log positions it names.
fn kind(damage: &Damage) -> String {
    match damage {
        Damage::Stale { .. } => "Stale".into(),
        Damage::LogUnproven { .. } => "LogUnproven".into(),
        Damage::Settled { .. } => "Settled".into(),
        Damage::Checksum | Damage::Unreadable | Damage::Unchecked | Damage::Shape(_) => {
            format!("{damage:?}")
        }
    }
}

/// Run a `probe files` step, no database open.
pub(super) fn probe_files(rt: &SimRuntime, step: &Step, prefix: &str) -> Result<(), Differs> {
    probe_rows(
        step,
        files(rt, prefix).iter().map(|p| unsummed(p)).collect(),
    )
}

/// Returns `text` with `SUM` for each checksum of 64 hex digits an archive's file name ends with.
fn unsummed(text: &str) -> String {
    let parts = text.split('-').map(|part| match part.split_at_checked(64) {
        Some((sum, rest)) if sum.bytes().all(|b| b.is_ascii_hexdigit()) => format!("SUM{rest}"),
        _ => part.to_owned(),
    });
    parts.collect::<Vec<_>>().join("-")
}

fn files(rt: &SimRuntime, prefix: &str) -> Vec<String> {
    rt.files()
        .into_keys()
        .filter(|p| p.starts_with(prefix))
        .collect()
}

fn probe_rows(step: &Step, got: Vec<String>) -> Result<(), Differs> {
    if got == step.rows {
        return Ok(());
    }
    Err(Differs::at(step, "the probe differs").rows(&step.rows, &got))
}

/// Returns the mark that names `marked` alone.
fn mark_of(t: Testing<'_, SimRuntime>, marked: &Marked) -> Result<Quarantine, String> {
    let object = match marked {
        Marked::Database => return Ok(Quarantine::Database),
        Marked::Heap(relation, ctor) => t.heap(relation, ctor),
        Marked::Index { relation, clause } => t.index(relation, clause),
    };
    let object = object.ok_or("no such object")?;
    t.own_mark(object).map_err(|e| format!("{e:?}"))
}

/// Plan the crash `at` states in this run.
fn crash(rt: &SimRuntime, at: &CrashAt) {
    let crasher = rt.clone();
    let action = Action::Run(Box::new(move || crasher.crash_after(Duration::ZERO)));
    match at {
        CrashAt::Op(kind, path) => {
            rt.extend(Plan::new().first(Match::kind(*kind).path(path), action));
        }
        CrashAt::After(n) => {
            let numbered = rt.numbered().kinds().len() as u64;
            rt.arm(Match::any().except(Match::kind(OpKind::Timer)));
            rt.extend(Plan::new().at(numbered + n, action));
        }
    }
}

/// Returns what `op` completed with, and its buffer, or the error it failed with.
fn complete(
    rt: &SimRuntime,
    io: &mut <SimRuntime as Runtime>::Io,
    op: Op,
) -> Result<(Done, Option<AlignedBuf>), String> {
    let what = format!("{:?}", op.kind());
    let ticket = io.submit(op);
    loop {
        if let Some(c) = io.poll() {
            assert_eq!(ticket, c.ticket, "the one op completes");
            return c
                .result
                .map(|d| (d, c.buf))
                .map_err(|e| format!("{what} fails: {e:?}"));
        }
        rt.park();
    }
}

/// Returns a row `NAME at START: SPACE ID, ...` for each name of the text of logged migration
/// `number` of `source` that resolves to an object, in text order, or why it has none.
fn logged_names(source: &Source, number: u64) -> Vec<String> {
    let Some(logged) = source.log().iter().find(|l| l.number() == number) else {
        return vec![format!("no migration {number}")];
    };
    let text = logged.text();
    match logged.names() {
        Ok(names) => names
            .ids_within(0..text.len())
            .map(|n| {
                let ids: Vec<String> = n
                    .ids
                    .iter()
                    .map(|o| format!("{:?} {}", o.space, o.id))
                    .collect();
                format!(
                    "{} at {}: {}",
                    &text[n.range.clone()],
                    n.range.start,
                    ids.join(", ")
                )
            })
            .collect(),
        Err(e) => vec![format!("{e:?}")],
    }
}

/// Returns the rows of `probe transactions` of the database `t` tests, taking its count of
/// transactions ended by drop.
fn transactions(t: Testing<'_, SimRuntime>) -> Vec<String> {
    let gates = [Gate::Offline.xid(), Gate::VacuumHolder.xid()];
    let waits = t.waits_running().into_iter().filter(|x| !gates.contains(x));
    vec![
        format!("running {}", t.transactions().running().len()),
        format!("waits {}", waits.count()),
        format!("serializer {}", t.tracked()),
        format!("readers {}", t.readers()),
        format!("dropped {}", t.take_ends_by_drop()),
    ]
}

/// Returns the rows of `probe metrics` of `relation` in `db`, or why they do not print: an
/// instant out of range, or a relation the metrics count no constructor of.
fn metrics(db: &Database<SimRuntime>, relation: &str) -> Result<Vec<String>, String> {
    let instant = |t: SystemTime| -> Result<String, String> {
        let since = t.duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
        let micros = i64::try_from(since.as_micros()).map_err(|e| e.to_string())?;
        print(&Value::Instant(micros), &Form::Base(Base::Instant)).map_err(|e| e.message)
    };
    let mut out = Vec::new();
    for c in db
        .metrics()
        .ctors()
        .iter()
        .filter(|c| c.relation() == relation)
    {
        let vacuumed = match c.last_vacuum() {
            Some(t) => format!("Some {{ value: {} }}", instant(t)?),
            None => "None".to_owned(),
        };
        out.push(format!(
            "{}: live {}, dead {}, failures {}, quarantined {}, last vacuum {vacuumed}",
            c.ctor(),
            c.live_rows(),
            c.dead_versions(),
            c.serialization_failures(),
            if c.quarantined() { "True" } else { "False" },
        ));
    }
    if out.is_empty() {
        return Err(format!("the metrics count no constructor of `{relation}`"));
    }
    Ok(out)
}
