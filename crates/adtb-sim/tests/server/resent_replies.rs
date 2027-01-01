//! Contract: a client that resends a committed request gets the reply its first send got, value for
//! value and by the type it was sent with, or `RequestCommitted` stating the commit's position and
//! why the reply is not returned, whatever ran between. It never runs again. A call its role lost
//! the right to make is audited as denied.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb::runtime::{ThreadId, Threads};
use adtb::{
    ArrowSchema, CallOptions, Capability, Completion, Database, Error, Format, Log, Observation,
    Pins, Position, RecordBatch, RejectReason, RequestId, RoleBinding, Task, TaskOptions,
    TxnOptions, Unreturned, Value,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::query;
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::scratch::Scratch;

use crate::server_binding::bundle;

/// The requests of one database, as many of each sender.
const REQUESTS: u64 = 15;

const FIRST: &str = r"module w
add module w
add type Sh = P { x: I64 } | Q { x: I64 }
add type Kind = K { m: I64 } | L { m: I64 }
add type Which = K | L
add type Qty = new I64
add type Uid = { id: Key uids, n: I64 }
add relation uids : Uid key id generate uuidv7
add type Item = { id: Key items, a: I64, b: I64, sh: Sh, k: Kind, q: Qty, uid: Key uids }
add relation items : Item key id generate sequence
define fn shape (n: I64) -> Q | P { n: I64 } = if n > 1 then P { n: n } else Q
";

const GRANTS: &str = "grant read items, insert items to web
grant insert uids to web
grant call fn shape to web";

const APP: &str = r"import w
txn put (a: I64, b: I64) -> { row: Item, sh: Sh } =
  transact
    let u = insert uids { n: a }
    let c = insert items { a: a, b: b, sh: P { x: a }, k: Kind.K { m: b }, q: Qty(b), uid: key u }
    return { row: c, sh: c.sh }
";

/// What happens between two sends of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    Restart,
    Compaction,
    /// The names of two fields of one type exchanged.
    FieldsSwapped,
    /// The names of two constructors with the same fields exchanged.
    CtorsSwapped,
    CtorAdded,
    /// A field added and granted to the role `web`.
    FieldAdded,
    /// The constructors of the anonymous sum a function returns written in the other order.
    OrderChanged,
    /// The relation the texts name renamed.
    RelationRenamed,
    /// A field dropped and one of its name and type added.
    FieldReplaced,
    /// A field the texts do not give added.
    FieldRequired,
    /// A field added that the role `web` is not granted.
    FieldUngranted,
    /// Two constructors, one of which the texts write, merged into one.
    Merged,
    /// A constructor the texts write split into two.
    Split,
    /// The role `web` loses the right to send ad hoc text.
    AdhocRevoked,
    /// The role `web` loses the call of the bundle.
    CallRevoked,
    BundleRetired,
}

/// What happens between two sends of every request: the changes of the last turn that withheld
/// replies undone, then others made.
#[derive(Clone, Debug)]
struct Turn {
    undo: Vec<Change>,
    make: Vec<Change>,
}

/// Returns the turns of one database, which make every change, a compaction first when `compacts`.
/// Those a live bundle refuses come after it is retired, and changes that withhold no reply come
/// after each that does but the last, so that what undoing it gives back is seen.
fn dealt(rng: &mut Rng, compacts: bool) -> Vec<Turn> {
    fn shuffled<T>(mut from: Vec<T>, rng: &mut Rng) -> Vec<T> {
        (0..from.len())
            .map(|_| from.swap_remove(rng.below(from.len() as u64) as usize))
            .collect()
    }
    let drawn = vec![
        Change::FieldsSwapped,
        Change::CtorsSwapped,
        Change::CtorAdded,
        Change::FieldAdded,
        Change::OrderChanged,
        Change::Restart,
    ];
    let mut drawn = shuffled(drawn, rng).into_iter();
    let mut some = |n: usize| -> Vec<Change> { drawn.by_ref().take(n).collect() };
    let before = [
        some(1),
        some(1),
        [some(1), vec![Change::BundleRetired]].concat(),
    ];
    let after = vec![some(1), [some(2), vec![Change::FieldReplaced]].concat()];
    let withhold = vec![
        vec![Change::RelationRenamed],
        vec![Change::FieldUngranted],
        vec![Change::AdhocRevoked, Change::CallRevoked],
    ];
    let withhold_after = vec![
        vec![Change::FieldRequired],
        vec![Change::Merged],
        vec![Change::Split],
    ];
    let mut made: Vec<Vec<Change>> = Vec::new();
    if compacts {
        made.push(vec![Change::Compaction]);
    }
    for (withholds, not) in shuffled(withhold, rng).into_iter().zip(before) {
        made.extend([withholds, not]);
    }
    let (mut withhold, after) = (shuffled(withhold_after, rng), shuffled(after, rng));
    let last = withhold.split_off(after.len());
    for (withholds, not) in withhold.into_iter().zip(after) {
        made.extend([withholds, not]);
    }
    made.extend(last);
    let undone = (made.iter()).map(|m| m.iter().copied().filter(|c| c.withholds()).collect());
    (std::iter::once(Vec::new())
        .chain(undone)
        .zip(made.iter().cloned()))
    .map(|(undo, make)| Turn { undo, make })
    .collect()
}

impl Change {
    /// Returns whether it withholds replies whatever their type.
    fn withholds(self) -> bool {
        matches!(
            self,
            Change::RelationRenamed
                | Change::FieldRequired
                | Change::FieldUngranted
                | Change::Merged
                | Change::Split
                | Change::AdhocRevoked
                | Change::CallRevoked
        )
    }
}

/// Who sends a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Sender {
    Owner,
    /// The owner, taking its results as Arrow batches.
    Arrow,
    Web,
    /// The owner, calling the bundle.
    Bundle,
    /// The role `web`, calling the bundle.
    Caller,
}

const SENDERS: [Sender; 5] = [
    Sender::Owner,
    Sender::Arrow,
    Sender::Web,
    Sender::Bundle,
    Sender::Caller,
];

impl Sender {
    fn role(self) -> &'static str {
        match self {
            Sender::Web | Sender::Caller => "web",
            Sender::Owner | Sender::Arrow | Sender::Bundle => "owner",
        }
    }

    fn calls(self) -> bool {
        matches!(self, Sender::Bundle | Sender::Caller)
    }
}

struct Request {
    number: u64,
    sender: Sender,
    text: String,
    args: Vec<Value>,
}

impl Request {
    /// Returns whether `change`, once made and not undone, changes the type of a result the call
    /// returned.
    fn retyped_by(&self, change: Change) -> bool {
        let holds = |parts: &[&str]| parts.iter().any(|p| self.text.contains(p));
        let row = self.returns_row();
        match change {
            Change::Restart
            | Change::Compaction
            | Change::AdhocRevoked
            | Change::CallRevoked
            | Change::BundleRetired => false,
            Change::FieldsSwapped
            | Change::FieldAdded
            | Change::FieldUngranted
            | Change::FieldReplaced
            | Change::FieldRequired
            | Change::Merged
            | Change::Split => row,
            Change::CtorsSwapped | Change::CtorAdded => row || holds(&["c.sh"]),
            Change::OrderChanged => holds(&["shape("]),
            Change::RelationRenamed => row || holds(&["key c"]),
        }
    }

    /// Returns whether the text reads whole rows of the relation, which takes `read` on each field
    /// of them; the row its insert binds takes none.
    fn reads_rows(&self) -> bool {
        self.text.contains("from i in")
    }

    fn returns_row(&self) -> bool {
        let whole = ["return c\n", "return [c]", ": c,", ": c ", ": [c]", "of: i"];
        self.sender.calls() || whole.iter().any(|p| self.text.contains(p))
    }
}

/// The results of a call as its client is sent them: each one's ResultType and rows, or its Arrow
/// schema and batches.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Sent {
    Rows(Vec<u8>, Vec<Vec<u8>>),
    Arrow(Arc<ArrowSchema>, Vec<RecordBatch>),
}

type Answer = Result<(Vec<Sent>, Completion), Error>;

struct Unpark {
    rt: SimRuntime,
    thread: ThreadId,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.rt.unpark(self.thread);
    }
}

fn answer(rt: &SimRuntime, task: &Task<SimRuntime>) -> Answer {
    let waker = Waker::from(Arc::new(Unpark {
        rt: rt.clone(),
        thread: rt.current(),
    }));
    task.supply(usize::MAX);
    let mut results = Vec::new();
    let mut layout = None;
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(l) => {
                results.push(match (l.result_type(), l.arrow()) {
                    (Some(described), None) => Sent::Rows(described.to_vec(), Vec::new()),
                    (None, Some(schema)) => Sent::Arrow(schema.clone(), Vec::new()),
                    other => panic!("a layout is of one format: {other:?}"),
                });
                layout = Some(l);
            }
            Observation::Batch(b) => {
                let l = layout.as_ref().expect("a layout precedes each batch");
                match results.last_mut().expect("a layout precedes each batch") {
                    Sent::Rows(_, rows) => rows.extend(l.rows(&b)?),
                    Sent::Arrow(_, batches) => {
                        batches.push(b.record_batch().expect("an Arrow batch").clone());
                    }
                }
            }
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return Err(e),
            Observation::Done(done) => return Ok((results, done)),
        }
    }
}

type Bindings = BTreeMap<Sender, RoleBinding<SimRuntime>>;

/// Bind the bundle for each sender that calls it.
fn bound(db: &Database<SimRuntime>) -> Bindings {
    let authority = db.role_authority();
    let bind = |s: Sender| {
        let session = authority.session(s.role()).expect("a session");
        authority
            .bind(&session, "app-1.0", &Pins::default())
            .expect("it binds")
    };
    [Sender::Bundle, Sender::Caller]
        .map(|s| (s, bind(s)))
        .into()
}

fn send(rt: &SimRuntime, db: &Database<SimRuntime>, bound: &Bindings, r: &Request) -> Answer {
    let opts = TaskOptions {
        request: Some(RequestId::new([5; 16], r.number).expect("no client id of zeros")),
        format: if r.sender == Sender::Arrow {
            Format::Arrow
        } else {
            Format::Rows
        },
        ..TaskOptions::default()
    };
    let task = match bound.get(&r.sender) {
        Some(binding) => binding.submit(1, r.args.clone(), opts)?,
        None => {
            let session = db
                .role_authority()
                .session(r.sender.role())
                .expect("a session");
            session.submit_text(&r.text, &[], opts)?
        }
    };
    answer(rt, &task)
}

/// Returns a text that inserts a row and returns the part numbered `nth` of it, most often beside
/// another.
fn drawn_text(rng: &mut Rng, nth: usize) -> String {
    const PARTS: [&str; 10] = [
        "c",
        "key c",
        "c.sh",
        "{ q: c.q, u: key u }",
        "{ y: c.b, x: c.uid }",
        "w::shape(c.a)",
        "[w::shape(c.a), w::shape(0)]",
        "(if c.a > 1 then Yes { n: c.b } else No)",
        "{ t: c.sh, s: w::shape(c.b) }",
        "[c]",
    ];
    let [a, b, x] = [(); 3].map(|()| rng.below(4));
    let ctor = rng.pick(&["P", "Q"]);
    let other = if nth < PARTS.len() {
        nth + 5
    } else {
        rng.below(10) as usize
    };
    let (one, two) = (PARTS[nth % PARTS.len()], PARTS[other % PARTS.len()]);
    let result = match rng.below(3) {
        0 if !two.contains("shape") => one.to_owned(),
        _ => format!("{{ s: {one}, r: {two} }}"),
    };
    let more = match nth % 2 {
        0 => "from i in w::items select { of: i, sh: i.sh }",
        _ => "",
    };
    format!(
        "transact\n  let u = insert w::uids {{ n: 1 }}\n  \
         let c = insert w::items {{ a: {a}, b: {b}, sh: {ctor} {{ x: {x} }}, \
         k: w::Kind.K {{ m: {x} }}, q: w::Qty({b}), uid: key u }}\n  return {result}\n{more}"
    )
}

/// What the changes made so far left of the schema and of the rights of the role `web`.
#[derive(Clone)]
struct State {
    migrations: Vec<String>,
    /// The changes made and not undone.
    made: BTreeSet<Change>,
    /// Those whose change of a type stands: a field granted after it was added stays, and a revert
    /// gives a constructor back under a new id.
    retyped: BTreeSet<Change>,
}

impl State {
    fn has(&self, change: Change) -> bool {
        self.made.contains(&change)
    }

    fn relation(&self) -> &'static str {
        match self.has(Change::RelationRenamed) {
            true => "things",
            false => "items",
        }
    }

    fn grant(&self) -> String {
        let items = self.relation();
        format!("grant read {items}, insert {items} to web")
    }

    /// Returns the operators that undo `change`, none for one that is no migration.
    fn undoing(&self, change: Change) -> Option<String> {
        match change {
            Change::RelationRenamed => Some("rename relation things to items".to_owned()),
            Change::FieldRequired => Some("drop field Item.needed".to_owned()),
            Change::FieldUngranted => Some(self.grant()),
            Change::Merged | Change::Split => {
                Some(format!("revert {:04}", self.migrations.len() + 1))
            }
            _ => None,
        }
    }

    /// Returns the operators of `change`, none for one that is no migration.
    fn making(&self, change: Change) -> Option<String> {
        let (items, grant) = (self.relation(), self.grant());
        let text = |s: &str| Some(s.to_owned());
        match change {
            Change::Restart
            | Change::Compaction
            | Change::AdhocRevoked
            | Change::CallRevoked
            | Change::BundleRetired => None,
            Change::FieldsSwapped => {
                text("rename field Item.a to t\nrename field Item.b to a\nrename field Item.t to b")
            }
            Change::CtorsSwapped => text(
                "rename constructor Sh.P to T\nrename constructor Sh.Q to P\n\
                 rename constructor Sh.T to Q",
            ),
            Change::CtorAdded => text("add constructor Sh.N { y: I64 }"),
            Change::FieldAdded => Some(format!(
                "add field Item.f: I64 fill 0\nadd default {items}.f = 0\n{grant}"
            )),
            Change::FieldUngranted => Some(format!(
                "add field Item.g: I64 fill 0\nadd default {items}.g = 0"
            )),
            Change::FieldReplaced => Some(format!(
                "drop field Item.b\nadd field Item.b: I64 fill 7\nadd default {items}.b = 7\n{grant}"
            )),
            Change::OrderChanged => text(
                "redefine fn shape (n: I64) -> P { n: I64 } | Q = if n > 1 then P { n: n } else Q",
            ),
            Change::FieldRequired => text("add field Item.needed: I64 fill 0"),
            Change::RelationRenamed => text("rename relation items to things"),
            Change::Merged => text(
                "merge constructor Kind.(K | L) into M { which: Which, m: I64 }\n  by match\n    \
                 | K k -> M { which: K, m: k.m }\n    | L l -> M { which: L, m: l.m }",
            ),
            Change::Split => text(
                "split constructor Kind.K into S { m: I64 } | T { m: I64 }\n  by match\n    \
                 | K { m } if m > 1 -> S { m: m }\n    | K { m } -> T { m: m }",
            ),
        }
    }

    /// Returns whether the texts check now: each writes the relation, the constructor `Kind.K` and
    /// every field of a row that has no default.
    fn checks(&self) -> bool {
        ![
            Change::RelationRenamed,
            Change::FieldRequired,
            Change::Merged,
            Change::Split,
        ]
        .iter()
        .any(|c| self.has(*c))
    }

    /// Returns why the reply of `r` is not returned now, `None` when it is.
    fn withheld(&self, r: &Request) -> Option<Unreturned> {
        let retyped = || self.retyped.iter().any(|c| r.retyped_by(*c));
        let (withheld, why) = match r.sender {
            Sender::Owner | Sender::Bundle => return None,
            Sender::Arrow => (!self.checks() || retyped(), Unreturned::Retyped),
            Sender::Caller => (self.has(Change::CallRevoked), Unreturned::NotPermitted),
            Sender::Web => (
                !self.checks()
                    || self.has(Change::AdhocRevoked)
                    || self.has(Change::FieldUngranted) && r.reads_rows(),
                Unreturned::NotPermitted,
            ),
        };
        withheld.then_some(why)
    }

    /// Returns whether `r` gets its reply now but for `change`, which withholds it.
    fn withheld_by(&self, r: &Request, change: Change) -> bool {
        let mut without = self.clone();
        without.made.remove(&change);
        without.retyped.remove(&change);
        self.withheld(r).is_some() && without.withheld(r).is_none()
    }

    fn log(&self) -> Log {
        let made = self.migrations.iter().map(String::as_str);
        Log::new(std::iter::once(FIRST).chain(made))
    }
}

fn text(db: &Database<SimRuntime>, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .map(drop)
        .unwrap_or_else(|e| panic!("{text}: {e}"));
}

/// The database between the sends, and what its changes made of it.
struct Served<'c> {
    rt: &'c SimRuntime,
    db: Database<SimRuntime>,
    state: State,
    dir: Scratch,
}

impl Served<'_> {
    fn restarted(self) -> Self {
        self.db.close().expect("it closes");
        let db = opened(self.rt, FILE, &self.state.log(), &options(1));
        Served { db, ..self }
    }

    /// Apply a migration of `operators`, on the open database when `live`, else by an open.
    fn migrated(mut self, operators: &str, live: bool) -> Self {
        let migration = format!("module w\n{operators}\n");
        let n = self.state.migrations.len() + 2;
        let file = self.dir.join(format!("{n:04}-next.adt"));
        std::fs::write(&file, &migration).expect("the file is written");
        self.rt.take_in(&self.dir, &|_| true);
        self.state.migrations.push(migration);
        if !live {
            return self.restarted();
        }
        text(
            &self.db,
            &format!("apply migrations \"{}\"", file.display()),
        );
        self
    }

    /// Undo `change`. Returns the operators that remain to apply.
    fn undone(&mut self, change: Change) -> Option<String> {
        let operators = self.state.undoing(change);
        self.state.made.remove(&change);
        if matches!(change, Change::RelationRenamed | Change::FieldRequired) {
            self.state.retyped.remove(&change);
        }
        let authority = self.db.role_authority();
        match change {
            Change::AdhocRevoked => {
                (authority.grant_capability("web", Capability::Adhoc, false)).expect("it grants");
            }
            Change::CallRevoked => {
                let owner = authority.session("owner").expect("a session");
                (authority.grant(&owner, "grant call app-1.0 to web")).expect("it grants");
            }
            _ => {}
        }
        operators
    }

    /// Apply `undoing` and what `changes` do to the schema as one migration, if any.
    fn migrating(mut self, changes: &[Change], undoing: Vec<String>, live: bool) -> Self {
        let mut operators = undoing;
        for change in changes {
            operators.extend(self.state.making(*change));
            self.state.made.insert(*change);
            self.state.retyped.insert(*change);
        }
        let restarts = changes.contains(&Change::Restart);
        if !operators.is_empty() {
            self.migrated(&operators.join("\n"), live && !restarts)
        } else if restarts {
            self.restarted()
        } else {
            self
        }
    }

    /// Do what `change` does beside the schema.
    fn act(&self, change: Change) {
        let authority = self.db.role_authority();
        match change {
            Change::Compaction => {
                text(&self.db, "compact into \"next.adt\"");
                while !query(&self.db, "from j in sys::jobs select j.id").is_empty() {
                    sleep(self.rt, Duration::from_millis(100));
                }
            }
            Change::AdhocRevoked => {
                (authority.revoke_capability("web", Capability::Adhoc)).expect("it revokes");
            }
            Change::CallRevoked => {
                let owner = authority.session("owner").expect("a session");
                (authority.revoke(&owner, "revoke call app-1.0 from web")).expect("it revokes");
            }
            Change::BundleRetired => text(&self.db, "retire bundle app-1.0"),
            _ => {}
        }
    }
}

#[derive(Default)]
struct Reached {
    /// Requests that showed what each change alone does: a reply it withheld that was returned
    /// before, one returned though its call would now return another type or its bundle is retired,
    /// and for a change of neither kind, one returned after it.
    shown: BTreeMap<Change, usize>,
    /// Replies returned again once a change that withheld them was undone.
    restored: BTreeMap<Change, usize>,
    /// Replies returned, by who sent the request.
    returned: BTreeMap<Sender, usize>,
    /// Refusals, by why the reply was withheld and who sent the request.
    withheld: BTreeMap<(&'static str, Sender), usize>,
    /// Migrations of an open database.
    live: usize,
    /// Replies returned that hold a row, and in it a key of each generator, of a type changed since.
    keyed: usize,
}

fn position(first: &(Vec<Sent>, Completion)) -> Position {
    let Completion::Committed { position, .. } = first.1 else {
        panic!("a write commits: {first:?}");
    };
    position
}

fn case(rt: &SimRuntime, seed: u64, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let turns = dealt(&mut rng, seed % 2 == 1);
    let at = Served {
        rt,
        db: opened(rt, FILE, &Log::new([FIRST]), &options(1)),
        state: State {
            migrations: Vec::new(),
            made: BTreeSet::new(),
            retyped: BTreeSet::new(),
        },
        dir: Scratch::new("resent-replies", &seed.to_string()),
    };
    let authority = at.db.role_authority();
    authority.create_role("web").expect("the role");
    (authority.grant_capability("web", Capability::Adhoc, false)).expect("it grants");
    let mut at = at.migrated(GRANTS, true);
    let authority = at.db.role_authority();
    let owner = authority.session("owner").expect("a session");
    (authority.register(
        &owner,
        &bundle("app-1.0", &[FIRST, &at.state.migrations[0]], APP),
    ))
    .expect("it registers");
    (authority.grant(&owner, "grant call app-1.0 to web")).expect("it grants");
    let mut bindings = bound(&at.db);
    let mut requests: Vec<(Request, (Vec<Sent>, Completion))> = Vec::new();
    for i in 0..REQUESTS {
        let r = Request {
            number: i + 1,
            sender: SENDERS[i as usize % SENDERS.len()],
            text: drawn_text(&mut rng, i as usize),
            args: [(); 2]
                .map(|()| Value::Int(rng.below(9).cast_signed()))
                .to_vec(),
        };
        let first = send(rt, &at.db, &bindings, &r)
            .unwrap_or_else(|e| panic!("seed={seed} {:?} {}: {e:?}", r.sender, r.text));
        requests.push((r, first));
    }
    let (mut taken, mut denied) = (Vec::new(), 0);
    for (nth, Turn { undo, make }) in (seed..).zip(turns) {
        let live = nth % 4 == 1;
        let last = at.state.clone();
        let undoing: Vec<String> = undo.iter().filter_map(|c| at.undone(*c)).collect();
        taken.push((undo.clone(), make.clone(), live));
        // No client binds a retired bundle, and an open leaves none bound.
        let retired = at.state.has(Change::BundleRetired);
        at = at.migrating(&make, undoing, live);
        let migrates = at.state.migrations.len() > last.migrations.len();
        reached.live += usize::from(live && migrates && !make.contains(&Change::Restart));
        if retired {
            requests.retain(|(r, _)| !r.sender.calls());
        } else if migrates || make.contains(&Change::Restart) {
            bindings = bound(&at.db);
        }
        make.iter().for_each(|c| at.act(*c));
        for (r, first) in &requests {
            let got = send(rt, &at.db, &bindings, r);
            let of = format!("seed={seed} {taken:?} {:?} {}", r.sender, r.text);
            let withheld = at.state.withheld(r);
            match withheld {
                Some(unreturned) => {
                    let reason = RejectReason::RequestCommitted {
                        position: position(first),
                        unreturned,
                    };
                    assert_eq!(Err(Error::Rejected { reason }), got, "{of}");
                    let why = match unreturned {
                        Unreturned::NotPermitted => "not permitted",
                        _ => "retyped",
                    };
                    denied += usize::from(unreturned == Unreturned::NotPermitted);
                    *reached.withheld.entry((why, r.sender)).or_default() += 1;
                }
                None => {
                    assert_eq!(Ok(first), got.as_ref(), "{of}");
                    *reached.returned.entry(r.sender).or_default() += 1;
                    let retyped = at.state.retyped.iter().any(|c| r.retyped_by(*c));
                    reached.keyed += usize::from(r.returns_row() && retyped);
                }
            }
            for change in &undo {
                let restored = last.withheld_by(r, *change) && withheld.is_none();
                *reached.restored.entry(*change).or_default() += usize::from(restored);
            }
            for change in &make {
                let shown = match (change, withheld) {
                    (_, Some(_)) => at.state.withheld_by(r, *change),
                    (Change::Restart | Change::Compaction, None) => true,
                    (Change::BundleRetired, None) => r.sender.calls(),
                    (change, None) => r.retyped_by(*change),
                };
                *reached.shown.entry(*change).or_default() += usize::from(shown);
            }
        }
    }
    let rows = query(
        &at.db,
        &format!("count(i for i in w::{})", at.state.relation()),
    );
    assert_eq!(vec![REQUESTS.to_string()], rows, "seed={seed} {taken:?}");
    let audited = "count(a for a in catalog::audit.Denied where a.role == \"web\")";
    let audited = query(&at.db, audited);
    assert_eq!(vec![denied.to_string()], audited, "seed={seed} {taken:?}");
    at.db.close().expect("it closes");
}

#[test]
fn a_resend_gets_the_reply_of_the_first_send_or_is_told_that_it_committed() {
    let mut reached = Reached::default();
    for seed in sweep(0..1) {
        let mut r = std::mem::take(&mut reached);
        reached = run(&mut Sim::new(seed, Config::default()), move |rt| {
            case(&rt, seed, &mut r);
            r
        });
    }
    println!("shown {:?}\nrestored {:?}", reached.shown, reached.restored);
    println!(
        "returned {:?}\nwithheld {:?}",
        reached.returned, reached.withheld
    );
    println!("live {} keyed {}", reached.live, reached.keyed);
    for (change, shown) in &reached.shown {
        assert_reached(&format!("{change:?}"), *shown, 1);
    }
    for (change, restored) in &reached.restored {
        assert_reached(&format!("{change:?} undone"), *restored, 1);
    }
    reached.shown.remove(&Change::Compaction);
    assert_eq!(15, reached.shown.len(), "every change is made");
    assert_reached("a kind undone", reached.restored.len(), 6);
    for sender in SENDERS {
        let returned = reached.returned.get(&sender).copied().unwrap_or(0);
        assert_reached(&format!("a reply returned to {sender:?}"), returned, 1);
    }
    assert_reached("a migration of an open database", reached.live, 1);
    assert_reached("a row of keys returned", reached.keyed, 5);
}

/// The Commit of a transaction is answered under its number whether or not its role still is: once
/// it is dropped, that it committed, which the audit records as denied.
#[test]
fn a_commit_sent_again_by_a_dropped_role_is_told_that_it_committed() {
    run(&mut Sim::new(40, Config::default()), |rt| {
        let db = opened(&rt, FILE, &Log::new([FIRST]), &options(1));
        let authority = db.role_authority();
        authority.create_role("web").expect("the role");
        (authority.grant_capability("web", Capability::Adhoc, false)).expect("it grants");
        let web = authority.session("web").expect("a session");
        let begun = web.begin(&TxnOptions::default()).expect("a Begin");
        let Ok((_, Completion::Begun { txn })) = answer(&rt, &begun) else {
            panic!("a Begin begins a transaction");
        };
        let commit = || {
            let number = RequestId::new([5; 16], 1).expect("no client id of zeros");
            answer(&rt, &web.commit(txn, None, Some(number))?)
        };
        let first = commit().expect("it commits");
        assert_eq!(Ok(&first), commit().as_ref());
        authority.drop_role("web").expect("it drops");
        let reason = RejectReason::RequestCommitted {
            position: position(&first),
            unreturned: Unreturned::NotPermitted,
        };
        assert_eq!(Err(Error::Rejected { reason }), commit());
        let denied = "from a in catalog::audit.Denied where a.role == \"web\" select a.origin";
        assert_eq!(vec!["Interactive"], query(&db, denied));
        db.close().expect("it closes");
    });
}
