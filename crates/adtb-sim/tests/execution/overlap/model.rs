//! What each statement of the workload does alone, stated over sets of rows, and the search for a
//! serial order. It names nothing of the engine.

use std::collections::{BTreeMap, BTreeSet, HashSet};

/// The schema the statements are of. `Gone` rows hold `why`, 0 for the others.
pub(super) const SCHEMA: &str = "module app
add module app
add type Team = { id: I64, cap: I64 }
add relation teams : Team key id
add type M { id: I64, team: Key teams on delete cascade, w: I64 } = Act | Idle | Gone { why: I64 }
add relation ms : M key id
  index (team)
  index (w)
  unique (w) in Act
add type R = { id: I64, m: Key ms.Act, own: Key ms on delete cascade }
add relation rs : R key id
  index (m)
  index (own)
add type L = { id: Key ls, who: I64 }
add relation ls : L key id generate sequence
  index (who)
add constraint full = from t in teams where count(m for m in ms.Act where m.team == key t) > t.cap select key t
add constraint pair = from a in ms.Idle, b in ms.Idle where a.team == b.team and a.w == b.w and a.id < b.id select a.id
";

const ACT: i64 = 0;
const IDLE: i64 = 1;
const GONE: i64 = 2;
const CTORS: [&str; 3] = ["Act", "Idle", "Gone"];

/// A row of `ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct M {
    pub(super) id: i64,
    pub(super) ctor: i64,
    pub(super) team: i64,
    pub(super) w: i64,
    pub(super) why: i64,
}

impl M {
    fn is(&self, ctor: i64, team: i64) -> bool {
        (self.ctor, self.team) == (ctor, team)
    }

    /// Returns the row as another constructor's, as [`ctor_text`] writes it.
    fn tagged(self, ctor: i64) -> M {
        let why = if ctor == GONE { self.w } else { 0 };
        M { ctor, why, ..self }
    }
}

/// The rows of the database: teams by id and cap, `ms`, `rs` by id, `m` and `own`, and how many
/// rows of `ls` name each `who`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct State {
    pub(super) teams: BTreeSet<(i64, i64)>,
    pub(super) ms: BTreeSet<M>,
    pub(super) rs: BTreeSet<(i64, i64, i64)>,
    pub(super) ls: BTreeMap<i64, i64>,
}

#[derive(Clone, Debug)]
pub(super) enum Read {
    All,
    Point(i64),
    Ctor(i64),
    Range(i64, i64),
    RangeAct(i64, i64),
    Counts,
    Without,
    Least,
    Paths,
    Teams,
    Rs,
    Most(i64),
    ActOrGone,
    Has(i64),
    Logged(i64),
    /// A path through a key that may name no row.
    CapOf(i64),
}

#[derive(Clone, Debug)]
pub(super) enum Write {
    Insert {
        ctor: i64,
        id: i64,
        team: i64,
        w: i64,
    },
    Bump(i64, i64),
    BumpTeam(i64),
    Retag(i64, i64),
    RetagRange(i64, i64, i64),
    Delete(i64),
    DeleteIdle(i64),
    DeleteTeam(i64),
    InsertTeam(i64, i64),
    SetCap(i64, i64),
    CapToCount(i64),
    Refer {
        id: i64,
        m: i64,
        own: i64,
    },
    DeleteRef(i64),
    InsertCount {
        id: i64,
        team: i64,
    },
    InsertIfRoom {
        id: i64,
        team: i64,
        w: i64,
    },
    Upsert {
        id: i64,
        team: i64,
        w: i64,
    },
    InsertOrSkip {
        id: i64,
        team: i64,
        w: i64,
    },
    ReferLeast(i64),
    UpsertTeam(i64, i64),
    Swap(i64, i64),
    /// An insert whose field divides by a count.
    Share(i64),
    /// An insert whose key a sequence draws.
    Log(i64),
}

#[derive(Clone, Debug)]
pub(super) enum Stmt {
    Read(Read),
    Write(Write),
}

/// What refused a call: a fault, or the violated constraint of least name, with the least key two
/// rows share when it is a key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Refusal {
    Fault(String),
    Violated(String, Option<i64>),
}

/// What a call of a transaction got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Got {
    /// The rows of each read of the call, in order.
    Rows(Vec<BTreeSet<Vec<i64>>>),
    Refused(Refusal),
    /// The call was stopped by its limit, which tells nothing of the rows.
    Stopped,
}

/// A transaction that committed: when it was called and answered, and what each call got.
#[derive(Clone, Debug)]
pub(super) struct Txn {
    pub(super) id: usize,
    pub(super) from: u64,
    pub(super) to: u64,
    pub(super) calls: Vec<(Vec<Stmt>, Got)>,
}

fn ctor_text(ctor: i64, team: &str, w: &str, why: &str) -> String {
    if ctor == GONE {
        format!("Gone {{ team: {team}, w: {w}, why: {why} }}")
    } else {
        format!("{} {{ team: {team}, w: {w} }}", CTORS[ctor as usize])
    }
}

impl Read {
    fn text(&self) -> String {
        let row = "{ a: value(key m), b: match m | Act _ -> 0 | Idle _ -> 1 | Gone _ -> 2, \
                   c: value(m.team), d: m.w, \
                   e: match m | Act _ -> 0 | Idle _ -> 0 | Gone g -> g.why }";
        let few = "select { a: m.id, b: m.w }";
        match self {
            Read::All => format!("from m in ms select {row}"),
            Read::Point(k) => format!("from m in ms where m.id == {k} select {row}"),
            Read::Ctor(c) => format!("from m in ms.{} {few}", CTORS[*c as usize]),
            Read::Range(a, b) => format!("from m in ms where m.w >= {a} and m.w < {b} {few}"),
            Read::RangeAct(a, b) => {
                format!("from m in ms.Act where m.w >= {a} and m.w < {b} {few}")
            }
            Read::Counts => "from t in teams select { a: t.id, \
                             b: count(m for m in ms.Act where m.team == key t), \
                             c: count(m for m in ms where m.team == key t) }"
                .to_owned(),
            Read::Without => "from t in teams \
                              where not (exists m in ms.Act where m.team == key t) select t.id"
                .to_owned(),
            Read::Least => "from x in (top 1 by (m.w, key m) (from m in ms.Act select m)) \
                            select { a: x.w, b: x.id }"
                .to_owned(),
            Read::Paths => {
                "from r in rs select { a: r.id, b: r.m.w, c: r.own.w, d: r.m.team.cap }".to_owned()
            }
            Read::Teams => "from t in teams select { a: t.id, b: t.cap }".to_owned(),
            Read::Rs => {
                "from r in rs select { a: r.id, b: value(r.m), c: value(r.own) }".to_owned()
            }
            Read::Most(t) => format!(
                "from t in teams where t.id == {t} select {{ a: t.id, \
                 b: match max(m.w for m in ms where m.team == key t) \
                 | Some {{ value: v }} -> v | None -> -1 }}"
            ),
            Read::ActOrGone => format!("from m in ms.(Act | Gone) {few}"),
            Read::Has(w) => format!("if exists m in ms.Act where m.w == {w} then 1 else 0"),
            Read::Logged(who) => format!("(count(l for l in ls where l.who == {who}))"),
            Read::CapOf(t) => format!("(teams.key({t}).cap)"),
        }
    }

    /// Returns the rows the read gives of `s`.
    fn of(&self, s: &State) -> Result<BTreeSet<Vec<i64>>, Refusal> {
        let few = |keep: &dyn Fn(&M) -> bool| {
            let kept = s.ms.iter().filter(|m| keep(m));
            kept.map(|m| vec![m.id, m.w]).collect()
        };
        let whole = |keep: &dyn Fn(&M) -> bool| {
            let kept = s.ms.iter().filter(|m| keep(m));
            kept.map(|m| vec![m.id, m.ctor, m.team, m.w, m.why])
                .collect()
        };
        let acts = |t: i64| s.ms.iter().filter(|m| m.is(ACT, t)).count() as i64;
        Ok(match *self {
            Read::All => whole(&|_| true),
            Read::Point(k) => whole(&|m| m.id == k),
            Read::Ctor(c) => few(&|m| m.ctor == c),
            Read::Range(a, b) => few(&|m| (a..b).contains(&m.w)),
            Read::RangeAct(a, b) => few(&|m| m.ctor == ACT && (a..b).contains(&m.w)),
            Read::ActOrGone => few(&|m| m.ctor != IDLE),
            Read::Counts => (s.teams.iter())
                .map(|&(t, _)| {
                    let all = s.ms.iter().filter(|m| m.team == t).count() as i64;
                    vec![t, acts(t), all]
                })
                .collect(),
            Read::Without => (s.teams.iter().filter(|t| acts(t.0) == 0))
                .map(|t| vec![t.0])
                .collect(),
            Read::Least => {
                let least = s.least_act().map(|m| vec![m.w, m.id]);
                least.into_iter().collect()
            }
            Read::Paths => (s.rs.iter())
                .map(|&(r, m, own)| {
                    let (m, own) = (s.m(m), s.m(own));
                    vec![r, m.w, own.w, s.cap(m.team).expect("a team of a row")]
                })
                .collect(),
            Read::Teams => s.teams.iter().map(|&(t, c)| vec![t, c]).collect(),
            Read::Rs => s.rs.iter().map(|&(r, m, own)| vec![r, m, own]).collect(),
            Read::Most(t) => {
                let most = s.ms.iter().filter(|m| m.team == t).map(|m| m.w).max();
                let team = s.cap(t).map(|_| vec![t, most.unwrap_or(-1)]);
                team.into_iter().collect()
            }
            Read::Has(w) => {
                let has = s.ms.iter().any(|m| m.ctor == ACT && m.w == w);
                [vec![i64::from(has)]].into()
            }
            Read::Logged(who) => [vec![s.ls.get(&who).copied().unwrap_or(0)]].into(),
            Read::CapOf(t) => [vec![
                s.cap(t).ok_or(Refusal::Fault("NoSuchRow".to_owned()))?,
            ]]
            .into(),
        })
    }
}

impl Write {
    fn text(&self) -> String {
        let act =
            |id: &i64, team: &str, w: &i64| format!("Act {{ id: {id}, team: {team}, w: {w} }}");
        let key = |t: &i64| format!("teams.key({t})");
        match self {
            Write::Insert { ctor, id, team, w } => {
                let why = if *ctor == GONE { ", why: 7" } else { "" };
                let ctor = CTORS[*ctor as usize];
                format!("insert ms.{ctor} {{ id: {id}, team: teams.key({team}), w: {w}{why} }}")
            }
            Write::Bump(a, b) => format!(
                "update m in ms where m.w >= {a} and m.w < {b} set match m \
                 | Act a -> Act {{ a with w: a.w + 1 }} | Idle a -> Idle {{ a with w: a.w + 1 }} \
                 | Gone a -> Gone {{ a with w: a.w + 1 }}"
            ),
            Write::BumpTeam(t) => format!(
                "update m in ms.Act where m.team == {} set Act {{ m with w: m.w + 1 }}",
                key(t)
            ),
            Write::Retag(k, c) => format!(
                "update m in ms where m.id == {k} set {}",
                ctor_text(*c, "m.team", "m.w", "m.w")
            ),
            Write::RetagRange(a, b, c) => format!(
                "update m in ms where m.w >= {a} and m.w < {b} set {}",
                ctor_text(*c, "m.team", "m.w", "m.w")
            ),
            Write::Delete(k) => format!("delete m in ms where m.id == {k}"),
            Write::DeleteIdle(t) => format!("delete m in ms.Idle where m.team == {}", key(t)),
            Write::DeleteTeam(t) => format!("delete t in teams where t.id == {t}"),
            Write::InsertTeam(t, c) => format!("insert teams {{ id: {t}, cap: {c} }}"),
            Write::SetCap(t, c) => {
                format!("update t in teams where t.id == {t} set Team {{ t with cap: {c} }}")
            }
            Write::CapToCount(t) => format!(
                "update t in teams where t.id == {t} \
                 set Team {{ t with cap: count(m for m in ms.Act where m.team == key t) }}"
            ),
            Write::Refer { id, m, own } => format!(
                "insert rs from (from m in ms.Act where m.id == {m} \
                 select {{ id: {id}, m: key m, own: ms.key({own}) }})"
            ),
            Write::DeleteRef(k) => format!("delete r in rs where r.id == {k}"),
            Write::InsertCount { id, team } => format!(
                "insert ms.Idle {{ id: {id}, team: {}, w: count(m for m in ms where m.w < 4) }}",
                key(team)
            ),
            Write::InsertIfRoom { id, team, w } => format!(
                "insert ms from (from t in teams where t.id == {team} \
                 and count(m for m in ms.Act where m.team == key t) < t.cap select {})",
                act(id, "key t", w)
            ),
            Write::Upsert { id, team, w } => format!(
                "insert ms.{} unless conflict on key else update old set {}",
                act(id, &key(team), w),
                ctor_text(IDLE, "old.team", "old.w + 1", "0")
            ),
            Write::InsertOrSkip { id, team, w } => format!(
                "insert ms.{} unless conflict on key else skip",
                act(id, &key(team), w)
            ),
            Write::ReferLeast(k) => format!(
                "insert rs from (from m in ms.Act where not (exists n in ms.Act where n.w < m.w) \
                 select {{ id: {k}, m: key m, own: key m }})"
            ),
            Write::UpsertTeam(t, c) => format!(
                "insert teams {{ id: {t}, cap: {c} }} unless conflict on key \
                 else update old set Team {{ old with cap: old.cap + 1 }}"
            ),
            Write::Swap(a, b) => format!(
                "(delete m in ms where m.id == {a}, \
                 insert ms.Idle {{ id: {b}, team: teams.key(1), w: {a} }})"
            ),
            Write::Share(t) => format!(
                "insert teams {{ id: {t}, cap: 6 / count(m for m in ms where m.team == {}) }}",
                key(t)
            ),
            Write::Log(who) => format!("insert ls {{ who: {who} }}"),
        }
    }

    /// Returns the state after the write on `s` alone, or what refuses it.
    fn on(&self, s: &State) -> Result<State, Refusal> {
        let mut c = Change::default();
        let (among, acts) = (
            |a: i64, b: i64| s.ms.iter().filter(move |m| (a..b).contains(&m.w)).copied(),
            |t: i64| s.ms.iter().filter(|m| m.is(ACT, t)).count() as i64,
        );
        let at = |k: i64| s.ms.iter().filter(move |m| m.id == k).copied();
        let cap = |t: i64| s.cap(t).map(|c| (t, c));
        let new = |ctor, id, team, w| M {
            id,
            ctor,
            team,
            w,
            why: if ctor == GONE { 7 } else { 0 },
        };
        let bumped = |m: M| M { w: m.w + 1, ..m };
        match *self {
            Write::Insert { ctor, id, team, w } => c.insert(new(ctor, id, team, w)),
            Write::Bump(a, b) => among(a, b).for_each(|m| c.replace(m, bumped(m))),
            Write::BumpTeam(t) => {
                (s.ms.iter().filter(|m| m.is(ACT, t))).for_each(|m| c.replace(*m, bumped(*m)));
            }
            Write::Retag(k, to) => at(k).for_each(|m| c.replace(m, m.tagged(to))),
            Write::RetagRange(a, b, to) => among(a, b).for_each(|m| c.replace(m, m.tagged(to))),
            Write::Delete(k) => c.minus.ms.extend(at(k)),
            Write::DeleteIdle(t) => c.minus.ms.extend(s.ms.iter().filter(|m| m.is(IDLE, t))),
            Write::DeleteTeam(t) => c.minus.teams.extend(cap(t)),
            Write::InsertTeam(t, n) => c.insert_team(t, n),
            Write::SetCap(t, n) => cap(t).into_iter().for_each(|old| c.replace_team(old, n)),
            Write::CapToCount(t) => {
                cap(t)
                    .into_iter()
                    .for_each(|old| c.replace_team(old, acts(t)));
            }
            Write::Refer { id, m, own } => {
                if at(m).any(|m| m.ctor == ACT) {
                    c.refer(id, m, own);
                }
            }
            Write::DeleteRef(k) => c.minus.rs.extend(s.rs.iter().filter(|r| r.0 == k)),
            Write::InsertCount { id, team } => {
                c.insert(new(IDLE, id, team, among(i64::MIN, 4).count() as i64));
            }
            Write::InsertIfRoom { id, team, w } => {
                if s.cap(team).is_some_and(|n| acts(team) < n) {
                    c.insert(new(ACT, id, team, w));
                }
            }
            Write::Upsert { id, team, w } => match at(id).next() {
                Some(old) => c.replace(old, bumped(old).tagged(IDLE)),
                None => c.insert(new(ACT, id, team, w)),
            },
            Write::InsertOrSkip { id, team, w } => {
                if at(id).next().is_none() {
                    c.insert(new(ACT, id, team, w));
                }
            }
            Write::ReferLeast(k) => {
                if let Some(m) = s.least_act() {
                    c.refer(k, m.id, m.id);
                }
            }
            Write::UpsertTeam(t, n) => match cap(t) {
                Some(old) => c.replace_team(old, old.1 + 1),
                None => c.insert_team(t, n),
            },
            Write::Swap(a, b) => {
                c.minus.ms.extend(at(a));
                c.insert(new(IDLE, b, 1, a));
            }
            Write::Share(t) => {
                let of = s.ms.iter().filter(|m| m.team == t).count() as i64;
                let share = 6i64.checked_div(of);
                c.insert_team(t, share.ok_or(Refusal::Fault("DivisionByZero".to_owned()))?);
            }
            Write::Log(who) => *c.plus.ls.entry(who).or_default() += 1,
        }
        c.onto(s)
    }
}

/// The rows a write takes away and those it adds, and the keys its inserts add.
#[derive(Default)]
struct Change {
    minus: State,
    plus: State,
    inserted: State,
}

impl Change {
    fn insert(&mut self, m: M) {
        self.plus.ms.insert(m);
        self.inserted.ms.insert(m);
    }

    fn replace(&mut self, old: M, new: M) {
        self.minus.ms.insert(old);
        self.plus.ms.insert(new);
    }

    fn insert_team(&mut self, t: i64, cap: i64) {
        self.plus.teams.insert((t, cap));
        self.inserted.teams.insert((t, cap));
    }

    fn replace_team(&mut self, old: (i64, i64), cap: i64) {
        self.minus.teams.insert(old);
        self.plus.teams.insert((old.0, cap));
    }

    fn refer(&mut self, id: i64, m: i64, own: i64) {
        self.plus.rs.insert((id, m, own));
        self.inserted.rs.insert((id, m, own));
    }

    /// Returns the state after the change on `s` and its cascades, or the least refusal.
    fn onto(mut self, s: &State) -> Result<State, Refusal> {
        let stays = |t: i64| self.plus.teams.iter().any(|n| n.0 == t);
        let gone: BTreeSet<i64> = self.minus.teams.iter().map(|t| t.0).collect();
        let gone: BTreeSet<i64> = gone.into_iter().filter(|t| !stays(*t)).collect();
        (self.minus.ms).extend(s.ms.iter().filter(|m| gone.contains(&m.team)));
        let kept: BTreeSet<i64> = self.plus.ms.iter().map(|m| m.id).collect();
        let gone: BTreeSet<i64> = self.minus.ms.iter().map(|m| m.id).collect();
        let gone: BTreeSet<i64> = gone.difference(&kept).copied().collect();
        (self.minus.rs).extend(s.rs.iter().filter(|r| gone.contains(&r.2)));
        let mut ls = s.ls.clone();
        for (who, n) in &self.plus.ls {
            *ls.entry(*who).or_default() += n;
        }
        let held = State {
            teams: &s.teams - &self.minus.teams,
            ms: &s.ms - &self.minus.ms,
            rs: &s.rs - &self.minus.rs,
            ls: BTreeMap::new(),
        };
        let next = State {
            teams: &held.teams | &self.plus.teams,
            ms: &held.ms | &self.plus.ms,
            rs: &held.rs | &self.plus.rs,
            ls,
        };
        let taken = [
            (
                "app::teams.key",
                shared(&held.teams, &self.inserted.teams, &next.teams, |t| t.0),
            ),
            (
                "app::ms.key",
                shared(&held.ms, &self.inserted.ms, &next.ms, |m| m.id),
            ),
            (
                "app::rs.key",
                shared(&held.rs, &self.inserted.rs, &next.rs, |r| r.0),
            ),
        ];
        let taken = taken
            .into_iter()
            .filter_map(|(name, key)| Some(Refusal::Violated(name.to_owned(), Some(key?))));
        let broken = next.broken().into_iter();
        let broken = broken.map(|name| Refusal::Violated(name.to_owned(), None));
        match taken.chain(broken).min() {
            Some(refusal) => Err(refusal),
            None => Ok(next),
        }
    }
}

/// Returns the least key that an inserted row takes from a row held, or that two rows of `next`
/// share.
fn shared<T: Ord>(
    held: &BTreeSet<T>,
    inserted: &BTreeSet<T>,
    next: &BTreeSet<T>,
    key: impl Fn(&T) -> i64,
) -> Option<i64> {
    let mut seen = BTreeSet::new();
    let twice = next.iter().map(&key).filter(|k| !seen.insert(*k));
    let again = held.intersection(inserted).map(&key);
    twice.collect::<Vec<_>>().into_iter().chain(again).min()
}

impl State {
    fn m(&self, id: i64) -> M {
        let m = self.ms.iter().find(|m| m.id == id);
        *m.expect("a reference names a row")
    }

    fn cap(&self, team: i64) -> Option<i64> {
        self.teams.iter().find(|t| t.0 == team).map(|t| t.1)
    }

    /// Returns the row of `Act` of least `w`, which its unique makes one.
    fn least_act(&self) -> Option<M> {
        let acts = self.ms.iter().filter(|m| m.ctor == ACT);
        acts.min_by_key(|m| (m.w, m.id)).copied()
    }

    /// Returns the names of the constraints but the keys that the rows break.
    fn broken(&self) -> Vec<&'static str> {
        let pairs = |same: &dyn Fn(&M, &M) -> bool| {
            (self.ms.iter()).any(|a| self.ms.iter().any(|b| a < b && same(a, b)))
        };
        let names = |k: i64, act: bool| {
            let mut of = self.ms.iter().filter(|m| m.id == k);
            of.any(|m| !act || m.ctor == ACT)
        };
        let over =
            |&(t, cap): &(i64, i64)| self.ms.iter().filter(|m| m.is(ACT, t)).count() as i64 > cap;
        let checks = [
            ("app::full", self.teams.iter().any(over)),
            (
                "app::ms.team",
                self.ms.iter().any(|m| self.cap(m.team).is_none()),
            ),
            (
                "app::ms.unique(w) in Act",
                pairs(&|a, b| (a.ctor, b.ctor) == (ACT, ACT) && a.w == b.w),
            ),
            (
                "app::pair",
                pairs(&|a, b| a.is(IDLE, b.team) && b.ctor == IDLE && a.w == b.w && a.id != b.id),
            ),
            ("app::rs.R.m", self.rs.iter().any(|r| !names(r.1, true))),
            ("app::rs.R.own", self.rs.iter().any(|r| !names(r.2, false))),
        ];
        let broken = checks.into_iter().filter(|c| c.1);
        broken.map(|c| c.0).collect()
    }
}

impl Stmt {
    pub(super) fn text(&self) -> String {
        match self {
            Stmt::Read(r) => r.text(),
            Stmt::Write(w) => w.text(),
        }
    }
}

/// Returns the state after a call of `stmts` on `s` alone, with what the call gets.
pub(super) fn call(s: &State, stmts: &[Stmt]) -> (State, Got) {
    let mut next = s.clone();
    let mut rows = Vec::new();
    for stmt in stmts {
        let done = match stmt {
            Stmt::Read(r) => r.of(&next).map(|r| rows.push(r)),
            Stmt::Write(w) => w.on(&next).map(|n| next = n),
        };
        if let Err(refusal) = done {
            return (s.clone(), Got::Refused(refusal));
        }
    }
    (next, Got::Rows(rows))
}

/// Returns the state after `t` on `s` alone, `None` when a call would have got something else.
fn alone(s: &State, t: &Txn) -> Option<State> {
    let mut now = s.clone();
    for (stmts, got) in &t.calls {
        if *got == Got::Stopped {
            continue;
        }
        let (next, would) = call(&now, stmts);
        if would != *got {
            return None;
        }
        now = next;
    }
    Some(now)
}

/// Returns an order of `txns` that gives each what it got, takes `start` to `end` and puts one
/// answered before another was called before it.
pub(super) fn serial_order(txns: &[Txn], start: &State, end: &State) -> Option<Vec<usize>> {
    fn go(
        txns: &[Txn],
        done: u64,
        s: &State,
        end: &State,
        dead: &mut HashSet<(u64, State)>,
        order: &mut Vec<usize>,
    ) -> bool {
        let left = || (0..txns.len()).filter(|i| done >> i & 1 == 0);
        if left().next().is_none() {
            return s == end;
        }
        if dead.contains(&(done, s.clone())) {
            return false;
        }
        for i in left() {
            if left().any(|j| txns[j].to < txns[i].from) {
                continue;
            }
            if let Some(next) = alone(s, &txns[i]) {
                order.push(txns[i].id);
                if go(txns, done | 1 << i, &next, end, dead, order) {
                    return true;
                }
                order.pop();
            }
        }
        dead.insert((done, s.clone()));
        false
    }
    assert!(txns.len() <= 64, "a set of transactions is one word");
    let mut order = Vec::new();
    go(txns, 0, start, end, &mut HashSet::new(), &mut order).then_some(order)
}
