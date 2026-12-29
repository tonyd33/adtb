use super::*;
use crate::schema::FieldPart;

/// A catalog id, or the name of a type a view's rows give, which has no entry among type ids.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Id {
    Catalog(u64),
    Name(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Shape {
    Base(Base),
    Param(u32),
    Data {
        def: Id,
        args: Vec<Shape>,
        ctors: Option<BTreeSet<Id>>,
    },
    Key {
        rel: Id,
        ctors: Option<BTreeSet<Id>>,
    },
    Set(Box<Shape>),
    Group(Box<Shape>, Box<Shape>),
    Tag(Box<Shape>),
    Record(Vec<(String, Shape)>),
    Sum {
        ctors: Vec<(String, Vec<(String, Shape)>)>,
        sel: Option<CtorSet>,
    },
    Fn(Box<Shape>, Box<Shape>),
    Unit,
    Change,
}

/// The constructors and fields of a named type, by id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Named {
    header: BTreeMap<Id, Shape>,
    ctors: BTreeMap<Id, BTreeMap<Id, Shape>>,
    base: Option<Shape>,
}

/// The identity of a callable's parameter and result types: two signatures are equal exactly when
/// their `Ids` are, whatever names the schema gives their types at each's version.
///
/// A `Key` is its relation and selected constructors; the fields of the relation are not part of
/// the identity. Parameter names are not either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ids {
    params: Vec<Shape>,
    result: Shape,
    named: BTreeMap<Id, Named>,
}

impl Ids {
    /// Returns the identity of `params` and `result`, types of `schema`.
    pub fn of(schema: &Committed, params: &[Ty], result: &Ty) -> Ids {
        let mut w = IdWalk {
            schema,
            named: BTreeMap::new(),
        };
        let params = params.iter().map(|t| w.shape(t)).collect();
        let result = w.shape(result);
        Ids {
            params,
            result,
            named: w.named,
        }
    }
}

struct IdWalk<'s> {
    schema: &'s Committed,
    named: BTreeMap<Id, Named>,
}

impl IdWalk<'_> {
    fn type_id(&self, def: TypeId) -> Id {
        self.schema.ids().type_id(def).map_or_else(
            || Id::Name(self.schema.ty(def).name.clone()),
            |id| Id::Catalog(id.raw()),
        )
    }

    fn ctor_id(&self, def: TypeId, ctor: u32, name: &str) -> Id {
        self.schema
            .ty(def)
            .ctor_at(ctor)
            .and_then(|c| self.schema.ids().ctor_id(c))
            .map_or_else(|| Id::Name(name.to_owned()), |id| Id::Catalog(id.raw()))
    }

    fn ctor_ids(&self, def: TypeId, set: &CtorSet) -> BTreeSet<Id> {
        let ctors = self.schema.ty(def).ctors();
        set.iter()
            .map(|&c| self.ctor_id(def, c, &ctors[c as usize].name))
            .collect()
    }

    fn fields(&mut self, def: TypeId, part: FieldPart) -> BTreeMap<Id, Shape> {
        let schema = self.schema;
        schema
            .ty(def)
            .field_refs()
            .filter(|(f, _)| f.part() == part)
            .map(|(f, d)| {
                let id = schema
                    .ids()
                    .field_id(f)
                    .map_or_else(|| Id::Name(d.name.clone()), |id| Id::Catalog(id.raw()));
                (id, self.shape(&d.ty))
            })
            .collect()
    }

    fn name(&mut self, def: TypeId) {
        let id = self.type_id(def);
        if self.named.contains_key(&id) {
            return;
        }
        self.named.insert(id.clone(), Named::default());
        let named = match &self.schema.ty(def).kind {
            TypeDefKind::Sum { ctors, .. } => Named {
                header: self.fields(def, FieldPart::Header),
                ctors: ctors
                    .iter()
                    .zip(0u32..)
                    .map(|(c, i)| {
                        (
                            self.ctor_id(def, i, &c.name),
                            self.fields(def, FieldPart::Ctor(i)),
                        )
                    })
                    .collect(),
                base: None,
            },
            TypeDefKind::Newtype { base, .. } => Named {
                header: BTreeMap::new(),
                ctors: BTreeMap::new(),
                base: Some(self.shape(base)),
            },
        };
        self.named.insert(id, named);
    }

    fn relation_id(&self, rel: RelId) -> Id {
        self.schema.ids().relation_id(rel).map_or_else(
            || Id::Name(self.schema.relation(rel).name.clone()),
            |id| Id::Catalog(id.raw()),
        )
    }

    fn shape(&mut self, ty: &Ty) -> Shape {
        match ty {
            Ty::Base(b) => Shape::Base(*b),
            Ty::Param(i) => Shape::Param(*i),
            Ty::Data { def, args, ctors } => {
                self.name(*def);
                Shape::Data {
                    def: self.type_id(*def),
                    args: args.iter().map(|a| self.shape(a)).collect(),
                    ctors: ctors.as_ref().map(|c| self.ctor_ids(*def, c)),
                }
            }
            Ty::Key { rel, ctors } => {
                let rel = self.schema.declared(*rel);
                Shape::Key {
                    rel: self.relation_id(rel),
                    ctors: ctors
                        .committed()
                        .filter(|c| !self.schema.covers(RelRef::Declared(rel), c))
                        .map(|c| self.ctor_ids(self.schema.relation(rel).elem_def, c)),
                }
            }
            Ty::Set(t) | Ty::NonEmpty(t) => Shape::Set(Box::new(self.shape(t))),
            Ty::Group(k, t) => Shape::Group(Box::new(self.shape(k)), Box::new(self.shape(t))),
            Ty::Tag(t) => Shape::Tag(Box::new(self.shape(t))),
            Ty::Record(fs) => Shape::Record(self.anonymous(fs)),
            Ty::Sum { ctors, sel } => Shape::Sum {
                ctors: ctors
                    .iter()
                    .map(|(c, fs)| (c.clone(), self.anonymous(fs)))
                    .collect(),
                sel: sel.clone(),
            },
            Ty::Fn(a, b) => Shape::Fn(Box::new(self.shape(a)), Box::new(self.shape(b))),
            Ty::Unit => Shape::Unit,
            Ty::Change => Shape::Change,
            Ty::Open(open) => open.escaped(),
        }
    }

    fn anonymous(&mut self, fields: &[(String, Ty)]) -> Vec<(String, Shape)> {
        fields
            .iter()
            .map(|(n, t)| (n.clone(), self.shape(t)))
            .collect()
    }
}
