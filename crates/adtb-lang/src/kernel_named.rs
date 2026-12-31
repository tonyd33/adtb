use super::{Agg, CaseArm, Kind, Terms, Tm};
use crate::types::{CtorSet, FnId, KeyCtors, RelId, RelRef, Ty, TypeId};

/// What a comparison of terms takes each object a term names to; `None` is a difference. Each
/// object is itself where not stated otherwise.
pub trait Named {
    fn function(&self, f: FnId) -> Option<FnId> {
        Some(f)
    }

    fn aggregate(&self, i: u32) -> Option<u32> {
        Some(i)
    }

    fn relation(&self, r: RelId) -> Option<RelId> {
        Some(r)
    }

    fn def(&self, t: TypeId) -> Option<TypeId> {
        Some(t)
    }

    /// Returns the image of constructor `c` of `t`. A `match` leaves out an arm that has none.
    fn ctor(&self, _t: TypeId, c: u32) -> Option<u32> {
        Some(c)
    }

    /// Returns the image of the name of field `name` of a value of `ty`.
    fn field(&self, _ty: &Ty, name: &str) -> String {
        name.to_owned()
    }

    /// Returns whether a key of `r` holds what a key of its image does.
    fn keys_alike(&self, _r: RelId) -> bool {
        true
    }

    /// Returns the image of `sel`, constructors of `t`.
    fn selected(&self, _t: TypeId, sel: &Option<CtorSet>) -> Option<CtorSet> {
        sel.clone()
    }

    /// Returns the image of `sel`, constructors of the rows of `r`.
    fn rows(&self, _r: RelId, sel: &Option<CtorSet>) -> Option<CtorSet> {
        sel.clone()
    }

    /// Returns the image of `sel`, the constructors a key of `r` admits.
    fn keyed(&self, _r: RelId, sel: &KeyCtors) -> KeyCtors {
        sel.clone()
    }

    /// Returns the kind of term `t` of `terms` with each object it names taken to its image; `None`
    /// when one has none.
    fn named(&self, terms: &Terms, t: Tm) -> Option<Kind> {
        let k = terms.kind(t);
        let by_name = |ty: &Ty, fields: &[(String, Tm)]| {
            let mut fields: Vec<(String, Tm)> = (fields.iter())
                .map(|(n, t)| (self.field(ty, n), *t))
                .collect();
            fields.sort();
            fields
        };
        let of = |t: Tm| match terms.ty(t) {
            Ty::Data { def, .. } => Some(*def),
            Ty::Set(e) | Ty::NonEmpty(e) => match &**e {
                Ty::Data { def, .. } => Some(*def),
                _ => None,
            },
            _ => None,
        };
        if let Ty::Key {
            rel: RelRef::Declared(r),
            ..
        } = terms.ty(t)
            && matches!(k, Kind::Key(_) | Kind::KeyOf(..))
            && !self.keys_alike(*r)
        {
            return None;
        }
        Some(match k {
            Kind::Field(x, name) => Kind::Field(*x, self.field(terms.ty(*x), name)),
            Kind::Ctor { ctor, fields } if let Some(def) = of(t) => Kind::Ctor {
                ctor: self.ctor(def, *ctor)?,
                fields: by_name(terms.ty(t), fields),
            },
            Kind::Case { scrutinee, arms } if let Some(def) = of(*scrutinee) => {
                let held = arms.iter().filter_map(|a| {
                    let ctor = self.ctor(def, a.ctor)?;
                    Some(CaseArm { ctor, ..*a })
                });
                let mut arms: Vec<_> = held.collect();
                arms.sort_by_key(|a| a.ctor);
                Kind::Case {
                    scrutinee: *scrutinee,
                    arms,
                }
            }
            Kind::Restrict(x, sel) if let Some(def) = of(*x) => {
                Kind::Restrict(*x, self.selected(def, &Some(sel.clone()))?)
            }
            Kind::Deref {
                key,
                reference,
                admits,
            } if let Ty::Key {
                rel: RelRef::Declared(r),
                ..
            } = terms.ty(*key) =>
            {
                Kind::Deref {
                    key: *key,
                    reference: *reference,
                    admits: self.rows(*r, admits),
                }
            }
            k => return self.objects(k),
        })
    }

    /// Returns `k` with each function, aggregate, relation and type it names taken to its image;
    /// `None` when one has none.
    fn objects(&self, k: &Kind) -> Option<Kind> {
        let rel = |r: &RelId| self.relation(*r);
        Some(match k {
            Kind::Call {
                func,
                type_args,
                args,
                site,
            } => Kind::Call {
                func: self.function(*func)?,
                type_args: type_args
                    .iter()
                    .map(|t| self.ty(t))
                    .collect::<Option<_>>()?,
                args: args.clone(),
                site: *site,
            },
            Kind::Agg {
                op: Agg::User(i),
                nonempty,
                var,
                source,
                body,
            } => Kind::Agg {
                op: Agg::User(self.aggregate(*i)?),
                nonempty: *nonempty,
                var: *var,
                source: *source,
                body: *body,
            },
            Kind::KeyOf(r, t) => Kind::KeyOf(rel(r)?, *t),
            Kind::Rel(r, s) => Kind::Rel(rel(r)?, self.rows(*r, s)),
            Kind::Transition(x, r, s) => Kind::Transition(*x, rel(r)?, self.rows(*r, s)),
            Kind::Fresh(g, r) => Kind::Fresh(*g, rel(r)?),
            Kind::Placeholder {
                occurrence,
                generator,
                rel: r,
                scope,
            } => Kind::Placeholder {
                occurrence: *occurrence,
                generator: *generator,
                rel: rel(r)?,
                scope: scope.clone(),
            },
            Kind::Insert(r, t) => Kind::Insert(rel(r)?, *t),
            Kind::Delete(r, t) => Kind::Delete(rel(r)?, *t),
            Kind::Replace(r, t, u) => Kind::Replace(rel(r)?, *t, *u),
            Kind::Upsert {
                rel: r,
                rows,
                on,
                old,
                new,
                otherwise,
                single,
            } => Kind::Upsert {
                rel: rel(r)?,
                rows: *rows,
                on: *on,
                old: *old,
                new: *new,
                otherwise: *otherwise,
                single: *single,
            },
            Kind::Rejects { into, insert } => Kind::Rejects {
                into: rel(into)?,
                insert: *insert,
            },
            Kind::Agg { .. }
            | Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(_)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => k.clone(),
        })
    }

    /// Returns `t` with each type and relation it names taken to its image; `None` when one has
    /// none.
    fn ty(&self, t: &Ty) -> Option<Ty> {
        let boxed = |x: &Ty| self.ty(x).map(Box::new);
        let fields = |fs: &crate::types::Fields| fs.try_map(|t| self.ty(t).ok_or(())).ok();
        Some(match t {
            Ty::Data { def, args, ctors } => Ty::Data {
                def: self.def(*def)?,
                args: args.iter().map(|a| self.ty(a)).collect::<Option<_>>()?,
                ctors: self.selected(*def, ctors),
            },
            Ty::Key {
                rel: RelRef::Declared(r),
                ctors,
            } => Ty::Key {
                rel: RelRef::Declared(self.relation(*r)?),
                ctors: self.keyed(*r, ctors),
            },
            Ty::Key {
                rel: RelRef::Ahead(_),
                ..
            }
            | Ty::Open(_) => return None,
            Ty::Set(x) => Ty::Set(boxed(x)?),
            Ty::NonEmpty(x) => Ty::NonEmpty(boxed(x)?),
            Ty::Tag(x) => Ty::Tag(boxed(x)?),
            Ty::Group(x, y) => Ty::Group(boxed(x)?, boxed(y)?),
            Ty::Fn(x, y) => Ty::Fn(boxed(x)?, boxed(y)?),
            Ty::Record(fs) => Ty::Record(fields(fs)?),
            Ty::Sum { ctors, sel } => Ty::Sum {
                ctors: ctors.try_map(|t| self.ty(t).ok_or(())).ok()?,
                sel: sel.clone(),
            },
            Ty::Base(_) | Ty::Param(_) | Ty::Unit | Ty::Change => t.clone(),
        })
    }
}

/// Every object as it is.
#[derive(Debug)]
pub struct Itself;

impl Named for Itself {}

/// A term, its arena and what each object it names is compared as.
#[derive(Clone, Copy)]
pub struct Compared<'a> {
    pub(super) terms: &'a Terms,
    pub(super) term: Tm,
    pub(super) by: &'a dyn Named,
}

impl std::fmt::Debug for Compared<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compared")
            .field("term", &self.term)
            .finish_non_exhaustive()
    }
}

impl Terms {
    /// Returns `term` to be compared with each object it names taken to its image under `by`.
    pub fn at<'a>(&'a self, term: Tm, by: &'a dyn Named) -> Compared<'a> {
        Compared {
            terms: self,
            term,
            by,
        }
    }
}

impl Kind {
    /// Returns whether `self` and `other` call what `functions` and `aggregates` say is alike, or
    /// not both a function or both a user aggregate.
    pub fn calls_alike(
        &self,
        other: &Kind,
        functions: &dyn Fn(FnId, FnId) -> bool,
        aggregates: &dyn Fn(u32, u32) -> bool,
    ) -> bool {
        match (self, other) {
            (Kind::Call { func: f, .. }, Kind::Call { func: g, .. }) => functions(*f, *g),
            (
                Kind::Agg {
                    op: Agg::User(i), ..
                },
                Kind::Agg {
                    op: Agg::User(j), ..
                },
            ) => aggregates(*i, *j),
            _ => true,
        }
    }
}
