use super::key_field_ty;
use crate::schema::{Schema, TypeDefKind};
use crate::types::{Base, CtorSet, Fields, RelRef, Ty};

/// The shape of the values of a type, as their textual syntax needs it.
#[derive(Clone, Debug, PartialEq)]
pub enum Form {
    Base(Base),
    Uuid,
    /// A newtype other than `Uuid`, by name.
    Newtype {
        name: String,
        base: Box<Form>,
    },
    /// A `Span`, by the form of its points.
    Span(Box<Form>),
    /// A sum's constructors in index order, and the constructors a value may take when the type
    /// restricts them.
    Sum {
        ctors: Vec<Ctor>,
        allowed: Option<CtorSet>,
    },
    /// The names of the constructors of a tag's sum, in index order.
    Tag(Vec<String>),
    /// An anonymous record, its fields sorted by name, printed in the order written.
    Record(Named),
    Unit,
    Key {
        rel: String,
        value: KeyForm,
    },
    Set {
        elem: Box<Form>,
        nonempty: bool,
    },
    /// A type with no textual syntax: a type parameter, a function, a group or a change.
    Opaque,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ctor {
    pub name: String,
    /// The fields in the order a value holds them: header fields first, each in declaration
    /// order, or an anonymous sum's sorted by name.
    pub fields: Named,
}

#[derive(Clone, Debug, PartialEq)]
pub enum KeyForm {
    One(Box<Form>),
    /// The fields of a composite key, in the order the key declares them.
    Fields(Named),
}

/// Named fields in the order a value holds them, with the order they print in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Named {
    fields: Vec<(String, Form)>,
    printed: Vec<usize>,
    /// How many of the last fields text may leave out, each an integer that then is 0.
    pub(super) elided: usize,
}

impl Named {
    /// Returns `fields`, printed in the order given.
    pub fn new(fields: Vec<(String, Form)>) -> Named {
        Named {
            printed: (0..fields.len()).collect(),
            fields,
            elided: 0,
        }
    }

    /// Returns `fields`, given in the order written, held sorted by name and printed in the
    /// order given.
    pub fn written(fields: Vec<(String, Form)>) -> Named {
        let mut held: Vec<usize> = (0..fields.len()).collect();
        held.sort_by(|&a, &b| fields[a].0.cmp(&fields[b].0));
        let mut printed = vec![0; fields.len()];
        for (at, &w) in held.iter().enumerate() {
            printed[w] = at;
        }
        Named {
            fields: held.iter().map(|&w| fields[w].clone()).collect(),
            printed,
            elided: 0,
        }
    }

    /// Returns the fields, each with its position in the order a value holds them, in the order
    /// they print in.
    pub fn printed(&self) -> impl Iterator<Item = (usize, &(String, Form))> {
        (self.printed.iter()).map(|&at| (at, &self.fields[at]))
    }
}

impl std::ops::Deref for Named {
    type Target = [(String, Form)];

    fn deref(&self) -> &[(String, Form)] {
        &self.fields
    }
}

/// Returns the form of fields `fs`, printed in the order written.
fn fields_of(schema: &Schema, fs: &Fields) -> Named {
    Named {
        fields: (fs.iter())
            .map(|(n, t)| (n.clone(), Form::of(schema, t)))
            .collect(),
        printed: fs.written().map(|(at, _)| at).collect(),
        elided: 0,
    }
}

impl Form {
    /// Returns the form of the values of `ty`, a type of `schema`.
    pub fn of(schema: &Schema, ty: &Ty) -> Form {
        match ty {
            Ty::Base(b) => Form::Base(*b),
            Ty::Data { def, args, ctors } => {
                let d = schema.ty(*def);
                match &d.kind {
                    TypeDefKind::Newtype { .. } if *def == schema.prelude().uuid() => Form::Uuid,
                    TypeDefKind::Newtype { base, .. } => Form::Newtype {
                        name: d.name.clone(),
                        base: Box::new(Form::of(schema, &base.subst(args))),
                    },
                    TypeDefKind::Sum { .. } if *def == schema.prelude().span() => {
                        Form::Span(Box::new(Form::of(schema, &args[0])))
                    }
                    TypeDefKind::Sum {
                        header, ctors: all, ..
                    } => Form::Sum {
                        ctors: all
                            .iter()
                            .map(|c| Ctor {
                                name: c.name.clone(),
                                fields: Named {
                                    // A build of format 11 wrote a position with no history.
                                    elided: usize::from(*def == schema.prelude().position()),
                                    ..Named::new(
                                        (header.iter().chain(&c.fields))
                                            .map(|f| {
                                                let ty = f.ty.subst(args);
                                                (f.name.clone(), Form::of(schema, &ty))
                                            })
                                            .collect(),
                                    )
                                },
                            })
                            .collect(),
                        allowed: ctors.clone(),
                    },
                }
            }
            Ty::Sum { ctors, sel } => Form::Sum {
                ctors: ctors
                    .iter()
                    .map(|(name, fs)| Ctor {
                        name: name.clone(),
                        fields: fields_of(schema, fs),
                    })
                    .collect(),
                allowed: sel.clone(),
            },
            Ty::Tag(inner) => match inner.as_ref() {
                Ty::Data { def, .. } => Form::Tag(
                    schema
                        .ty(*def)
                        .ctors()
                        .iter()
                        .map(|c| c.name.clone())
                        .collect(),
                ),
                Ty::Sum { ctors, .. } => Form::Tag(ctors.iter().map(|(n, _)| n.clone()).collect()),
                _ => Form::Opaque,
            },
            Ty::Record(fs) => Form::Record(fields_of(schema, fs)),
            Ty::Unit => Form::Unit,
            Ty::Key {
                rel: RelRef::Ahead(_),
                ..
            } => Form::Record(Named::default()),
            Ty::Key {
                rel: RelRef::Declared(rel),
                ..
            } => {
                let r = schema.relation(*rel);
                let value = match r.key.as_slice() {
                    [f] => KeyForm::One(Box::new(Form::of(schema, &key_field_ty(schema, *rel, f)))),
                    names => KeyForm::Fields(Named::new(
                        (names.iter())
                            .map(|f| {
                                let ty = key_field_ty(schema, *rel, f);
                                (f.clone(), Form::of(schema, &ty))
                            })
                            .collect(),
                    )),
                };
                Form::Key {
                    rel: r.name.clone(),
                    value,
                }
            }
            Ty::Set(t) => Form::Set {
                elem: Box::new(Form::of(schema, t)),
                nonempty: false,
            },
            Ty::NonEmpty(t) => Form::Set {
                elem: Box::new(Form::of(schema, t)),
                nonempty: true,
            },
            Ty::Param(_) | Ty::Group(..) | Ty::Fn(..) | Ty::Change | Ty::Open(_) => Form::Opaque,
        }
    }

    /// Returns whether every value of the form has a textual syntax.
    pub fn has_syntax(&self) -> bool {
        match self {
            Form::Opaque => false,
            Form::Base(_) | Form::Uuid | Form::Tag(_) | Form::Unit => true,
            Form::Newtype { base: f, .. } | Form::Span(f) | Form::Set { elem: f, .. } => {
                f.has_syntax()
            }
            Form::Key {
                value: KeyForm::One(f),
                ..
            } => f.has_syntax(),
            Form::Record(fs)
            | Form::Key {
                value: KeyForm::Fields(fs),
                ..
            } => fs.iter().all(|(_, f)| f.has_syntax()),
            Form::Sum { ctors, .. } => ctors
                .iter()
                .all(|c| c.fields.iter().all(|(_, f)| f.has_syntax())),
        }
    }
}
