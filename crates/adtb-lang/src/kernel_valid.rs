use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use super::build::own_key_ty;
use super::prim_ty::{Bounds, prim_ty};
use super::{Agg, Apart, Build, Const, Frees, Kind, Prim, Terms, Tm, TmSet, Transition, Var};
use crate::ast::FnBody;
use crate::kernel::CaseArm;
use crate::schema::{
    CtorField, Schema, ctor_fields, ctor_names, elem, fits, key_value_ty, restrict,
};
use crate::types::{Base, CtorSet, FnId, KeyCtors, RelId, RelRef, Ty, TypeId};

/// A node that breaks the kernel's typing invariants, with the invariant it breaks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invalid {
    at: Tm,
    reason: String,
    /// Whether a value is of a type its place would admit but for the constructors of a key.
    misfit: bool,
}

impl Invalid {
    pub(crate) fn new(at: Tm, reason: String) -> Invalid {
        Invalid {
            at,
            reason,
            misfit: false,
        }
    }

    pub fn misfit(&self) -> bool {
        self.misfit
    }

    pub fn at(&self) -> Tm {
        self.at
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

type Checked = Result<(), String>;

/// An arena whose terms reachable from the roots it was validated at hold the kernel's typing
/// invariants and are closed over their roots' parameters.
#[derive(Clone, Copy, Debug)]
pub struct Valid<'a> {
    terms: &'a Arc<Terms>,
}

impl<'a> Valid<'a> {
    /// Returns `terms` as valid.
    ///
    /// Preconditions: [`validate`] accepted `terms` at roots that reach every term planned or
    /// compiled from it, and nothing was added to `terms` since.
    pub(crate) fn trusted(terms: &'a Arc<Terms>) -> Valid<'a> {
        Valid { terms }
    }

    pub fn terms(self) -> &'a Terms {
        self.terms
    }

    /// Returns the arena shared, for an arena [`Terms::extending`] it.
    pub fn shared(self) -> &'a Arc<Terms> {
        self.terms
    }
}

/// An arena that [`validate`] accepted, owned.
#[derive(Clone, Debug)]
pub struct ValidTerms {
    terms: Arc<Terms>,
}

impl ValidTerms {
    /// Returns `terms`, refused as [`validate`] refuses it at `roots`.
    pub fn new(schema: &Schema, terms: Terms, roots: &[(Tm, Vec<Var>)]) -> Result<Self, Invalid> {
        validate(schema, &terms, roots)?;
        Ok(ValidTerms {
            terms: Arc::new(terms),
        })
    }

    /// Returns an arena holding only `()`, and that term.
    pub fn unit(schema: &Schema) -> (ValidTerms, Tm) {
        let mut terms = Terms::default();
        let unit = Build::new(schema, &mut terms).unit();
        (
            ValidTerms {
                terms: Arc::new(terms),
            },
            unit,
        )
    }

    pub fn valid(&self) -> Valid<'_> {
        Valid::trusted(&self.terms)
    }
}

impl std::ops::Deref for ValidTerms {
    type Target = Terms;

    fn deref(&self) -> &Terms {
        &self.terms
    }
}

/// Check every term reachable from `roots` against the typing invariants of its kind, and that
/// every variable it reads is bound by an enclosing term or is one of the root's parameters.
/// Fail at the node a builder recorded as broken, when `terms` records one. A type parameter
/// has every bound.
pub fn validate(schema: &Schema, terms: &Terms, roots: &[(Tm, Vec<Var>)]) -> Result<(), Invalid> {
    validate_bounded(schema, terms, roots, Bounds::Unknown)
}

/// Check `roots` as [`validate`] does, a type parameter having the bounds `bounds` gives it.
pub(crate) fn validate_bounded(
    schema: &Schema,
    terms: &Terms,
    roots: &[(Tm, Vec<Var>)],
    bounds: Bounds<'_>,
) -> Result<(), Invalid> {
    if let Some(e) = terms.broken() {
        return Err(e.clone());
    }
    typed(schema, terms, bounds, roots.iter().map(|(t, _)| *t))?;
    let mut frees = Frees::default();
    for (root, params) in roots {
        if let Some(x) = (frees.of(terms, *root))
            .iter()
            .find(|x| !params.contains(x))
        {
            return Err(Invalid::new(
                *root,
                format!(
                    "`{}` is read where nothing binds it",
                    terms.var_info(*x).name
                ),
            ));
        }
    }
    Ok(())
}

/// Returns a variable that two terms reachable from `roots` bind, with the second of them.
fn rebound(terms: &Terms, roots: &[(Tm, Vec<Var>)]) -> Option<(Var, Tm)> {
    let mut seen = TmSet::default();
    let mut bound = HashSet::new();
    let mut stack: Vec<Tm> = roots.iter().map(|(t, _)| *t).collect();
    while let Some(t) = stack.pop() {
        if !seen.insert(t) {
            continue;
        }
        let k = terms.kind(t);
        if !matches!(k, Kind::Var(_)) {
            let mut again = None;
            k.with_vars(&mut |v| {
                if !bound.insert(v) {
                    again = again.or(Some(v));
                }
                v
            });
            if let Some(v) = again {
                return Some((v, t));
            }
        }
        stack.extend(k.children());
    }
    None
}

/// Check that every term reachable from `roots` is in normal form: no `Lam` but the new-value
/// function of a `Replace`, no `App`, no `Call` but of a Wasm or host function, no `Only`, no
/// term of a type mentioning a function but that new-value function, and no variable bound by two
/// terms.
#[deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]
pub fn validate_normal(
    schema: &Schema,
    terms: &Terms,
    roots: &[(Tm, Vec<Var>)],
) -> Result<(), Invalid> {
    if let Some((v, at)) = rebound(terms, roots) {
        let name = &terms.var_info(v).name;
        let reason = format!("`{name}` is bound by two terms");
        return Err(Invalid::new(at, reason));
    }
    let mut replacing = TmSet::default();
    let mut seen = TmSet::default();
    let mut todo: Vec<Tm> = roots.iter().map(|(t, _)| *t).collect();
    while let Some(t) = todo.pop() {
        if !seen.insert(t) {
            continue;
        }
        let refused = match terms.kind(t) {
            Kind::Replace(_, _, f) => {
                replacing.insert(*f);
                (!matches!(terms.kind(*f), Kind::Lam(..)))
                    .then_some("the new value of a `Replace` is not a `Lam`")
            }
            Kind::Lam(..) => (!replacing.contains(&t)).then_some("a `Lam` remains"),
            Kind::App(..) => Some("an `App` remains"),
            Kind::Call { func, .. } => matches!(schema.function(*func).body, FnBody::Expr(_))
                .then_some("a call of a schema function remains"),
            Kind::Only(_) => Some("an `Only` remains"),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => None,
        };
        let refused = refused.or((terms.ty(t).mentions_fn() && !replacing.contains(&t))
            .then_some("a term of function type remains"));
        if let Some(reason) = refused {
            return Err(Invalid::new(t, reason.to_string()));
        }
        todo.extend(terms.children(t));
    }
    Ok(())
}

/// The body the roots of [`validate_placed`] are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    /// A constraint's, where a `Transition` may be read.
    Constraint,
    /// A body whose types may name its own type parameters, those below the count.
    Generic(u32),
    Plain,
}

/// Check that every term reachable from `roots` sits where its kind may: a `Transition` only in
/// a constraint's body, a `Present` only as the final result of a root, and no type naming a
/// type parameter the body does not have.
pub fn validate_placed(terms: &Terms, roots: &[Tm], at: Body) -> Result<(), Invalid> {
    // The terms seen last in a root, and those seen elsewhere.
    let mut seen = [TmSet::default(), TmSet::default()];
    let mut todo: Vec<(Tm, bool)> = roots.iter().map(|t| (*t, true)).collect();
    while let Some((t, last)) = todo.pop() {
        if !seen[usize::from(!last)].insert(t) {
            continue;
        }
        let refused = match terms.kind(t) {
            Kind::Transition(..) if at != Body::Constraint => {
                Some("a `Transition` outside the body of a constraint")
            }
            Kind::Present { .. } if !last => Some("a `Present` nested in another term"),
            _ if terms.ty(t).params_named() > at.params() => {
                Some("a type names a type parameter its body does not have")
            }
            _ => None,
        };
        if let Some(reason) = refused {
            return Err(Invalid::new(t, reason.to_string()));
        }
        let tails = tails(terms.kind(t));
        todo.extend(
            terms
                .children(t)
                .into_iter()
                .map(|c| (c, last && tails.contains(&c))),
        );
    }
    Ok(())
}

impl Body {
    fn params(self) -> u32 {
        match self {
            Body::Generic(n) => n,
            Body::Constraint | Body::Plain => 0,
        }
    }
}

/// Returns the children of a node of `kind` whose value is its own.
fn tails(kind: &Kind) -> Vec<Tm> {
    match kind {
        Kind::Let(_, _, b) | Kind::Transact(b, _) | Kind::At { body: b, .. } => vec![*b],
        Kind::Block(_, k) | Kind::LetBang(_, _, k) => vec![*k],
        Kind::If(_, a, b) => vec![*a, *b],
        Kind::Case { arms, .. } => arms.iter().map(|a| a.body).collect(),
        _ => Vec::new(),
    }
}

/// Panic naming the first term reachable from `roots` that fails [`validate`], when built with
/// debug assertions or the `testing` feature.
pub fn assert_valid(schema: &Schema, terms: &Terms, roots: &[(Tm, Vec<Var>)]) {
    if cfg!(any(debug_assertions, feature = "testing")) {
        refused(schema, terms, validate(schema, terms, roots));
    }
}

/// Panic naming the first term reachable from `roots` that fails [`validate_bounded`] under
/// `bounds`, when built with debug assertions or the `testing` feature.
pub(crate) fn assert_valid_bounded(
    schema: &Schema,
    terms: &Terms,
    roots: &[(Tm, Vec<Var>)],
    bounds: Bounds<'_>,
) {
    if cfg!(any(debug_assertions, feature = "testing")) {
        refused(
            schema,
            terms,
            validate_bounded(schema, terms, roots, bounds),
        );
    }
}

/// Check every term reachable from `roots` against the typing invariants of its kind, its
/// variables bound by whatever runs it.
pub fn validate_typed(schema: &Schema, terms: &Terms, roots: &[Tm]) -> Result<(), Invalid> {
    typed(schema, terms, Bounds::Unknown, roots.iter().copied())
}

fn refused<T>(schema: &Schema, terms: &Terms, r: Result<T, Invalid>) {
    if let Err(e) = r {
        panic!(
            "kernel term {:?} breaks the invariant that the checker guarantees: {} ({:?} : {})",
            e.at,
            e.reason,
            terms.kind(e.at),
            schema.show_ty(terms.ty(e.at))
        );
    }
}

/// Check `t` against the typing invariant of its kind, its children taken as they are.
pub fn validate_node(schema: &Schema, terms: &Terms, t: Tm) -> Result<(), Invalid> {
    Validator {
        schema,
        terms,
        bounds: Bounds::Unknown,
        misfit: Cell::default(),
        sources: RefCell::default(),
    }
    .checked(t)
}

/// Check every term reachable from `roots` against the typing invariants of its kind.
fn typed(
    schema: &Schema,
    terms: &Terms,
    bounds: Bounds<'_>,
    roots: impl Iterator<Item = Tm>,
) -> Result<(), Invalid> {
    let v = Validator {
        schema,
        terms,
        bounds,
        misfit: Cell::default(),
        sources: RefCell::default(),
    };
    let mut seen = TmSet::default();
    let mut todo: Vec<Tm> = roots.collect();
    while let Some(t) = todo.pop() {
        if !seen.insert(t) {
            continue;
        }
        v.checked(t)?;
        todo.extend(terms.children(t));
    }
    Ok(())
}

struct Validator<'a> {
    schema: &'a Schema,
    terms: &'a Terms,
    bounds: Bounds<'a>,
    /// Whether the last type that did not fit would but for the constructors of a key.
    misfit: Cell<bool>,
    /// What each variable bound above the nodes being checked takes its value, or as an element of
    /// what set, from.
    sources: RefCell<BTreeMap<Var, Tm>>,
}

fn expect(holds: bool, what: impl FnOnce() -> String) -> Checked {
    if holds { Ok(()) } else { Err(what()) }
}

fn sorted_distinct<T: Ord>(xs: impl IntoIterator<Item = T>) -> bool {
    let xs: Vec<T> = xs.into_iter().collect();
    xs.windows(2).all(|w| w[0] < w[1])
}

impl Validator<'_> {
    fn checked(&self, t: Tm) -> Result<(), Invalid> {
        self.node(t).map_err(|reason| Invalid {
            at: t,
            reason,
            misfit: self.misfit.get(),
        })
    }

    fn ty(&self, t: Tm) -> &Ty {
        self.terms.ty(t)
    }

    fn sub(&self, a: &Ty, b: &Ty) -> bool {
        fits(self.schema, a, b)
    }

    fn same(&self, what: &str, got: &Ty, want: &Ty) -> Checked {
        expect(
            got == want || self.sub(got, want) && self.sub(want, got),
            || {
                format!(
                    "{what} is `{}`, not `{}`",
                    self.schema.show_ty(got),
                    self.schema.show_ty(want)
                )
            },
        )
    }

    fn within(&self, what: &str, got: &Ty, bound: &Ty) -> Checked {
        expect(self.sub(got, bound), || {
            self.misfit
                .set(self.sub(&got.of_whole_keys(), &bound.of_whole_keys()));
            format!(
                "{what} is `{}`, not a subtype of `{}`",
                self.schema.show_ty(got),
                self.schema.show_ty(bound)
            )
        })
    }

    fn is_bool(&self, ty: &Ty) -> bool {
        Self::is_data(self.schema.prelude().bool(), ty)
    }

    fn is_data(of: TypeId, ty: &Ty) -> bool {
        matches!(ty, Ty::Data { def, .. } if *def == of)
    }

    fn ctor_set(&self, set: &CtorSet, of: usize) -> Checked {
        expect(sorted_distinct(set.iter()), || {
            format!("constructor set {set:?} is not sorted and distinct")
        })?;
        expect(set.iter().all(|&c| (c as usize) < of), || {
            format!("constructor set {set:?} names a constructor past {of}")
        })
    }

    fn selection(&self, set: &Option<CtorSet>, of: usize) -> Checked {
        let Some(set) = set else { return Ok(()) };
        self.ctor_set(set, of)?;
        expect(set.len() != of, || {
            format!("constructor set {set:?} names every constructor, so is `None`")
        })
    }

    fn rel_ctors(&self, rel: RelId) -> usize {
        self.schema
            .ty(self.schema.relation(rel).elem_def)
            .ctors()
            .len()
    }

    fn well_formed(&self, ty: &Ty) -> Checked {
        match ty {
            Ty::Base(_) | Ty::Param(_) | Ty::Unit | Ty::Change => Ok(()),
            Ty::Open(_) => Err("a node's type holds a sum still being inferred".to_string()),
            Ty::Data { def, args, ctors } => {
                let d = self.schema.ty(*def);
                expect(args.len() == d.params.len(), || {
                    format!(
                        "`{}` takes {} type arguments, not {}",
                        d.name,
                        d.params.len(),
                        args.len()
                    )
                })?;
                if !d.ctors().is_empty() {
                    (ctors.iter()).try_for_each(|s| self.ctor_set(s, d.ctors().len()))?;
                }
                args.iter().try_for_each(|a| self.well_formed(a))
            }
            Ty::Key { rel, ctors } => match (rel, ctors) {
                (RelRef::Declared(r), KeyCtors::Only(cs)) => self.ctor_set(cs, self.rel_ctors(*r)),
                (RelRef::Declared(_), KeyCtors::All | KeyCtors::Late(_))
                | (RelRef::Ahead(_), KeyCtors::All | KeyCtors::Only(_) | KeyCtors::Late(_)) => {
                    Ok(())
                }
            },
            Ty::Set(x) | Ty::NonEmpty(x) | Ty::Tag(x) => self.well_formed(x),
            Ty::Group(_, _) => Err("a node has a `Group` type".to_string()),
            Ty::Fn(a, b) => {
                self.well_formed(a)?;
                self.well_formed(b)
            }
            Ty::Record(fs) => {
                expect(sorted_distinct(fs.iter().map(|(n, _)| n)), || {
                    "record type fields are not sorted by name".to_string()
                })?;
                fs.iter().try_for_each(|(_, t)| self.well_formed(t))
            }
            Ty::Sum { ctors, sel } => {
                expect(sorted_distinct(ctors.iter().map(|(n, _)| n)), || {
                    "anonymous sum constructors are not sorted by name".to_string()
                })?;
                for (_, fs) in ctors {
                    expect(sorted_distinct(fs.iter().map(|(n, _)| n)), || {
                        "anonymous sum fields are not sorted by name".to_string()
                    })?;
                    fs.iter().try_for_each(|(_, t)| self.well_formed(t))?;
                }
                self.selection(sel, ctors.len())
            }
        }
    }

    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn node(&self, t: Tm) -> Checked {
        let ty = self.ty(t);
        self.well_formed(ty)?;
        let kind = self.terms.kind(t);
        self.bind(kind);
        if let Some(want) = Build::computed(self.schema, self.terms, kind)? {
            if Build::retypes(kind) {
                self.same("the node", ty, &want)?;
            } else if let Kind::Field(e, l) = kind
                && !self.sub(&want, ty)
            {
                self.own_key(*e, l, ty)?;
            } else if !matches!(kind, Kind::Group { .. } | Kind::Agg { .. }) {
                self.within("the kind's type", &want, ty)?;
            }
        }
        match kind {
            Kind::Var(_)
            | Kind::Field(..)
            | Kind::Caller
            | Kind::Fresh(..)
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Deref { .. }
            | Kind::Unreachable
            | Kind::Rejects { .. }
            | Kind::Skip => Ok(()),
            Kind::Const(c) => self.constant(c, ty),
            Kind::Prim(p, args) => self.prim(p.clone(), args, ty),
            Kind::Record(fs) => self.record(fs, ty),
            Kind::Ctor { ctor, fields } => self.ctor(*ctor, fields, ty),
            Kind::Case { scrutinee, arms } => self.case(*scrutinee, arms, ty),
            Kind::If(c, a, b) => self.conditional(*c, *a, *b, ty),
            Kind::Let(x, e, b) => {
                self.within("the bound value", self.ty(*e), &self.terms.var_info(*x).ty)?;
                self.within("the let's body", self.ty(*b), ty)
            }
            Kind::Lam(x, b) => {
                let want = Ty::Fn(
                    Box::new(self.terms.var_info(*x).ty.clone()),
                    Box::new(self.ty(*b).clone()),
                );
                self.within("the lambda", &want, ty)
            }
            Kind::App(f, a) => self.application(*f, *a),
            Kind::Call {
                func,
                type_args,
                args,
                ..
            } => self.call(*func, type_args, args),
            Kind::KeyOf(r, e) => {
                let value = key_value_ty(self.schema, *r)?;
                self.within("the key value", self.ty(*e), &value)
            }
            Kind::Placeholder { scope, .. } => expect(
                scope
                    .iter()
                    .all(|t| matches!(self.terms.kind(*t), Kind::Var(_))),
                || "a placeholder's scope holds a term that is not a variable".into(),
            ),
            Kind::Only(_) => Err("an `Only` is never produced".into()),
            Kind::Key(e) => self.key(*e, ty),
            Kind::Rel(r, s) | Kind::Transition(_, r, s) => {
                (s.iter()).try_for_each(|s| self.ctor_set(s, self.rel_ctors(*r)))
            }
            Kind::Restrict(e, s) => self.restricted(*e, s),
            Kind::EmptySet => {
                element(ty)?;
                expect(!matches!(ty, Ty::NonEmpty(_)), || {
                    "an empty set is typed `Set⁺`".into()
                })
            }
            Kind::Singleton(e) => self.within("the element", self.ty(*e), element(ty)?),
            Kind::Union(a, b) => self.union(*a, *b, ty),
            Kind::For(x, src, b) => self.generator(*x, *src, *b, ty),
            Kind::IsEmpty(e) | Kind::Exists(e) => expect(elem(self.ty(*e)).is_some(), || {
                "a test of a term that is not a set".into()
            }),
            Kind::Agg {
                op,
                nonempty,
                var,
                source,
                body,
            } => {
                expect(
                    !nonempty || matches!(self.ty(*source), Ty::NonEmpty(_)),
                    || "a nonempty range over a set that may be empty".into(),
                )?;
                self.aggregate(*op, *nonempty, *var, *source, *body, ty)
            }
            Kind::Group { var, source, by } => self.group(*var, *source, *by, ty),
            Kind::Top {
                count,
                keys,
                source,
                ..
            } => {
                self.same("the count", self.ty(*count), &Ty::Base(Base::I64))?;
                self.ordered(keys)?;
                self.never_empty(ty, &[])?;
                self.within("the top's source", self.ty(*source), ty)
            }
            Kind::Present {
                source,
                keys,
                take,
                after,
                ..
            } => self.present(*source, keys, *take, *after, ty),
            Kind::Fix(binds, b) => self.fixpoint(binds, *b, ty),
            Kind::At {
                instant,
                point,
                body,
                ..
            } => self.at(*instant, *point, *body, ty),
            Kind::AtApart {
                instant,
                point,
                body,
                args,
                ..
            } => self.apart(*instant, *point, body, args, ty),
            Kind::Insert(r, e) | Kind::Delete(r, e) => self.rows(*r, *e).map(|_| ()),
            Kind::Replace(r, e, f) => self.replace(*r, *e, *f),
            Kind::Upsert {
                rel,
                rows,
                old,
                new,
                otherwise,
                ..
            } => self.upsert(*rel, *rows, *old, *new, *otherwise),
            Kind::Par(ws) => ws
                .iter()
                .try_for_each(|w| self.same("a joined write", self.ty(*w), &Ty::Change)),
            Kind::Fail(m) => self.same("the failure's text", self.ty(*m), &Ty::Base(Base::Text)),
            Kind::Reject(m) => {
                self.same("the rejection's text", self.ty(*m), &Ty::Base(Base::Text))
            }
            Kind::Block(w, k) => {
                self.same("a block's write", self.ty(*w), &Ty::Change)?;
                self.within("the block's result", self.ty(*k), ty)
            }
            Kind::LetBang(_, w, k) => self.let_bang(*w, *k, ty),
            Kind::Transact(b, _) => self.within("the transaction's block", self.ty(*b), ty),
        }
    }

    /// Record what each variable `kind` binds to a value or an element takes it from.
    fn bind(&self, kind: &Kind) {
        let mut sources = self.sources.borrow_mut();
        match kind {
            Kind::Let(x, s, _)
            | Kind::LetBang(x, s, _)
            | Kind::For(x, s, _)
            | Kind::Agg {
                var: x, source: s, ..
            }
            | Kind::Group {
                var: x, source: s, ..
            }
            | Kind::Top {
                var: x, source: s, ..
            }
            | Kind::Present {
                var: x, source: s, ..
            } => {
                sources.insert(*x, *s);
            }
            Kind::Case { scrutinee, arms } => {
                sources.extend(arms.iter().map(|a| (a.var, *scrutinee)));
            }
            _ => {}
        }
    }

    fn ordered(&self, keys: &[(Tm, bool)]) -> Checked {
        for (k, _) in keys {
            let kt = self.ty(*k);
            expect(self.schema.is_ordered(kt) == Ok(true), || {
                format!("a key is `{}`, not ordered", self.schema.show_ty(kt))
            })?;
        }
        Ok(())
    }

    fn present(
        &self,
        source: Tm,
        keys: &[(Tm, bool)],
        take: Option<Tm>,
        after: Option<Tm>,
        ty: &Ty,
    ) -> Checked {
        self.ordered(keys)?;
        if let Some(n) = take {
            self.same("the take", self.ty(n), &Ty::Base(Base::I64))?;
        }
        if let Some(a) = after {
            let at = self.ty(a);
            let Ty::Data { def, args, .. } = at else {
                return Err("the position after is not an `Option`".into());
            };
            expect(*def == self.schema.prelude().option(), || {
                "the position after is not an `Option`".into()
            })?;
            match (keys, &args[0]) {
                ([(k, _)], kt) => self.within("the key after", self.ty(*k), kt)?,
                (_, Ty::Record(fs)) if fs.len() == keys.len() => {
                    for ((k, _), (n, ft)) in keys.iter().zip(fs) {
                        self.within(&format!("key `{n}` after"), self.ty(*k), ft)?;
                    }
                }
                _ => return Err("the position after is not a record of the keys".into()),
            }
        }
        self.within("the result", self.ty(source), ty)
    }

    fn conditional(&self, c: Tm, a: Tm, b: Tm, ty: &Ty) -> Checked {
        expect(self.is_bool(self.ty(c)), || {
            "the condition is not `Bool`".into()
        })?;
        self.within("the then branch", self.ty(a), ty)?;
        self.within("the else branch", self.ty(b), ty)
    }

    fn application(&self, f: Tm, a: Tm) -> Checked {
        let Ty::Fn(param, _) = self.ty(f) else {
            return Err("the applied term is not a function".into());
        };
        self.within("the argument", self.ty(a), param)
    }

    fn call(&self, func: FnId, type_args: &[Ty], args: &[Tm]) -> Checked {
        let f = self.schema.function(func);
        expect(f.params.len() == args.len(), || {
            format!(
                "`{}` takes {} arguments, given {}",
                f.name,
                f.params.len(),
                args.len()
            )
        })?;
        for ((n, pt), a) in f.params.iter().zip(args) {
            self.within(
                &format!("argument `{n}`"),
                self.ty(*a),
                &pt.subst(type_args),
            )?;
        }
        Ok(())
    }

    /// Check that `ty`, narrower than the type `e` declares for its field `l`, is that of the own
    /// key of `e`, and that no binder shows `e` to be other than a row of the snapshot.
    fn own_key(&self, e: Tm, l: &str, ty: &Ty) -> Checked {
        let row = self.ty(e);
        let own = match (ty, row) {
            (
                Ty::Key {
                    rel: RelRef::Declared(r),
                    ..
                },
                Ty::Data { def, .. },
            ) if self.schema.relation(*r).elem_def == *def && self.schema.self_key(*r, l) => *r,
            _ => {
                return Err(format!(
                    "field `{l}` is `{}`, narrower than declared",
                    self.schema.show_ty(ty)
                ));
            }
        };
        expect(!self.made(e), || {
            format!("the own key `{l}` of a value that is no row of the snapshot is narrowed")
        })?;
        self.within("the own key", &own_key_ty(row, own), ty)
    }

    /// Returns whether the binders above `t` show that it is a value built at hand, a row a write
    /// proposes or a row of another state.
    fn made(&self, mut t: Tm) -> bool {
        loop {
            t = match self.terms.kind(t) {
                Kind::Var(x) => match self.sources.borrow().get(x) {
                    Some(s) => *s,
                    None => return false,
                },
                Kind::Singleton(e)
                | Kind::Restrict(e, _)
                | Kind::Top { source: e, .. }
                | Kind::Present { source: e, .. }
                | Kind::Let(_, _, e)
                | Kind::For(_, _, e) => *e,
                kind => {
                    return matches!(
                        kind,
                        Kind::Ctor { .. }
                            | Kind::Record(_)
                            | Kind::At { .. }
                            | Kind::AtApart { .. }
                            | Kind::Transition(Transition::Deleted | Transition::Prior, ..)
                            | Kind::Replace(..)
                            | Kind::Upsert { .. }
                            | Kind::Rejects { .. }
                    );
                }
            };
        }
    }

    fn union(&self, a: Tm, b: Tm, ty: &Ty) -> Checked {
        let el = element(ty)?;
        for x in [a, b] {
            let Some(xe) = elem(self.ty(x)) else {
                return Err("a union of a term that is not a set".into());
            };
            self.within("a union's element", xe, el)?;
        }
        self.never_empty(ty, &[a, b])
    }

    /// Refuse the type `Set⁺` for a term that may be empty when each of `sources` is.
    fn never_empty(&self, ty: &Ty, sources: &[Tm]) -> Checked {
        let holds = |t: &Tm| matches!(self.ty(*t), Ty::NonEmpty(_));
        expect(
            !matches!(ty, Ty::NonEmpty(_)) || sources.iter().any(holds),
            || "a set that may be empty is typed `Set⁺`".into(),
        )
    }

    fn generator(&self, x: Var, src: Tm, b: Tm, ty: &Ty) -> Checked {
        let Some(se) = elem(self.ty(src)) else {
            return Err("a generator over a term that is not a set".into());
        };
        self.within("the generator's element", se, &self.terms.var_info(x).ty)?;
        element(ty)?;
        self.never_empty(ty, &[src])?;
        self.within("the comprehension's body", self.ty(b), ty)
    }

    fn group(&self, var: Var, source: Tm, by: Tm, ty: &Ty) -> Checked {
        let Some(se) = elem(self.ty(source)) else {
            return Err("a grouping of a term that is not a set".into());
        };
        let vt = &self.terms.var_info(var).ty;
        self.within("the grouping's element", se, vt)?;
        if let Ty::Set(el) = ty
            && let Ty::Record(fs) = el.as_ref()
            && let [(k, key), (r, Ty::NonEmpty(rows))] = &fs[..]
            && k == "key"
            && r == "rows"
        {
            self.within("the grouping's key", self.ty(by), key)?;
            return self.same("the grouping's rows", rows, vt);
        }
        Err("the grouping is not a `Set` of `key` and `rows` records".into())
    }

    fn fixpoint(&self, binds: &[(Var, Tm)], b: Tm, ty: &Ty) -> Checked {
        for (x, body) in binds {
            self.within(
                "a fixpoint body",
                self.ty(*body),
                &self.terms.var_info(*x).ty,
            )?;
        }
        self.within("the fixpoint's body", self.ty(b), ty)
    }

    fn at(&self, instant: bool, point: Tm, body: Tm, ty: &Ty) -> Checked {
        self.point(instant, point)?;
        self.within("the read at a point", self.ty(body), ty)
    }

    /// Check a read of the past whose body is kept apart. Its body and the types of its args are
    /// those of its own version's schema, which this arena's does not judge.
    fn apart(&self, instant: bool, point: Tm, body: &Apart, args: &[Tm], ty: &Ty) -> Checked {
        self.point(instant, point)?;
        expect(args.len() == body.frees().len(), || {
            format!(
                "{} args for a body with {} free variables",
                args.len(),
                body.frees().len()
            )
        })?;
        expect(matches!(ty, Ty::Set(_) | Ty::NonEmpty(_)), || {
            format!("the read at a point is `{}`", self.schema.show_ty(ty))
        })
    }

    fn point(&self, instant: bool, point: Tm) -> Checked {
        let pt = self.ty(point);
        let position =
            matches!(pt, Ty::Data { def, .. } if *def == self.schema.prelude().position());
        expect(
            *pt == Ty::Base(Base::Instant) || (!instant && position),
            || format!("the point is `{}`", self.schema.show_ty(pt)),
        )
    }

    fn replace(&self, r: RelId, e: Tm, f: Tm) -> Checked {
        let el = self.rows(r, e)?;
        let Ty::Fn(param, result) = self.ty(f) else {
            return Err("the new value of a `Replace` is not a function".into());
        };
        self.within("a replaced row", el, param)?;
        self.within("a new value", result, &Build::row(self.schema, r, None))
    }

    fn upsert(&self, rel: RelId, rows: Tm, old: Var, new: Var, otherwise: Tm) -> Checked {
        let el = self.rows(rel, rows)?;
        self.within("a proposed row", el, &self.terms.var_info(new).ty)?;
        self.within(
            "the conflicting row",
            &self.terms.var_info(old).ty,
            &Build::row(self.schema, rel, None),
        )?;
        self.same("the conflict branch", self.ty(otherwise), &Ty::Change)
    }

    fn let_bang(&self, w: Tm, k: Tm, ty: &Ty) -> Checked {
        expect(
            matches!(
                self.terms.kind(w),
                Kind::Replace(..) | Kind::Upsert { .. } | Kind::Rejects { .. }
            ),
            || "a `LetBang` binds a write other than `Replace`, `Upsert` or `Rejects`".into(),
        )?;
        self.within("the block's result", self.ty(k), ty)
    }

    fn constant(&self, c: &Const, ty: &Ty) -> Checked {
        let fits = match c {
            Const::Int(_) => matches!(
                ty,
                Ty::Base(
                    Base::I8
                        | Base::I16
                        | Base::I32
                        | Base::I64
                        | Base::Decimal(_)
                        | Base::F32
                        | Base::F64
                ) | Ty::Param(_)
            ),
            Const::Decimal(_) => matches!(ty, Ty::Base(Base::Decimal(_))),
            Const::Float(f) => match ty {
                Ty::Base(Base::F64) => true,
                Ty::Base(Base::F32) => f64::from(*f as f32) == *f,
                _ => false,
            },
            Const::Text(_) => *ty == Ty::Base(Base::Text),
            Const::Duration(_) => *ty == Ty::Base(Base::Duration),
        };
        expect(fits, || {
            format!("the constant is typed `{}`", self.schema.show_ty(ty))
        })
    }

    fn prim(&self, p: Prim, args: &[Tm], ty: &Ty) -> Checked {
        let want = prim_ty(self.schema, self.terms, self.bounds, &p, args, Some(ty))?;
        self.within(&format!("`{p:?}`"), &want, ty)
    }

    fn record(&self, fs: &[(String, Tm)], ty: &Ty) -> Checked {
        expect(sorted_distinct(fs.iter().map(|(n, _)| n)), || {
            "the record's fields are not sorted by name".into()
        })?;
        let want = match ty {
            Ty::Record(want) => &want[..],
            Ty::Unit => &[],
            _ => return Err("a record is not typed by a record".into()),
        };
        expect(
            want.len() == fs.len() && want.iter().zip(fs).all(|((n, _), (m, _))| n == m),
            || "the record's labels are not its type's".into(),
        )?;
        for ((n, wt), (_, f)) in want.iter().zip(fs) {
            self.within(&format!("field `{n}`"), self.ty(*f), wt)?;
        }
        Ok(())
    }

    fn key(&self, e: Tm, ty: &Ty) -> Checked {
        let Ty::Data { def, ctors, .. } = self.ty(e) else {
            return Err("`key` of a term that is not a row".into());
        };
        match ty {
            Ty::Key {
                rel: RelRef::Declared(r),
                ..
            } => {
                expect(self.schema.relation(*r).elem_def == *def, || {
                    format!(
                        "the key's relation does not hold rows of `{}`",
                        self.schema.ty(*def).name
                    )
                })?;
                let want = Ty::Key {
                    rel: RelRef::Declared(*r),
                    ctors: KeyCtors::of_row(ctors.clone()),
                };
                self.within("the key", &want, ty)
            }
            Ty::Key { .. } => Err("`key` names a relation the schema does not declare".into()),
            _ => Err("`key` is not a key".into()),
        }
    }

    fn ctor(&self, ctor: u32, given: &[(String, Tm)], ty: &Ty) -> Checked {
        expect(sorted_distinct(given.iter().map(|(n, _)| n)), || {
            "the constructor's fields are not sorted by name".into()
        })?;
        let mut want: Vec<(String, Ty)> = match ty {
            Ty::Data { def, args, ctors } => {
                let d = self.schema.ty(*def);
                let holds = match ctors {
                    Some(s) => s.contains(&ctor),
                    None => (ctor as usize) < d.ctors().len(),
                };
                expect(holds, || {
                    format!("constructor {ctor} is not one of the node's type")
                })?;
                ctor_fields(self.schema, *def, args, ctor)
                    .into_iter()
                    .map(|CtorField { name: n, ty: t, .. }| (n, t))
                    .collect()
            }
            Ty::Sum { ctors, sel } => {
                expect(sel.as_ref().is_none_or(|s| s.contains(&ctor)), || {
                    format!("constructor {ctor} is not one of the node's type")
                })?;
                ctors
                    .get(ctor as usize)
                    .ok_or_else(|| format!("the sum has no constructor {ctor}"))?
                    .1
                    .to_vec()
            }
            Ty::Tag(inner) => {
                let Ty::Data { def, .. } = inner.as_ref() else {
                    return Err("a tag constructor is not of a declared sum".into());
                };
                let of = self.schema.ty(*def).ctors().len();
                expect((ctor as usize) < of, || {
                    format!("constructor {ctor} is past the {of} of the tag's sum")
                })?;
                Vec::new()
            }
            _ => return Err("a constructor is not typed by a sum".into()),
        };
        want.sort_by(|a, b| a.0.cmp(&b.0));
        expect(
            want.len() == given.len() && want.iter().zip(given).all(|((n, _), (m, _))| n == m),
            || "the constructor's fields are not its declaration's".into(),
        )?;
        for ((n, wt), (_, f)) in want.iter().zip(given) {
            self.within(&format!("field `{n}`"), self.ty(*f), wt)?;
        }
        Ok(())
    }

    fn case(&self, scrutinee: Tm, arms: &[CaseArm<Tm>], ty: &Ty) -> Checked {
        let st = self.ty(scrutinee);
        let Some(names) = ctor_names(self.schema, st) else {
            return Err("the scrutinee is not a sum".into());
        };
        let want: Vec<u32> = names.iter().map(|(c, _)| *c).collect();
        let got: Vec<u32> = arms.iter().map(|a| a.ctor).collect();
        expect(want == got, || {
            format!("the arms are {got:?}, the scrutinee's constructors {want:?}")
        })?;
        for CaseArm {
            ctor: c,
            var: x,
            body,
        } in arms
        {
            if !matches!(st, Ty::Tag(_)) {
                let row = restrict(self.schema, st, vec![*c]);
                self.same("an arm's variable", &self.terms.var_info(*x).ty, &row)?;
            }
            self.within("an arm", self.ty(*body), ty)?;
        }
        Ok(())
    }

    /// Returns the element type of the set `e`, after checking it is a row type of `r`.
    fn rows(&self, r: RelId, e: Tm) -> Result<&Ty, String> {
        let Some(el) = elem(self.ty(e)) else {
            return Err("the rows of a write are not a set".into());
        };
        self.within("a row of the write", el, &Build::row(self.schema, r, None))?;
        Ok(el)
    }

    fn restricted(&self, e: Tm, s: &CtorSet) -> Checked {
        let Some(el) = elem(self.ty(e)) else {
            return Err("a restriction of a term that is not a set".into());
        };
        match el {
            Ty::Data { def, .. } if !self.schema.ty(*def).ctors().is_empty() => {
                self.ctor_set(s, self.schema.ty(*def).ctors().len())
            }
            Ty::Sum { ctors, .. } => self.ctor_set(s, ctors.len()),
            _ => Err("a restriction of a set of other than a sum".into()),
        }
    }

    fn aggregate(
        &self,
        op: Agg,
        nonempty: bool,
        var: Var,
        source: Tm,
        body: Tm,
        ty: &Ty,
    ) -> Checked {
        let Some(se) = elem(self.ty(source)) else {
            return Err("an aggregate over a term that is not a set".into());
        };
        self.within("the aggregate's element", se, &self.terms.var_info(var).ty)?;
        let partial = |r: &Ty| -> Checked {
            if nonempty {
                return self.within("the aggregate", r, ty);
            }
            let optional = Build::data(self.schema.prelude().option(), vec![r.clone()]);
            self.within("the aggregate", &optional, ty)
        };
        match op {
            Agg::Count => self.same("`count`", ty, &Ty::Base(Base::I64)),
            Agg::Sum => self.within("`sum`", self.ty(body), ty),
            Agg::Min | Agg::Max | Agg::Avg => partial(self.ty(body)),
            Agg::User(a) => {
                let def = &self.schema.aggregates[a as usize];
                let [(_, param)] = def.params.as_slice() else {
                    return Err(format!("`{}` takes other than one parameter", def.name));
                };
                self.within("the aggregated value", self.ty(body), param)?;
                partial(&def.result)
            }
        }
    }
}

fn element(ty: &Ty) -> Result<&Ty, String> {
    elem(ty).ok_or_else(|| "a set term is not a set".to_string())
}
