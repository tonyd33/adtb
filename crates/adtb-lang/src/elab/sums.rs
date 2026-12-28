use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;

use super::*;
use crate::ast::{AdhocItem, BlockItem, Expr, ExprKind, LetValue, TransactBlock};
use crate::limit::{self, Pass};
use crate::schema::{sum_sel, sum_selected};
use crate::types::{Ctors, Fields, OpenSum, Place, SumClass};

/// The anonymous sums of the statement being checked, and the type of each place that holds one,
/// inferred before any term of the statement is built.
///
/// While `inferring`, a type names an open sum by its class and the constructors it admits, whose
/// fields only the class has, and is [`Ty::unknown`] where nothing is known yet. No type a term is built
/// at does either.
#[derive(Default)]
pub(super) struct Sums {
    inferring: bool,
    classes: Vec<Class>,
    slots: HashMap<Slot, Ty>,
    /// The constructors of each class whose sum was written out once no class changes.
    closed: RefCell<HashMap<SumClass, Ctors>>,
    /// What the walk read of a class that more constructors may change, by where the text reads
    /// it: the class and how many constructors it had.
    read: BTreeMap<u32, (SumClass, usize)>,
    /// The refusal of a join that makes a sum hold itself or too large.
    refused: Option<Diag>,
}

/// A place whose type is inferred, by where it starts in the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Slot {
    /// The name of an anonymous constructor being built.
    Ctor(u32),
    /// The name of a field of a record literal.
    Field(u32),
    /// The type argument of a call at this position.
    Arg(u32, usize),
    /// An expression that takes its type from a value it is joined with.
    Beside(u32),
}

/// How deep a walk over types in one another goes, and where the text is refused past it.
#[derive(Clone, Copy)]
struct Limits {
    levels: u32,
    span: Span,
}

impl Limits {
    fn at(span: Span) -> Limits {
        Limits {
            levels: MAX_TYPE_HEIGHT,
            span,
        }
    }

    /// Returns the limits of the types one level down.
    fn below(self) -> R<Limits> {
        let levels = self.levels.checked_sub(1);
        let levels = levels.ok_or_else(|| too_large(self.span))?;
        Ok(Limits { levels, ..self })
    }

    fn charge(self, n: usize) -> R<()> {
        limit::charge(Pass::Check, n).map_err(|s| s.at(self.span))
    }
}

struct Class {
    /// The class this one was united into, itself when none.
    root: SumClass,
    /// The classes united into this one, itself included.
    members: Vec<SumClass>,
    /// Each constructor, by name, with where it was first written.
    ctors: BTreeMap<String, (Place, Fields)>,
    /// The classes the fields of the constructors hold.
    holds: BTreeSet<SumClass>,
    /// Whether a field of some class holds this one.
    inner: bool,
    /// Whether the class is a sum written in a type, to which no join adds a constructor.
    fixed: bool,
    /// Whether two types that must be equal hold the sum at different constructors, so that a
    /// field holds it at every one.
    whole: bool,
}

/// Returns the open sum of `class` at the constructors `names`.
fn form(class: SumClass, names: &[&str], equal: bool) -> Ty {
    Ty::Open(OpenSum {
        class,
        names: names.iter().map(|n| (*n).to_owned()).collect(),
        equal,
    })
}

impl Class {
    fn new(root: SumClass, ctors: &Ctors, fixed: bool) -> Class {
        let mut holds = BTreeSet::new();
        for (_, t) in ctors.iter().flat_map(|(_, fs)| fs) {
            classes_in(t, &mut holds);
        }
        Class {
            root,
            members: vec![root],
            ctors: (ctors.placed())
                .map(|(place, (name, fields))| (name, (place, fields)))
                .collect(),
            holds,
            inner: false,
            fixed,
            whole: false,
        }
    }

    fn names(&self) -> Vec<&str> {
        self.ctors.keys().map(String::as_str).collect()
    }

    fn fields(&self, name: &str) -> Option<&Fields> {
        self.ctors.get(name).map(|(_, fields)| fields)
    }

    /// Returns the constructors, with the fields `f` gives in place of their own.
    fn written<E>(&self, mut f: impl FnMut(&Fields) -> Result<Fields, E>) -> Result<Ctors, E> {
        let ctors = (self.ctors.iter())
            .map(|(name, (place, fields))| Ok((*place, (name.clone(), f(fields)?))));
        Ok(Ctors::at_places(ctors.collect::<Result<Vec<_>, E>>()?))
    }

    /// Returns how many nodes the constructors and their fields have.
    fn nodes(&self) -> usize {
        let fields = self.ctors.values().flat_map(|(_, fs)| fs);
        self.ctors.len() + fields.map(|(_, t)| t.nodes()).sum::<usize>()
    }
}

/// Add to `out` each class whose sum `ty` holds.
fn classes_in(ty: &Ty, out: &mut BTreeSet<SumClass>) {
    match ty {
        Ty::Open(open) if open.class != SumClass::UNKNOWN => {
            out.insert(open.class);
        }
        _ => ty.children().iter().for_each(|t| classes_in(t, out)),
    }
}

fn same_names(a: &Fields, b: &Fields) -> bool {
    a.iter().map(|(n, _)| n).eq(b.iter().map(|(n, _)| n))
}

impl Sums {
    pub(super) fn inferring(&self) -> bool {
        self.inferring
    }

    fn open(&mut self, ctors: &Ctors, fixed: bool) -> SumClass {
        let c = SumClass::new(self.classes.len() as u32);
        let class = Class::new(c, ctors, fixed);
        let holds = class.holds.clone();
        self.classes.push(class);
        self.hold(c, holds);
        c
    }

    fn root(&self, c: SumClass) -> SumClass {
        self.classes[c.index()].root
    }

    /// Returns the class of `ty`, `None` for a type that is no open sum or is unknown.
    fn class(&self, ty: &Ty) -> Option<&Class> {
        match ty {
            Ty::Open(open) if open.class != SumClass::UNKNOWN => {
                Some(&self.classes[self.root(open.class).index()])
            }
            _ => None,
        }
    }

    /// Returns `ty` with each open sum named by the class it was united into.
    fn rooted(&self, ty: &Ty) -> Ty {
        match (ty, self.class(ty)) {
            (Ty::Open(open), Some(class)) => Ty::Open(OpenSum {
                class: class.root,
                ..open.clone()
            }),
            _ => ty.map(|t| self.rooted(t)),
        }
    }

    /// Returns the names of the constructors a value of the sum `ty` may have, every one of its
    /// class where it is of the whole sum, and none for another type.
    fn names_of<'t>(&'t self, ty: &'t Ty) -> Vec<&'t str> {
        match (ty, self.class(ty)) {
            (Ty::Open(open), Some(class)) if open.equal && class.whole => class.names(),
            (Ty::Open(open), _) => open.names.iter().map(String::as_str).collect(),
            (Ty::Sum { ctors, sel }, _) => sum_selected(ctors, sel),
            _ => Vec::new(),
        }
    }

    /// Returns `ty` with each open sum written out with the constructors of its class and their
    /// fields, no class left in it. Fail where it goes past `limits` or the spend of the text
    /// runs out, and with no refusal where part of it is unknown.
    fn closed(&self, ty: &Ty, limits: Limits) -> Result<Ty, Option<Diag>> {
        let Ty::Open(open) = ty else {
            if !mentions_open(ty) {
                return Ok(ty.clone());
            }
            let below = limits.below()?;
            return ty.try_map(|t| self.closed(t, below));
        };
        let class = self.class(ty).ok_or(None)?;
        let written = self.closed.borrow().get(&class.root).cloned();
        let into = match written {
            Some(into) => into,
            None => {
                limits.charge(class.nodes())?;
                let below = limits.below()?;
                let into = class.written(|fs| fs.try_map(|t| self.closed(&equal_at(t), below)))?;
                if !self.inferring {
                    let of = (class.root, into.clone());
                    self.closed.borrow_mut().extend([of]);
                }
                into
            }
        };
        limits.charge(1 + open.names.len())?;
        Ok(Ty::Sum {
            sel: sum_sel(&into, &self.names_of(ty)),
            ctors: into,
        })
    }

    /// Returns the type found for the place `at`, `None` when the inference found none.
    fn found(&self, at: Slot, span: Span) -> R<Option<Ty>> {
        let Some(ty) = self.slots.get(&at) else {
            return Ok(None);
        };
        match self.closed(ty, Limits::at(span)) {
            Ok(ty) if mentions_open(&ty) => Err(Diag::internal(
                span,
                "an inferred type holds a sum still being inferred",
            )),
            Ok(ty) => Ok(Some(ty)),
            Err(None) => Ok(None),
            Err(Some(d)) => Err(d),
        }
    }
}

impl Sums {
    /// Record that a field of class `c` holds each of `held`. Returns whether it held one of them
    /// not at all.
    fn hold(&mut self, c: SumClass, held: BTreeSet<SumClass>) -> bool {
        let mut more = false;
        for k in held {
            let k = self.root(k);
            self.classes[k.index()].inner = true;
            more |= self.classes[c.index()].holds.insert(k);
        }
        more
    }

    /// Give constructor `name` of class `c` the `fields` it was found to have. Returns whether
    /// they hold a class it did not.
    fn give_fields(&mut self, c: SumClass, name: &str, fields: Fields) -> bool {
        let mut held = BTreeSet::new();
        for (_, t) in &fields {
            classes_in(t, &mut held);
        }
        if let Some((_, had)) = self.classes[c.index()].ctors.get_mut(name) {
            *had = fields;
        }
        self.hold(c, held)
    }

    /// Returns whether a sum of a class of `from` is one of class `c` or holds one.
    fn reaches(&self, from: &BTreeSet<SumClass>, c: SumClass, span: Span) -> R<bool> {
        let (mut seen, mut todo) = (BTreeSet::new(), Vec::from_iter(from.clone()));
        while let Some(k) = todo.pop() {
            Limits::at(span).charge(1)?;
            let k = self.root(k);
            if k == c {
                return Ok(true);
            }
            if seen.insert(k) {
                todo.extend(&self.classes[k.index()].holds);
            }
        }
        Ok(false)
    }
}

impl<'a> Checker<'a> {
    /// Returns whether `item` may build an anonymous sum.
    pub(super) fn builds_sums(&self, item: &AdhocItem) -> bool {
        let mut names = BTreeSet::new();
        each_item_expr(item, &mut |e| {
            if let ExprKind::Ctor {
                path, ctor: None, ..
            } = &e.kind
                && path.module.is_none()
            {
                names.insert(path.name.text.as_str());
            }
        });
        names.iter().any(|n| self.ctors_named(n).is_empty())
    }

    /// Returns the sums of `item`, found by a walk over it that builds no term. The walk runs
    /// again while a class has gained a constructor since it was read. Each turn but the last so
    /// adds one to the classes, which only grow.
    pub(super) fn inferred(&self, item: &AdhocItem) -> R<Sums> {
        let mut sums = Sums {
            inferring: true,
            ..Sums::default()
        };
        loop {
            limit::charge(Pass::Check, 1 + sums.slots.len()).map_err(|s| s.at(Span::default()))?;
            let mut walk = self.walking(std::mem::take(&mut sums));
            let walked = walk.adhoc_item_open(item);
            sums = walk.sums;
            match (sums.refused.take(), walked) {
                (Some(d), _) => return Err(d),
                (None, Err(d)) if d.kind == DiagKind::Spent => return Err(d),
                _ => {}
            }
            let mut again = false;
            for (c, had) in std::mem::take(&mut sums.read).into_values() {
                again |= sums.classes[sums.root(c).index()].ctors.len() > had;
            }
            if !again {
                sums.inferring = false;
                return Ok(sums);
            }
        }
    }

    /// Returns a checker of the same text that infers `sums` and builds no term.
    fn walking(&self, sums: Sums) -> Checker<'a> {
        let mut walk = Checker::with_rows(
            self.schema,
            self.vis.clone(),
            self.ctx,
            self.fn_rows.clone(),
        );
        walk.volatile = self.volatile.clone();
        walk.program = self.program;
        walk.bundles = self.bundles;
        walk.pasts = self.pasts;
        walk.hidden = self.hidden.clone();
        walk.sums = sums;
        for (name, (_, ty)) in &self.params {
            let v = walk.terms.var(name, ty.clone());
            walk.params.insert(name.clone(), (v, ty.clone()));
        }
        walk
    }

    /// Returns an expression of type `ty` of which the walk that infers sums knows no more.
    pub(super) fn untyped(&mut self, ty: Ty) -> Out {
        let tm = self.b().unreachable(ty.clone());
        Out::of(tm, ty)
    }

    /// Returns `out`, or while sums are inferred an expression of type `ty` in place of a refusal,
    /// which the checker that builds the terms meets itself.
    pub(super) fn or_untyped(&mut self, out: R<Out>, scopes: usize, ty: impl Fn() -> Ty) -> R<Out> {
        match out {
            Err(d)
                if self.sums.inferring
                    && self.sums.refused.is_none()
                    && d.kind != DiagKind::Spent =>
            {
                self.scope.close_to(scopes);
                Ok(self.untyped(ty()))
            }
            out => out,
        }
    }

    /// Returns `ty`, an open sum with the fields its class holds of every constructor.
    pub(super) fn opened<'t>(&self, ty: &'t Ty) -> Cow<'t, Ty> {
        let Some(class) = self.sums.class(ty) else {
            return Cow::Borrowed(ty);
        };
        spend_later(class.nodes());
        let Ok(ctors) = class.written(|fs| Ok::<_, std::convert::Infallible>(fs.map(equal_at)));
        Cow::Owned(Ty::Sum { ctors, sel: None })
    }

    /// Returns the row type of `ty` at the constructors `set` of `opened`, what [`Checker::opened`]
    /// gives of it.
    pub(super) fn row_of(&self, ty: &Ty, opened: &Ty, set: CtorSet) -> Ty {
        match (ty, opened) {
            (Ty::Open(open), Ty::Sum { ctors, .. }) => {
                form(open.class, &sum_selected(ctors, &Some(set)), false)
            }
            _ => restrict(self.schema, ty, set),
        }
    }

    /// Returns the fields every value of the open sum `ty` has, each at the type one constructor
    /// gives it, and `None` for another type.
    pub(super) fn open_fields(&self, ty: &Ty) -> Option<Vec<(String, Ty)>> {
        let class = self.sums.class(ty)?;
        let names = self.sums.names_of(ty);
        spend_later(names.len());
        let mut held = names.iter().filter_map(|name| class.fields(name));
        let mut fields = held.next()?.map(equal_at).to_vec();
        for other in held {
            fields.retain(|(name, _)| other.iter().any(|(n, _)| n == name));
        }
        Some(fields)
    }

    /// Returns `ty` as it stands, each open sum written out, `None` where it cannot be.
    pub(super) fn so_far(&self, ty: &Ty) -> Option<Ty> {
        self.sums.closed(ty, Limits::at(Span::default())).ok()
    }

    /// Record that the text reads constructor `name` of `ty` at `span`, where the open sum `ty` has
    /// none yet. No other read is changed by a later join: a type names its class and is written
    /// out when the walks are done.
    pub(super) fn reads_ctor(&mut self, ty: &Ty, name: &str, span: Span) {
        if let Some(Class { root, ctors, .. }) = self.sums.class(ty)
            && !ctors.contains_key(name)
        {
            let read = (*root, ctors.len());
            self.sums.read.insert(span.start, read);
        }
    }

    /// Returns the type of the place `at`, which holds a value of type `ty`: the one inferred for
    /// it, joined with `ty` while sums are inferred, and `ty` where none was inferred.
    pub(super) fn slot(&mut self, at: Slot, ty: &Ty, span: Span) -> R<Ty> {
        if !self.sums.inferring {
            let Some(found) = self.sums.found(at, span)? else {
                return Ok(ty.clone());
            };
            self.holds(&found, ty, span)?;
            return Ok(found);
        }
        if !mentions_open(ty) {
            return Ok(ty.clone());
        }
        let mut ty = match at {
            Slot::Field(_) | Slot::Arg(..) => equal_at(ty),
            Slot::Ctor(_) | Slot::Beside(_) => ty.clone(),
        };
        if let Some(had) = self.sums.slots.get(&at).cloned() {
            ty = self.unite(&had, &ty, false, span)?;
        }
        self.sums.slots.insert(at, ty.clone());
        Ok(ty)
    }

    /// Returns the type of the anonymous constructor `name`, written at `at` with `fields`.
    pub(super) fn anon_sum(&mut self, name: &str, fields: Fields, at: Slot, span: Span) -> R<Ty> {
        let alone = Ctors::placed_at([(span.start, (name.to_owned(), fields))]);
        if !self.sums.inferring {
            let Some(found) = self.sums.found(at, span)? else {
                return Ok(Ty::Sum {
                    ctors: alone,
                    sel: None,
                });
            };
            if let (Ty::Sum { ctors, .. }, Some(given)) = (&found, alone.named(name))
                && let Some(slots) = ctors.named(name)
            {
                for ((_, slot), (_, ty)) in slots.iter().zip(given) {
                    self.holds(slot, ty, span)?;
                }
            }
            return Ok(found);
        }
        let had = self.sums.slots.get(&at).and_then(|t| self.sums.class(t));
        if let Some(c) = had.map(|class| class.root) {
            // The same expression read again, where the types it reads may have widened.
            let had = self.sums.classes[c.index()].fields(name).cloned();
            if let (Some(had), Some(now)) = (had, alone.named(name)) {
                let fields = self.unite_fields(&had, now, span)?;
                if self.sums.give_fields(c, name, fields) {
                    self.ends(c, span)?;
                }
            }
            return Ok(form(c, &[name], false));
        }
        let ty = form(self.sums.open(&alone, false), &[name], false);
        self.sums.slots.insert(at, ty.clone());
        Ok(ty)
    }

    /// Fail, as a defect of the walk that infers sums, where the type `found` for a place is
    /// narrower than `ty`, that of a value it holds. Two types with no join are of an ill typed
    /// text, which the check that places the value refuses.
    fn holds(&self, found: &Ty, ty: &Ty, span: Span) -> R<()> {
        if subtype(self.schema, ty, found) || join(self.schema, ty, found).is_none() {
            return Ok(());
        }
        let (found, ty) = (self.show(found), self.show(ty));
        let why = format!("the sums inferred give {found} to a place that holds {ty}");
        Err(Diag::internal(span, why))
    }

    pub(super) fn subtype(&self, a: &Ty, b: &Ty) -> bool {
        self.sums.inferring || subtype(self.schema, a, b)
    }

    /// Returns whether `next`, a join of `had`, is above it.
    pub(super) fn widens(&self, had: &Ty, next: &Ty) -> bool {
        if !self.sums.inferring {
            return !subtype(self.schema, next, had);
        }
        self.sums.rooted(had) != self.sums.rooted(next)
    }

    /// Returns the join of `a` and `b`, where one exists. While sums are inferred, unites the sums
    /// the two hold at each place they share, and gives `a` where the two have no join.
    pub(super) fn join(&mut self, a: &Ty, b: &Ty, span: Span) -> R<Option<Ty>> {
        if self.sums.inferring {
            return self.unite(a, b, false, span).map(Some);
        }
        Ok(join(self.schema, a, b))
    }

    /// Unite the sums `a` and `b` hold at each place they share, the two being equal in the end
    /// where `equal`. Returns their join, `a` where they have none.
    pub(super) fn unite(&mut self, a: &Ty, b: &Ty, equal: bool, span: Span) -> R<Ty> {
        limit::charge(Pass::Check, 1).map_err(|s| s.at(span))?;
        if b.is_unknown() {
            return Ok(a.clone());
        }
        if a.is_unknown() {
            return Ok(b.clone());
        }
        if !mentions_open(a) && !mentions_open(b) {
            return Ok(join(self.schema, a, b).unwrap_or_else(|| a.clone()));
        }
        let boxed = |t: R<Ty>| t.map(Box::new);
        Ok(match (a, b) {
            (Ty::Open(_) | Ty::Sum { .. }, Ty::Open(_) | Ty::Sum { .. }) => {
                let Some(c) = self.unite_classes(a, b, span)? else {
                    return Ok(a.clone());
                };
                let (xs, mut names) = (self.sums.names_of(a), self.sums.names_of(b));
                let differ = names != xs;
                names.extend(xs);
                names.sort_unstable();
                names.dedup();
                spend_later(names.len());
                let joined = form(c, &names, equal || is_equal(a) || is_equal(b));
                self.sums.classes[c.index()].whole |= equal && differ;
                joined
            }
            (Ty::NonEmpty(x), Ty::NonEmpty(y)) => {
                Ty::NonEmpty(boxed(self.unite(x, y, equal, span))?)
            }
            (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => {
                Ty::Set(boxed(self.unite(x, y, equal, span))?)
            }
            (Ty::Tag(x), Ty::Tag(y)) => Ty::Tag(boxed(self.unite(x, y, true, span))?),
            (Ty::Group(k, x), Ty::Group(l, y)) => Ty::Group(
                boxed(self.unite(k, l, equal, span))?,
                boxed(self.unite(x, y, equal, span))?,
            ),
            (Ty::Fn(p, x), Ty::Fn(q, y)) => Ty::Fn(
                boxed(self.unite(p, q, true, span))?,
                boxed(self.unite(x, y, equal, span))?,
            ),
            (Ty::Record(x), Ty::Record(y)) if same_names(x, y) => {
                Ty::Record(self.unite_fields(x, y, span)?)
            }
            (
                Ty::Data {
                    def,
                    args: xs,
                    ctors: s,
                },
                Ty::Data {
                    def: d,
                    args: ys,
                    ctors: t,
                },
            ) if def == d => {
                let args = (xs.iter().zip(ys)).map(|(x, y)| self.unite(x, y, equal, span));
                let args = args.collect::<R<Vec<_>>>()?;
                let ctors = match (s, t) {
                    (Some(s), Some(t)) => {
                        let mut both: CtorSet = s.iter().chain(t).copied().collect();
                        both.sort_unstable();
                        both.dedup();
                        self.schema.normalize_ctors(*def, both)
                    }
                    _ => None,
                };
                Ty::Data {
                    def: *def,
                    args,
                    ctors,
                }
            }
            _ => a.clone(),
        })
    }

    /// Returns whether one sum may hold the constructors of `a` and `b`: a sum written in a type
    /// gains none, and each field of a constructor both have can be of one type. Fail where the two
    /// go past `limits`. `seen` holds the pairs already asked.
    fn one_sum(
        &self,
        a: &Class,
        b: &Class,
        seen: &mut BTreeSet<(SumClass, SumClass)>,
        limits: Limits,
    ) -> R<bool> {
        let open = [a.root, b.root].iter().all(|c| *c != SumClass::UNKNOWN);
        if open && (a.root == b.root || !seen.insert((a.root, b.root))) {
            return Ok(true);
        }
        let (few, many) = if a.ctors.len() < b.ctors.len() {
            (a, b)
        } else {
            (b, a)
        };
        limits.charge(few.ctors.len())?;
        let shared = few.ctors.keys().filter(|c| many.ctors.contains_key(*c));
        let shared = shared.count();
        if few.fixed && shared < many.ctors.len() || many.fixed && shared < few.ctors.len() {
            return Ok(false);
        }
        for (name, (_, fs)) in &few.ctors {
            let Some(gs) = many.fields(name) else {
                continue;
            };
            if !same_names(fs, gs) {
                return Ok(false);
            }
            for ((_, x), (_, y)) in fs.iter().zip(gs) {
                if !self.one_type(x, y, seen, limits.below()?)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Returns whether `a` and `b` are one type once the sums each holds at one place are united.
    fn one_type(
        &self,
        a: &Ty,
        b: &Ty,
        seen: &mut BTreeSet<(SumClass, SumClass)>,
        limits: Limits,
    ) -> R<bool> {
        limits.charge(1)?;
        if a.is_unknown() || b.is_unknown() {
            return Ok(true);
        }
        let heads = match (a, b) {
            (Ty::Open(_) | Ty::Sum { .. }, Ty::Open(_) | Ty::Sum { .. }) => {
                // A sum written in a type has no class of its own to name.
                let written = |ty: &Ty| match ty {
                    Ty::Sum { ctors, .. } => Class::new(SumClass::UNKNOWN, ctors, true),
                    _ => unreachable!("an open sum that is known has a class"),
                };
                let (p, q) = (self.sums.class(a), self.sums.class(b));
                return match (p, q) {
                    (Some(p), Some(q)) => self.one_sum(p, q, seen, limits),
                    (Some(p), None) => self.one_sum(p, &written(b), seen, limits),
                    (None, Some(q)) => self.one_sum(&written(a), q, seen, limits),
                    (None, None) if mentions_open(a) || mentions_open(b) => {
                        self.one_sum(&written(a), &written(b), seen, limits)
                    }
                    (None, None) => Ok(subtype(self.schema, a, b) && subtype(self.schema, b, a)),
                };
            }
            (Ty::Record(x), Ty::Record(y)) => same_names(x, y),
            (
                Ty::Data { def, ctors, .. },
                Ty::Data {
                    def: d, ctors: c, ..
                },
            ) => def == d && ctors == c,
            _ => std::mem::discriminant(a) == std::mem::discriminant(b),
        };
        let (xs, ys) = (a.children(), b.children());
        if xs.is_empty() {
            return Ok(a == b);
        }
        let below = limits.below()?;
        for (x, y) in xs.into_iter().zip(ys) {
            if !heads || !self.one_type(x, y, seen, below)? {
                return Ok(false);
            }
        }
        Ok(heads)
    }

    fn unite_fields(&mut self, a: &Fields, b: &Fields, span: Span) -> R<Fields> {
        let pairs = a.iter().zip(b);
        let fields = pairs.map(|((n, x), (_, y))| Ok((n.clone(), self.unite(x, y, true, span)?)));
        Ok(Fields::new(fields.collect::<R<Vec<_>>>()?).written_as(a))
    }

    /// Unite the classes of `x` and `y`, with the fields of each constructor both hold. Returns
    /// the class of both, `None` where they have no join.
    fn unite_classes(&mut self, x: &Ty, y: &Ty, span: Span) -> R<Option<SumClass>> {
        let mut root = |ty: &Ty| match (self.sums.class(ty), ty) {
            (Some(class), _) => Some(class.root),
            (None, Ty::Sum { ctors, .. }) => Some(self.sums.open(ctors, true)),
            _ => None,
        };
        let (Some(p), Some(q)) = (root(x), root(y)) else {
            return Ok(None);
        };
        if p == q {
            return Ok(Some(p));
        }
        let [mine, theirs] = [p, q].map(|c| &self.sums.classes[c.index()]);
        let limits = Limits::at(span);
        match self.one_sum(mine, theirs, &mut BTreeSet::new(), limits) {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(d) => {
                self.sums.refused = Some(d.clone());
                return Err(d);
            }
        }
        // The larger class stays, so that few constructors move and few classes change their root.
        let size = |c: &Class| c.members.len() + c.ctors.len();
        let (p, q) = if size(theirs) > size(mine) {
            (q, p)
        } else {
            (p, q)
        };
        let gone = &mut self.sums.classes[q.index()];
        limits.charge(gone.members.len() + gone.holds.len() + gone.nodes())?;
        let (members, ctors) = (
            std::mem::take(&mut gone.members),
            std::mem::take(&mut gone.ctors),
        );
        let holds = std::mem::take(&mut gone.holds);
        let (inner, fixed, whole) = (gone.inner, gone.fixed, gone.whole);
        for m in &members {
            self.sums.classes[m.index()].root = p;
        }
        let class = &mut self.sums.classes[p.index()];
        // The class that stays may have held the one that goes.
        let around = inner && !class.holds.is_empty();
        class.members.extend(members);
        class.inner |= inner;
        class.fixed |= fixed;
        class.whole |= whole;
        for (name, (place, theirs)) in ctors {
            let class = &mut self.sums.classes[p.index()];
            let Some((had, mine)) = class.ctors.get(&name).cloned() else {
                class.ctors.insert(name, (place, theirs));
                continue;
            };
            let fields = self.unite_fields(&mine, &theirs, span)?;
            let first = if place < had { &theirs } else { &mine };
            let of = (place.min(had), fields.written_as(first));
            self.sums.classes[p.index()].ctors.insert(name, of);
        }
        if self.sums.hold(p, holds) || around {
            self.ends(p, span)?;
        }
        Ok(Some(p))
    }

    /// Refuse class `c` where a value of it holds a value of it, looking into each class once.
    fn ends(&mut self, c: SumClass, span: Span) -> R<()> {
        let class = &self.sums.classes[c.index()];
        if !self.sums.reaches(&class.holds, c, span)? {
            return Ok(());
        }
        for (name, (_, fields)) in &class.ctors {
            for (field, ty) in fields {
                let mut holds = BTreeSet::new();
                classes_in(ty, &mut holds);
                if self.sums.reaches(&holds, c, span)? {
                    let names: Vec<String> =
                        class.names().iter().map(|c| format!("`{c}`")).collect();
                    let refused = diag(
                        span,
                        format!(
                            "the anonymous sum of {} holds itself in field `{field}` of `{name}`",
                            names.join(" and ")
                        ),
                    );
                    self.sums.refused = Some(refused.clone());
                    return Err(refused);
                }
            }
        }
        Ok(())
    }
}

/// Charge `n` units of checking, a refusal of which the checker meets at its next charge.
fn spend_later(n: usize) {
    limit::charge(Pass::Check, n).ok();
}

fn is_equal(ty: &Ty) -> bool {
    matches!(ty, Ty::Open(open) if open.equal)
}

/// Returns `ty`, the type of a place that takes no other, as each open sum in it is there.
fn equal_at(ty: &Ty) -> Ty {
    match ty {
        Ty::Open(open) => Ty::Open(OpenSum {
            equal: true,
            ..open.clone()
        }),
        _ if !mentions_open(ty) => ty.clone(),
        _ => ty.map(equal_at),
    }
}

/// Call `f` on every expression of a statement that may build a value of an anonymous sum.
fn each_item_expr<'e>(item: &'e AdhocItem, f: &mut dyn FnMut(&'e Expr)) {
    use crate::visit::{each_expr, each_write_expr};
    let block = |b: &'e TransactBlock, f: &mut dyn FnMut(&'e Expr)| {
        for item in &b.items {
            match item {
                BlockItem::Write(w) | BlockItem::Let(_, LetValue::Write(w)) => {
                    each_write_expr(w, f);
                }
                BlockItem::Let(_, LetValue::Expr(e)) => each_expr(e, f),
            }
        }
        if let Some(e) = &b.ret {
            each_expr(e, f);
        }
    };
    match item {
        AdhocItem::Expr(e)
        | AdhocItem::Command(
            ast::Command::Export { source: e, .. }
            | ast::Command::Explain {
                target: ast::ExplainTarget::Expr(e),
                ..
            },
            _,
        ) => each_expr(e, f),
        AdhocItem::Write(w)
        | AdhocItem::Command(
            ast::Command::Explain {
                target: ast::ExplainTarget::Write(w),
                ..
            },
            _,
        ) => each_write_expr(w, f),
        AdhocItem::Transact(b)
        | AdhocItem::Command(
            ast::Command::Explain {
                target: ast::ExplainTarget::Transact(b),
                ..
            },
            _,
        ) => block(b, f),
        AdhocItem::Command(..)
        | AdhocItem::Grant(_)
        | AdhocItem::Revoke(_)
        | AdhocItem::Role(..)
        | AdhocItem::Peer(..)
        | AdhocItem::Temp(_) => {}
    }
}
