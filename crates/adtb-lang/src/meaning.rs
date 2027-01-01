//! What a schema promises of its rows, compared with what another version of it does.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use crate::check::{AsSchema, Compiled, Program};
use crate::depends::{by_root, same_code};
use crate::ids::{CatConstraintId, CatIndexId, CatRelId, CatTypeId, Obj, Space};
use crate::kernel::{Named, Tm, alpha_equal_under};
use crate::norm::Root;
use crate::refs::FieldRef;
use crate::schema::Schema;
use crate::types::{CtorSet, DenialIdx, FnId, KeyCtors, RelId, Ty, TypeId};

/// What a version promises of its rows that a body states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Promise {
    /// A constraint or a check.
    Denial(CatConstraintId),
    Unique(CatIndexId),
    /// The domain of a newtype.
    Domain(CatTypeId),
}

impl Promise {
    /// Returns what states it, as a source holds the mark of it.
    pub fn stated_by(self) -> Obj {
        match self {
            Promise::Denial(id) => Space::Constraint.obj(id.raw()),
            Promise::Unique(id) => Space::Index.obj(id.raw()),
            Promise::Domain(id) => Space::Shared.obj(id.raw()),
        }
    }
}

/// Whether a promise means the same in two versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Same {
    Yes,
    No,
    /// Its bodies differ, and so do the types the two versions declare, which an operator may have
    /// carried them over.
    Unclear,
}

/// One of the two versions compared, each object of it taken to its catalog id and each choice of
/// constructors to those both versions have.
#[derive(Debug)]
struct Version<'a> {
    schema: &'a Schema,
    program: &'a Program,
    bodies: BTreeMap<Root, Vec<Tm>>,
    /// The ids of the constructors both versions have.
    both: BTreeSet<u64>,
    /// The relations whose key is of other fields in the other version.
    rekeyed: BTreeSet<RelId>,
}

/// Two versions of a schema, and which functions and aggregates of the two mean the same as far as
/// asked.
#[derive(Debug)]
pub struct Meanings<'a> {
    old: Version<'a>,
    new: Version<'a>,
    alike: RefCell<BTreeMap<(Root, Root), bool>>,
}

fn placed(id: Option<u64>) -> Option<u32> {
    id.and_then(|id| u32::try_from(id).ok())
}

impl<'a> Version<'a> {
    fn new(of: &'a Compiled<impl AsSchema>) -> Version<'a> {
        Version {
            schema: of.schema(),
            program: of.program(),
            bodies: by_root(of.program()),
            both: (of.schema().ids().ctor_ids())
                .map(|(_, c)| c.raw())
                .collect(),
            rekeyed: BTreeSet::new(),
        }
    }

    /// Returns the ids of the key fields of `r`.
    fn key(&self, r: RelId) -> Vec<Option<u64>> {
        let rel = self.schema.relation(r);
        let id = |n: &String| {
            let mut header = self.schema.ty(rel.elem_def).field_refs();
            let (f, _) = header.find(|(f, d)| f.ctor().is_none_or(|c| c == 0) && d.name == *n)?;
            Some(self.schema.ids().field_id(f)?.raw())
        };
        rel.key.iter().map(id).collect()
    }

    /// Returns each type with its constructors and its fields, each with its id.
    fn types(&self) -> Vec<(u64, Vec<(u64, &str)>)> {
        let ids = self.schema.ids();
        let named = |t: TypeId| {
            let ty = self.schema.ty(t);
            let ctors = ids.type_ctor_ids(t).filter_map(|(c, id)| {
                let ctor = ty.ctors().get(c.index() as usize)?;
                Some((id.raw(), ctor.name.as_str()))
            });
            let fields = (ty.field_refs())
                .filter_map(|(f, d)| Some((ids.field_id(f)?.raw(), d.name.as_str())));
            ctors.chain(fields).collect()
        };
        ids.type_ids().map(|(t, id)| (id.raw(), named(t))).collect()
    }
}

impl Named for Version<'_> {
    /// Returns the id of constructor `c` of `t`, `None` when the other version lacks it.
    fn ctor(&self, t: TypeId, c: u32) -> Option<u32> {
        let (_, id) = (self.schema.ids().type_ctor_ids(t)).find(|(r, _)| r.index() == c)?;
        placed(self.both.contains(&id.raw()).then_some(id.raw()))
    }

    /// Returns the name of field `name` of a value of `ty` that names the same fields in both
    /// versions: the ids of those it is of the constructors both have.
    fn field(&self, ty: &Ty, name: &str) -> String {
        let Ty::Data { def, ctors, .. } = ty else {
            return name.to_owned();
        };
        let of = |f: &FieldRef| {
            f.ctor().is_none_or(|c| {
                ctors.as_ref().is_none_or(|cs| cs.contains(&c)) && self.ctor(*def, c).is_some()
            })
        };
        let fields = self.schema.ty(*def).field_refs();
        let named = fields.filter(|(f, d)| d.name == name && of(f));
        let ids: BTreeSet<u64> = named
            .filter_map(|(f, _)| Some(self.schema.ids().field_id(f)?.raw()))
            .collect();
        if ids.is_empty() {
            return name.to_owned();
        }
        format!("{ids:?}")
    }

    fn keys_alike(&self, r: RelId) -> bool {
        !self.rekeyed.contains(&r)
    }

    /// Return one function for all: [`Meanings`] compares what two mean.
    fn function(&self, _: FnId) -> Option<FnId> {
        Some(FnId(0))
    }

    /// Return one aggregate for all: [`Meanings`] compares what two mean.
    fn aggregate(&self, _: u32) -> Option<u32> {
        Some(0)
    }

    fn relation(&self, r: RelId) -> Option<RelId> {
        placed(self.schema.ids().relation_id(r).map(CatRelId::raw)).map(RelId)
    }

    fn def(&self, t: TypeId) -> Option<TypeId> {
        placed(self.schema.ids().type_id(t).map(CatTypeId::raw)).map(TypeId)
    }

    fn selected(&self, t: TypeId, sel: &Option<CtorSet>) -> Option<CtorSet> {
        let mut ids: CtorSet = (self.schema.selected(t, sel).into_iter())
            .filter_map(|c| self.ctor(t, c))
            .collect();
        ids.sort_unstable();
        Some(ids)
    }

    fn rows(&self, r: RelId, sel: &Option<CtorSet>) -> Option<CtorSet> {
        self.selected(self.schema.relation(r).elem_def, sel)
    }

    fn keyed(&self, r: RelId, sel: &KeyCtors) -> KeyCtors {
        let sel = sel.committed().cloned();
        KeyCtors::Only(self.rows(r, &sel).unwrap_or_default())
    }
}

impl<'a> Meanings<'a> {
    pub fn new(old: &'a Compiled<impl AsSchema>, new: &'a Compiled<impl AsSchema>) -> Meanings<'a> {
        let (mut old, mut new) = (Version::new(old), Version::new(new));
        old.both.retain(|c| new.both.contains(c));
        new.both.clone_from(&old.both);
        for (r, id) in old.schema.ids().relation_ids() {
            if let Some(s) = new.schema.ids().relation_of(id)
                && old.key(r) != new.key(s)
            {
                old.rekeyed.insert(r);
                new.rekeyed.insert(s);
            }
        }
        Meanings {
            old,
            new,
            alike: RefCell::default(),
        }
    }

    /// Returns whether `p` means the same in the two versions for rows of the constructors both
    /// have, through every function, aggregate, computed field and named set it names.
    pub fn same(&self, p: Promise) -> Same {
        let (x, y) = (self.old.schema, self.new.schema);
        let (a, b) = (x.ids(), y.ids());
        let alike = match p {
            Promise::Denial(id) => (a.denial_of(id).zip(b.denial_of(id)))
                .is_some_and(|(a, b)| self.roots(root(a), root(b))),
            Promise::Domain(id) => (a.type_of(id).zip(b.type_of(id)))
                .is_some_and(|(a, b)| self.roots(Root::Domain(a), Root::Domain(b))),
            Promise::Unique(id) => {
                (a.index_of(id).zip(b.index_of(id))).is_some_and(|((r, i), (s, j))| {
                    let (u, v) = (&x.relation(r).indexes[i], &y.relation(s).indexes[j]);
                    let field =
                        |k| self.roots(Root::IndexField(r, i, k), Root::IndexField(s, j, k));
                    self.old.rows(r, &u.scope) == self.new.rows(s, &v.scope)
                        && u.fields.len() == v.fields.len()
                        && (0..u.fields.len()).all(field)
                })
            }
        };
        if alike {
            Same::Yes
        } else if self.old.types() == self.new.types() {
            Same::No
        } else {
            Same::Unclear
        }
    }

    /// Returns whether the bodies of `x`, of the old version, and of `y`, of the new one, mean the
    /// same.
    fn roots(&self, x: Root, y: Root) -> bool {
        if let Some(&held) = self.alike.borrow().get(&(x, y)) {
            return held;
        }
        let alike = match (self.old.bodies.get(&x), self.new.bodies.get(&y)) {
            (Some(us), Some(vs)) => {
                us.len() == vs.len()
                    && us.iter().zip(vs).all(|(&u, &v)| {
                        let u = self.old.program.terms().at(u, &self.old);
                        let v = self.new.program.terms().at(v, &self.new);
                        alpha_equal_under(u, v, &|a, b| {
                            a.calls_alike(
                                b,
                                &|f, g| self.roots(Root::Function(f), Root::Function(g)),
                                &|i, j| {
                                    let (i, j) = (i as usize, j as usize);
                                    self.roots(Root::Aggregate(i), Root::Aggregate(j))
                                },
                            )
                        })
                    })
            }
            (None, None) => match (x, y) {
                (Root::Function(f), Root::Function(g)) => {
                    let (f, g) = (self.old.schema.function(f), self.new.schema.function(g));
                    same_code(&f.body, &g.body)
                }
                _ => false,
            },
            _ => false,
        };
        self.alike.borrow_mut().insert((x, y), alike);
        alike
    }
}

fn root(d: DenialIdx) -> Root {
    match d {
        DenialIdx::Constraint(c) => Root::Constraint(c),
        DenialIdx::Check(c) => Root::Check(c),
    }
}
