//! What a checked term reads by inspection as written, through the schema functions it calls.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::{BTreeMap, BTreeSet};

use crate::check::{AggregateTerms, AsSchema, Compiled, Source};
use crate::kernel::{Agg, Kind, Prim, Search, Terms, Tm, Var};
use crate::schema::prelude::ctor;
use crate::schema::{FieldRef, Schema};
use crate::types::{CtorSet, FnId, RelId, RelRef, Ty, TypeId};

/// What some checked terms read by inspection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadSet {
    whole: BTreeSet<RelId>,
    references: BTreeSet<(RelId, Option<CtorSet>)>,
    rows: BTreeSet<TypeId>,
    fields: BTreeMap<FieldRef, Uses>,
    reached: BTreeSet<RelId>,
}

impl ReadSet {
    /// Returns the relations ranged over, or kept whole by an upsert, with every constructor.
    pub fn whole(&self) -> &BTreeSet<RelId> {
        &self.whole
    }

    /// Returns the relations followed by reference, each with the constructors its reference
    /// admits, `None` for every constructor.
    pub fn references(&self) -> &BTreeSet<(RelId, Option<CtorSet>)> {
        &self.references
    }

    /// Returns each declared type a value used whole holds at any depth of its type: a value
    /// returned, compared or held in a value the term builds.
    pub fn rows(&self) -> &BTreeSet<TypeId> {
        &self.rows
    }

    /// Returns each field read, with how its value is used.
    pub fn fields(&self) -> &BTreeMap<FieldRef, Uses> {
        &self.fields
    }

    /// Returns the relations whose rows are reached at all.
    pub fn reached(&self) -> &BTreeSet<RelId> {
        &self.reached
    }

    /// Add every read of `other`.
    pub fn union(&mut self, other: ReadSet) {
        self.whole.extend(other.whole);
        self.references.extend(other.references);
        self.rows.extend(other.rows);
        for (f, u) in other.fields {
            self.fields.entry(f).or_default().union(u);
        }
        self.reached.extend(other.reached);
    }
}

/// How a term uses the value of a field it reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Uses {
    value: bool,
    decides: bool,
    distinguishes: bool,
}

impl Uses {
    /// Returns whether the field's value is used other than to choose between outcomes.
    pub fn value(self) -> bool {
        self.value
    }

    /// Returns whether the field's value chooses between outcomes: it is matched, tested against
    /// a literal, or read by the condition of an `if`.
    pub fn decides(self) -> bool {
        self.decides
    }

    /// Returns whether a choice the field's value makes can go more than one way: a match whose
    /// arms do not all have one body, a literal test or an `if` condition.
    pub fn distinguishes(self) -> bool {
        self.distinguishes
    }

    fn union(&mut self, other: Uses) {
        self.value |= other.value;
        self.decides |= other.decides;
        self.distinguishes |= other.distinguishes;
    }

    fn add(&mut self, used: Use) {
        match used {
            Use::Unused | Use::Evaluated => {}
            Use::Value => self.value = true,
            Use::Decides { distinguishes } => {
                self.decides = true;
                self.distinguishes |= distinguishes;
            }
        }
    }
}

/// How a term's value is used: never evaluated, evaluated and dropped, as it becomes or affects
/// the result, or to choose between outcomes. An unused term reaches the relations it ranges over
/// and reads nothing; a field accessed as a dropped value is held with no use set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Use {
    Unused,
    Evaluated,
    Value,
    Decides { distinguishes: bool },
}

/// A term reached by occurrence: whether its value is used whole, how it is used, and whether it
/// lies within a field of a constructor or record a term builds whose value decides nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Occurrence {
    t: Tm,
    whole: bool,
    used: Use,
    built: bool,
}

/// A body a term reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Callee {
    Function(FnId),
    /// A user-defined aggregate, by position among the schema's aggregates.
    Aggregate(u32),
}

/// How an occurrence is used: whether whole, how, and whether within a field of a product a term
/// builds whose value decides nothing.
type How = (bool, Use, bool);

impl Occurrence {
    fn at(t: Tm, (whole, used, built): How) -> Occurrence {
        Occurrence {
            t,
            whole,
            used,
            built,
        }
    }

    fn how(self) -> How {
        (self.whole, self.used, self.built)
    }
}

/// Returns what `src` reads by inspection, through the functions and user-defined aggregates of
/// the program of `compiled` it calls.
///
/// Preconditions:
/// - `src` is checked against `compiled`.
/// - Every user aggregate the program declares has its init, step, merge and finish checked.
pub fn of(compiled: &Compiled<impl AsSchema>, src: Source<'_>) -> ReadSet {
    let mut reads = ReadSet::default();
    let mut bodies = Bodies {
        schema: compiled.schema(),
        program: compiled.program(),
        judged: BTreeMap::new(),
    };
    reads.occurrences(
        &mut bodies,
        src.terms(),
        [(src.root(), (true, Use::Value, false))],
    );
    reads
}

/// The uses of each parameter of a body, by position, or of every parameter of a user aggregate's
/// parts, as one.
type Params = Vec<BTreeSet<How>>;

/// The bodies a read set follows, with how each one judged with its root used one way uses each
/// of its parameters, `None` while it is being judged.
struct Bodies<'p> {
    schema: &'p Schema,
    program: &'p crate::check::Program,
    judged: BTreeMap<(Callee, How), Option<Params>>,
}

impl ReadSet {
    /// Record the reads of the body `callee`, its root used as `how`, once, and return how it uses
    /// each of its parameters: a function's by position, a user aggregate's deciding uses as one.
    /// Returns `None` for a body being judged and for a function with no body.
    fn callee(&mut self, bodies: &mut Bodies, callee: Callee, how: How) -> Option<Params> {
        if let Some(d) = bodies.judged.get(&(callee, how)) {
            return d.clone();
        }
        bodies.judged.insert((callee, how), None);
        let program = bodies.program;
        let out = match callee {
            Callee::Function(f) => {
                let body = program.function_source(f)?;
                let uses = self.occurrences(bodies, body.terms(), [(body.root(), how)]);
                parameters(body.terms(), body.root())
                    .iter()
                    .map(|p| uses.get(p).cloned().unwrap_or_default())
                    .collect()
            }
            Callee::Aggregate(a) => {
                let AggregateTerms {
                    init,
                    step,
                    merge,
                    finish,
                } = program
                    .aggregates
                    .get(a as usize)
                    .copied()
                    .flatten()
                    .unwrap_or_else(|| {
                        panic!("a checked program holds the parts of aggregate {a}")
                    });
                let roots = [init, step, merge, finish].map(|r| (r, how));
                let uses = self.occurrences(bodies, &program.terms, roots);
                let every: BTreeSet<How> = [step, merge, finish]
                    .into_iter()
                    .flat_map(|p| parameters(&program.terms, p))
                    .flat_map(|p| uses.get(&p).cloned().unwrap_or_default())
                    .filter(|&(_, used, _)| matches!(used, Use::Decides { .. }))
                    .map(|(whole, used, _)| (whole, used, false))
                    .collect();
                vec![every]
            }
        };
        bodies.judged.insert((callee, how), Some(out.clone()));
        Some(out)
    }

    /// Record the reads of every term under `roots`, each root used as given; the value a `let`
    /// binds, evaluated, and, unless it is an alias, again at each occurrence of its variable as
    /// that occurrence is used; each argument of a call, evaluated, and again as the body, its
    /// root used as the call is outside any product, uses its parameter, or, with no body judged,
    /// whole as the call is and deciding whole; and the argument of an application of a function
    /// value again as deciding whole.
    /// Returns how each variable is used where it occurs.
    fn occurrences(
        &mut self,
        bodies: &mut Bodies,
        terms: &Terms,
        roots: impl IntoIterator<Item = (Tm, How)>,
    ) -> BTreeMap<Var, BTreeSet<How>> {
        let schema = bodies.schema;
        let mut seen = BTreeSet::new();
        let mut aliases = BTreeMap::new();
        let mut lets = BTreeMap::new();
        let mut uses: BTreeMap<Var, BTreeSet<How>> = BTreeMap::new();
        let mut renames: BTreeMap<Var, Var> = BTreeMap::new();
        let mut stack: Vec<Occurrence> = roots
            .into_iter()
            .map(|(t, how)| Occurrence::at(t, how))
            .collect();
        while let Some(o) = stack.pop() {
            if seen.insert(o) {
                let live = o.used != Use::Unused;
                if o.whole && live && !matches!(terms.kind(o.t), Kind::Lam(..)) {
                    self.used_whole(schema, terms.ty(o.t), o.used);
                }
                self.reads_of(schema, terms, (o.t, o.used), &mut aliases);
                if let Kind::Let(v, e, _) = terms.kind(o.t)
                    && !binds_alias(terms, *e)
                {
                    lets.insert(*v, *e);
                }
                renamed(terms, o.t, &mut renames);
                if let Kind::Var(v) = terms.kind(o.t) {
                    if let Some(&e) = lets.get(v) {
                        stack.push(Occurrence { t: e, ..o });
                    }
                    let mut v = Some(*v);
                    while let Some(x) = v
                        && live
                        && uses.entry(x).or_default().insert(o.how())
                    {
                        v = renames.get(&x).copied();
                    }
                }
                let any = (
                    true,
                    Use::Decides {
                        distinguishes: true,
                    },
                    false,
                );
                let mut passed: Vec<(Tm, BTreeSet<How>)> = Vec::new();
                if let Kind::App(_, a) = terms.kind(o.t)
                    && live
                {
                    passed.push((*a, BTreeSet::from([any])));
                }
                if let Kind::Call { func, args, .. } = terms.kind(o.t) {
                    let root = (o.whole, o.used, false);
                    match self.callee(bodies, Callee::Function(*func), root) {
                        Some(params) if params.len() == args.len() => {
                            passed.extend(args.iter().copied().zip(params));
                        }
                        _ if live => passed.extend(
                            args.iter()
                                .map(|&a| (a, BTreeSet::from([(true, o.used, o.built), any]))),
                        ),
                        _ => {}
                    }
                }
                if let Kind::Agg {
                    op: Agg::User(a),
                    body,
                    ..
                } = terms.kind(o.t)
                {
                    let parts = (true, if live { Use::Value } else { Use::Unused }, false);
                    match self.callee(bodies, Callee::Aggregate(*a), parts) {
                        Some(every) => passed.extend(every.into_iter().map(|d| (*body, d))),
                        None if live => passed.push((*body, BTreeSet::from([any]))),
                        None => {}
                    }
                }
                for (t, hows) in passed {
                    stack.extend(hows.into_iter().map(|how| Occurrence::at(t, how)));
                }
                stack.extend(operands(terms, o));
            }
        }
        uses
    }

    /// Record that a value of type `ty` is used whole as `used`: each declared type it holds, and,
    /// when it decides, each field of those types.
    fn used_whole(&mut self, schema: &Schema, ty: &Ty, used: Use) {
        let mut defs = BTreeSet::new();
        rows_in(ty, &mut defs);
        if matches!(used, Use::Decides { .. }) {
            for &d in &defs {
                for (f, _) in schema.ty(d).field_refs() {
                    self.fields.entry(f).or_default().add(used);
                }
            }
        }
        self.rows.extend(defs);
    }

    /// Record the reads `t`, its value used as `used`, makes itself. A variable `t` binds to a
    /// field, or to the value matched of one, joins `aliases` with the fields it holds.
    ///
    /// Preconditions: a variable's binder is visited before its occurrences.
    fn reads_of(
        &mut self,
        schema: &Schema,
        terms: &Terms,
        (t, used): (Tm, Use),
        aliases: &mut BTreeMap<Var, BTreeSet<FieldRef>>,
    ) {
        match terms.kind(t) {
            Kind::Rel(r, set) | Kind::Transition(_, r, set) => {
                self.reached.insert(*r);
                if set.as_ref().is_none_or(|s| covers(schema, *r, s)) {
                    self.whole.insert(*r);
                }
            }
            Kind::Deref { key, admits, .. } => {
                if let Ty::Key { rel, .. } = terms.ty(*key) {
                    match declared(schema, *rel) {
                        Some(rel) => {
                            self.reached.insert(rel);
                            let admits = admits.clone().filter(|s| !covers(schema, rel, s));
                            self.references.insert((rel, admits));
                        }
                        None if used != Use::Unused => rows_in(terms.ty(t), &mut self.rows),
                        None => {}
                    }
                }
            }
            Kind::Field(x, name) if !terms.is_transport(t) && used != Use::Unused => {
                for f in stored_field(schema, terms, *x, name) {
                    self.fields.entry(f).or_default().add(used);
                }
            }
            Kind::Var(v) if used != Use::Unused => {
                for &f in aliases.get(v).into_iter().flatten() {
                    self.fields.entry(f).or_default().add(used);
                }
            }
            Kind::Case { scrutinee, arms } => {
                let held = held_fields(schema, terms, *scrutinee, aliases);
                if !held.is_empty() {
                    for &(_, v, _) in arms {
                        aliases.insert(v, held.clone());
                    }
                }
            }
            Kind::Let(v, e, _) => {
                let held = held_fields(schema, terms, *e, aliases);
                if !held.is_empty() {
                    aliases.insert(*v, held);
                }
            }
            Kind::Upsert {
                rel: r,
                old,
                otherwise,
                ..
            } => {
                self.reached.insert(*r);
                if names_row(terms, *otherwise, *old) {
                    self.whole.insert(*r);
                }
            }
            Kind::LetBang(v, write, body) => {
                if let Some(r) = keeping_upsert(terms, *write)
                    && names_row(terms, *body, *v)
                {
                    self.whole.insert(r);
                }
            }
            Kind::Const(..)
            | Kind::Var(..)
            | Kind::Call { .. }
            | Kind::Prim(..)
            | Kind::Record(..)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::If(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(..)
            | Kind::KeyOf(..)
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(..)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Rejects { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {}
        }
    }
}

/// Returns the fields of a stored row that the access of field `name` of `base` reads: the
/// field of `base`'s type, in each constructor its type admits, or, when `base` builds a value,
/// the field its argument for `name` copies through `with`. Returns none for an argument the
/// expression builds itself, whose reads are its own terms'.
fn stored_field(schema: &Schema, terms: &Terms, mut base: Tm, name: &str) -> Vec<FieldRef> {
    let mut name = name.to_owned();
    while let Kind::Ctor { fields, .. } | Kind::Record(fields) = terms.kind(base) {
        let Some(&(_, arg)) = fields.iter().find(|(f, _)| *f == name) else {
            break;
        };
        if let Kind::Field(row, copied) = terms.kind(arg)
            && terms.is_transport(arg)
        {
            (base, name) = (*row, copied.clone());
        } else if copies(terms, arg) {
            break;
        } else {
            return Vec::new();
        }
    }
    let Ty::Data { def, ctors, .. } = terms.ty(base) else {
        return Vec::new();
    };
    let named: Vec<FieldRef> = schema
        .ty(*def)
        .field_refs()
        .filter(|(_, d)| d.name == name)
        .map(|(f, _)| f)
        .collect();
    assert!(
        !named.is_empty(),
        "a checked field access names a field of its base's type: `{name}`"
    );
    let admitted: Vec<FieldRef> = named
        .iter()
        .copied()
        .filter(|f| {
            f.ctor()
                .is_none_or(|c| ctors.as_ref().is_none_or(|cs| cs.contains(&c)))
        })
        .collect();
    if admitted.is_empty() { named } else { admitted }
}

/// Returns the fields of stored rows whose value `t` is or is read through: those of a field
/// access and of its base, those of the key a dereference follows, or those a variable in
/// `aliases` holds.
fn held_fields(
    schema: &Schema,
    terms: &Terms,
    t: Tm,
    aliases: &BTreeMap<Var, BTreeSet<FieldRef>>,
) -> BTreeSet<FieldRef> {
    if let Kind::Var(v) = terms.kind(t) {
        return aliases.get(v).cloned().unwrap_or_default();
    }
    if let Kind::Deref { key, .. } = terms.kind(t) {
        return held_fields(schema, terms, *key, aliases);
    }
    if let Kind::Field(x, name) = terms.kind(t)
        && !terms.is_transport(t)
    {
        let mut out = held_fields(schema, terms, *x, aliases);
        out.extend(stored_field(schema, terms, *x, name));
        return out;
    }
    BTreeSet::new()
}

/// Returns whether `t` holds a field `with` copies.
fn copies(terms: &Terms, t: Tm) -> bool {
    terms.search(t, |s| {
        if terms.is_transport(s) {
            Search::Found
        } else {
            Search::Into(terms.children(s))
        }
    })
}

/// Returns the relation of the upsert `t` when its conflict branch can leave the stored row in its
/// result.
fn keeping_upsert(terms: &Terms, t: Tm) -> Option<RelId> {
    match terms.kind(t) {
        Kind::Rejects { insert, .. } => keeping_upsert(terms, *insert),
        Kind::Upsert {
            rel,
            old,
            otherwise,
            ..
        } => (!terms.replaces(*otherwise, *old)).then_some(*rel),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Record(..)
        | Kind::Field(..)
        | Kind::Ctor { .. }
        | Kind::Case { .. }
        | Kind::If(..)
        | Kind::Let(..)
        | Kind::Lam(..)
        | Kind::App(..)
        | Kind::Call { .. }
        | Kind::Caller
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Deref { .. }
        | Kind::Tag(..)
        | Kind::Try(..)
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::Restrict(..)
        | Kind::EmptySet
        | Kind::Singleton(..)
        | Kind::Union(..)
        | Kind::For(..)
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Top { .. }
        | Kind::Fix(..)
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Only(..)
        | Kind::At { .. }
        | Kind::Present { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::LetBang(..)
        | Kind::Block(..)
        | Kind::Transact(..) => None,
    }
}

/// Returns whether `t` names `row` anywhere.
fn names_row(terms: &Terms, t: Tm, row: Var) -> bool {
    terms.search(t, |s| {
        if matches!(terms.kind(s), Kind::Var(v) if *v == row) {
            Search::Found
        } else {
            Search::Into(terms.children(s))
        }
    })
}

/// Returns the relation `rel` names in `schema`: a relation a later operator adds once it is
/// declared under its name, else `None`.
fn declared(schema: &Schema, rel: RelRef) -> Option<RelId> {
    match rel {
        RelRef::Declared(id) => Some(id),
        RelRef::Ahead(a) => {
            let (module, name) = schema.ahead_relation(a);
            let at = schema
                .relations
                .iter()
                .position(|r| r.module == module && r.name == name)?;
            Some(RelId(u32::try_from(at).expect("fewer than 2^32 relations")))
        }
    }
}

/// Returns whether `e` is a variable or a stored field's access through field accesses and
/// dereferences of a variable, whose fields a variable bound to it uses at each of its
/// occurrences.
fn binds_alias(terms: &Terms, e: Tm) -> bool {
    if let Kind::Deref { key, .. } = terms.kind(e) {
        return binds_alias(terms, *key);
    }
    if let Kind::Field(x, _) = terms.kind(e) {
        return !terms.is_transport(e) && binds_alias(terms, *x);
    }
    matches!(terms.kind(e), Kind::Var(..))
}

/// Returns whether `set` holds every constructor of `r`.
fn covers(schema: &Schema, r: RelId, set: &CtorSet) -> bool {
    let n = schema.ty(schema.relation(r).elem_def).ctors().len();
    let n = u32::try_from(n).expect("a sum has fewer than 2^32 constructors");
    (0..n).all(|c| set.contains(&c))
}

/// Returns each child of `t` with whether its value is used whole, given whether the value of `t`
/// is, and how it is used, given how the value of `t` is. An operand of a union is used whole, its
/// duplicates removed by comparing values whole. The children of a `for` are the sources and the
/// innermost body of the chain of `for`s each the body of the one before, the body used whole when
/// it can yield an element other than the value of a variable of the chain. Any other child whose
/// value becomes part of the
/// value of `t` is used as `t` is; one only read in part, bound to a variable whose occurrences
/// are judged, ranged over, tested for emptiness or written is not; any other is. The condition
/// of an `if`, the scrutinee of a `match` and each operand of an equality with a constant
/// decide, except within a field of a constructor or record a term builds whose value decides
/// nothing, where the choice is of that field's value and they are used as values. A branch of an
/// `if` on a constructor built in place, or an arm of a `match` on one, that evaluation does not
/// take is unused. The value a `let` binds and each argument of a call are evaluated, not whole;
/// their other uses are those of the variable's occurrences and of the body's parameter. Every
/// child of an unused term is unused. Any other child is used as `t` is.
fn operands(terms: &Terms, o: Occurrence) -> Vec<Occurrence> {
    let Occurrence {
        t,
        whole,
        used,
        built,
    } = o;
    let kind = terms.kind(t);
    if used == Use::Unused {
        return kind
            .children()
            .into_iter()
            .map(|c| Occurrence::at(c, (false, Use::Unused, false)))
            .collect();
    }
    let built = !matches!(used, Use::Decides { .. })
        && (built || matches!(kind, Kind::Ctor { .. } | Kind::Record(..)));
    let decides = |distinguishes| {
        if built {
            Use::Value
        } else {
            Use::Decides { distinguishes }
        }
    };
    let tests = decides(true);
    let all = |whole: bool| {
        kind.children()
            .into_iter()
            .map(|c| (c, whole, used))
            .collect()
    };
    let with = |cs: Vec<(Tm, bool)>| cs.into_iter().map(|(c, w)| (c, w, used)).collect();
    let children: Vec<(Tm, bool, Use)> = match kind {
        Kind::Field(..)
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Tag(..)
        | Kind::Deref { .. }
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Rejects { .. } => all(false),
        Kind::Singleton(..)
        | Kind::Restrict(..)
        | Kind::Only(..)
        | Kind::Try(..)
        | Kind::Lam(..)
        | Kind::Transact(..) => all(whole),
        Kind::If(c, a, b) => vec![
            (*c, true, tests),
            (*a, whole, taken(terms, *c, ctor::TRUE, used)),
            (*b, whole, taken(terms, *c, ctor::FALSE, used)),
        ],
        Kind::Call { args, .. } => args.iter().map(|&a| (a, false, Use::Evaluated)).collect(),
        Kind::Prim(Prim::Eq, xs)
            if xs.iter().any(|&x| matches!(terms.kind(x), Kind::Const(..))) =>
        {
            xs.iter().map(|&x| (x, true, tests)).collect()
        }
        Kind::Let(_, e, body) => vec![(*e, false, Use::Evaluated), (*body, whole, used)],
        Kind::For(x, e, body) => {
            let (mut vars, mut out, mut body) = (vec![*x], vec![(*e, false)], *body);
            while let Kind::For(y, e, b) = terms.kind(body) {
                vars.push(*y);
                out.push((*e, false));
                body = *b;
            }
            out.push((body, whole || !yields_only(terms, body, &vars)));
            with(out)
        }
        Kind::LetBang(_, e, body) => with(vec![(*e, false), (*body, whole)]),
        Kind::Block(w, body) => with(vec![(*w, true), (*body, whole)]),
        Kind::At { point, body, .. } => with(vec![(*point, true), (*body, whole)]),
        Kind::Case { scrutinee, arms } => {
            let matched = decides(arms.iter().any(|&(_, _, b)| b != arms[0].2));
            let mut out = vec![(
                *scrutinee,
                !arms_bind_rows(terms, *scrutinee, arms),
                matched,
            )];
            out.extend(
                arms.iter()
                    .map(|&(c, _, b)| (b, whole, taken(terms, *scrutinee, c, used))),
            );
            out
        }
        Kind::Fix(binds, body) => {
            let mut out: Vec<(Tm, bool)> = binds.iter().map(|&(_, e)| (e, false)).collect();
            out.push((*body, whole));
            with(out)
        }
        Kind::Agg { source, body, .. } => with(vec![(*source, false), (*body, true)]),
        Kind::Group { source, by, .. } => with(vec![(*source, false), (*by, true)]),
        Kind::Top {
            count,
            keys,
            source,
            ..
        } => {
            let mut out = vec![(*count, true), (*source, false)];
            out.extend(keys.iter().map(|&(k, _)| (k, true)));
            with(out)
        }
        Kind::Present {
            source,
            keys,
            take,
            after,
            ..
        } => {
            let mut out = vec![(*source, false)];
            out.extend(keys.iter().map(|&(k, _)| (k, true)));
            out.extend(take.iter().chain(after).map(|&c| (c, true)));
            with(out)
        }
        Kind::Upsert {
            rows, otherwise, ..
        } => with(vec![(*rows, false), (*otherwise, true)]),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Record(..)
        | Kind::Ctor { .. }
        | Kind::App(..)
        | Kind::Caller
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::EmptySet
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::Union(..) => all(true),
    };
    children
        .into_iter()
        .map(|(t, whole, used)| Occurrence {
            t,
            whole,
            used,
            built,
        })
        .collect()
}

/// Returns how the branch of constructor `ctor` of a choice on `t` is used: as `used`, unused
/// when `t` builds a value of another constructor in place.
fn taken(terms: &Terms, t: Tm, ctor: u32, used: Use) -> Use {
    if let Kind::Ctor { ctor: built, .. } = terms.kind(t)
        && *built != ctor
    {
        Use::Unused
    } else {
        used
    }
}

/// Add to `renames` each variable `t` binds to the value of another variable, with that variable:
/// a `let` of a variable, and the variable of each arm of a `match` on one.
fn renamed(terms: &Terms, t: Tm, renames: &mut BTreeMap<Var, Var>) {
    let var = |e: Tm| {
        if let Kind::Var(w) = terms.kind(e) {
            Some(*w)
        } else {
            None
        }
    };
    if let Kind::Let(v, e, _) = terms.kind(t)
        && let Some(w) = var(*e)
    {
        renames.insert(*v, w);
    }
    if let Kind::Case { scrutinee, arms } = terms.kind(t)
        && let Some(w) = var(*scrutinee)
    {
        for &(_, v, _) in arms {
            renames.insert(v, w);
        }
    }
}

/// Returns the variables of the abstractions `t` is a chain of, outermost first.
fn parameters(terms: &Terms, mut t: Tm) -> Vec<Var> {
    let mut out = Vec::new();
    while let Kind::Lam(x, body) = terms.kind(t) {
        out.push(*x);
        t = *body;
    }
    out
}

/// Returns whether every element the set `t` yields is the value of one of `xs`.
fn yields_only(terms: &Terms, t: Tm, xs: &[Var]) -> bool {
    match terms.kind(t) {
        Kind::Singleton(e) => matches!(terms.kind(*e), Kind::Var(v) if xs.contains(v)),
        Kind::EmptySet => true,
        Kind::Union(a, b) | Kind::If(_, a, b) => {
            yields_only(terms, *a, xs) && yields_only(terms, *b, xs)
        }
        Kind::Case { arms, .. } => arms.iter().all(|&(_, _, b)| yields_only(terms, b, xs)),
        Kind::Let(_, _, b) | Kind::Restrict(b, _) => yields_only(terms, *b, xs),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Record(..)
        | Kind::Field(..)
        | Kind::Ctor { .. }
        | Kind::Lam(..)
        | Kind::App(..)
        | Kind::Call { .. }
        | Kind::Caller
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Deref { .. }
        | Kind::Tag(..)
        | Kind::Try(..)
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::For(..)
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Top { .. }
        | Kind::Fix(..)
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Only(..)
        | Kind::At { .. }
        | Kind::Present { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Upsert { .. }
        | Kind::Rejects { .. }
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::LetBang(..)
        | Kind::Block(..)
        | Kind::Transact(..) => false,
    }
}

/// Returns whether every arm of a `match` on `scrutinee` binds a row of the scrutinee's type, so
/// the arms' uses of their variables are what reads it.
fn arms_bind_rows(terms: &Terms, scrutinee: Tm, arms: &[(u32, Var, Tm)]) -> bool {
    let Ty::Data { def, .. } = terms.ty(scrutinee) else {
        return true;
    };
    arms.iter()
        .all(|&(_, v, _)| matches!(&terms.var_info(v).ty, Ty::Data { def: d, .. } if d == def))
}

/// Add every declared type a value of `ty` holds at any depth, through no reference.
fn rows_in(ty: &Ty, out: &mut BTreeSet<TypeId>) {
    match ty {
        Ty::Data { def, args, .. } => {
            out.insert(*def);
            for a in args {
                rows_in(a, out);
            }
        }
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => rows_in(t, out),
        Ty::Group(k, v) | Ty::Fn(k, v) => {
            rows_in(k, out);
            rows_in(v, out);
        }
        Ty::Record(fs) => fs.iter().for_each(|(_, t)| rows_in(t, out)),
        Ty::Sum { ctors, .. } => ctors
            .iter()
            .flat_map(|(_, fs)| fs)
            .for_each(|(_, t)| rows_in(t, out)),
        Ty::Base(_) | Ty::Param(_) | Ty::Key { .. } | Ty::Unit | Ty::Change => {}
    }
}
