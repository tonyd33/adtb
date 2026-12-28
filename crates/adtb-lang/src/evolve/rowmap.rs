use std::sync::OnceLock;

use super::model::Model;
use super::*;
use crate::ids::{CatCtorId, CatFieldId, CatIndexId};
use crate::norm::NormalQuery;

/// A function of one row, normalised against the schema it checks in.
#[derive(Debug)]
pub struct RowFn {
    pub schema: Schema,
    /// Its one parameter is the row.
    pub query: NormalQuery,
    reads: crate::reads::ReadSet,
}

impl RowFn {
    /// Returns the row function of `q`, a function of one row checked against `compiled`.
    ///
    /// Fail when `q` does not normalise, or its read set passes its limit.
    pub fn checked(
        compiled: &Compiled<impl check::AsSchema>,
        q: &check::Query,
    ) -> Result<RowFn, crate::norm::Error> {
        let kind = crate::capability::RootKind::Query;
        Ok(RowFn {
            schema: compiled.schema().clone(),
            query: crate::norm::registered(compiled, q.terms(), q.term(), kind)?,
            reads: crate::reads::of(compiled, q.source()).map_err(|s| crate::norm::Error {
                root: crate::norm::Root::Query,
                cause: crate::norm::Cause::TooLarge(Some(s)),
            })?,
        })
    }

    /// Returns what it reads by inspection as checked.
    pub fn reads(&self) -> &crate::reads::ReadSet {
        &self.reads
    }
}

/// A field a constructor's rows copy to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopiedField {
    pub ctor: u32,
    pub from: CatFieldId,
    pub to: CatFieldId,
}

/// What an unnest makes of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unnested {
    /// The constructor the last field of a row holds.
    pub inner: CatCtorId,
    /// The constructor such a row becomes one of.
    pub product: CatCtorId,
}

/// How an operator moves the rows of the relations over type `def` beyond what each field and
/// constructor it keeps carries by id.
///
/// Type and constructor indexes are those of the schema before the operator; catalog ids of
/// fields and constructors the operator gives are those of the schema after it.
#[derive(Debug)]
pub enum RowMap {
    /// Field `field` of each row of constructors `ctors` takes the value of `fill` at the row.
    Fill {
        def: TypeId,
        ctors: Vec<u32>,
        field: CatFieldId,
        fill: RowFn,
    },
    /// Each row of a constructor takes into field `to` the value of its field `from`, for each of
    /// `copied`.
    Copy {
        def: TypeId,
        copied: Vec<CopiedField>,
    },
    /// Each row of constructors `from` becomes the value of `routing` at the row, whose
    /// constructors and fields have the ids of the schema after the operator.
    Route {
        def: TypeId,
        from: Vec<u32>,
        routing: RowFn,
    },
    /// Each row of a constructor of `rows` becomes a row of constructor `into`, field
    /// `discriminator` holding the constructor of the discriminator's sum `rows` pairs it with,
    /// and every other field of `into` the row's field `rows` pairs it with, or of its id.
    Merge {
        def: TypeId,
        into: CatCtorId,
        discriminator: CatFieldId,
        rows: Vec<Merged>,
    },
    /// Each row of a constructor of `from` becomes a row of constructor `into`, whose last field
    /// holds the constructor of its sum `from` pairs it with, with the row's fields after the
    /// header in order, and whose other fields are the row's of the same id.
    Nest {
        def: TypeId,
        into: CatCtorId,
        from: Vec<(u32, CatCtorId)>,
    },
    /// Each row of constructor `from` becomes a row of the constructor `products` pairs with the
    /// constructor its last field holds, that value's fields after the header in order.
    Unnest {
        def: TypeId,
        from: u32,
        products: Vec<Unnested>,
    },
    /// Each field typed `Key` of relation `relation`, in any type, takes the new key of the row
    /// its old key names.
    Rekey { relation: RelId },
}

impl RowMap {
    /// Returns the type whose constructors' rows the map moves, when it names one.
    pub fn def(&self) -> Option<TypeId> {
        match self {
            RowMap::Fill { def, .. }
            | RowMap::Copy { def, .. }
            | RowMap::Route { def, .. }
            | RowMap::Merge { def, .. }
            | RowMap::Nest { def, .. }
            | RowMap::Unnest { def, .. } => Some(*def),
            RowMap::Rekey { .. } => None,
        }
    }
}

/// A field with the field it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldTaken {
    pub field: CatFieldId,
    pub from: CatFieldId,
}

/// The rows of constructor `from` in a merge: the discriminator's constructor `tag` they take,
/// and each field of the merged constructor `fields` pairs with a field of `from`.
#[derive(Clone, Debug)]
pub struct Merged {
    from: u32,
    tag: CatCtorId,
    fields: Vec<FieldTaken>,
}

impl Merged {
    pub(crate) fn new(from: u32, tag: CatCtorId, fields: Vec<FieldTaken>) -> Merged {
        Merged { from, tag, fields }
    }

    pub fn from(&self) -> u32 {
        self.from
    }

    pub fn tag(&self) -> CatCtorId {
        self.tag
    }

    /// Returns each field of the merged constructor with the field of `from` it takes.
    pub fn fields(&self) -> &[FieldTaken] {
        &self.fields
    }
}

/// The steps of one operator, or why they fail.
pub type OpSteps = Result<Vec<Step>, Vec<Diag>>;

/// What a step leaves.
#[derive(Clone, Debug)]
pub struct After {
    model: Option<Arc<Model>>,
    source: OnceLock<Source>,
}

impl After {
    pub(super) fn of(model: Model) -> After {
        After {
            model: Some(Arc::new(model)),
            source: OnceLock::new(),
        }
    }

    /// Returns the source it leaves.
    pub fn source(&self) -> &Source {
        self.source.get_or_init(|| {
            let model = self.model.as_ref();
            model
                .expect("a step leaves a source or a model")
                .replay_source()
        })
    }

    /// Returns the schema of the source it leaves.
    pub fn schema(&self) -> Result<Schema, Vec<FileDiag>> {
        let Some(model) = &self.model else {
            return self.source().schema();
        };
        let schema = model.schema(&model.ahead_inputs());
        #[cfg(any(test, feature = "testing"))]
        if crate::sampled::STEPS.due() {
            assert_eq!(
                crate::limit::uncharged(|| self.source().schema()),
                schema,
                "a step's schema is its source's"
            );
        }
        schema
    }
}

impl From<Source> for After {
    fn from(source: Source) -> After {
        After {
            model: None,
            source: OnceLock::from(source),
        }
    }
}

/// One step of applying an operator: what it leaves, how it moves rows, and the operator it
/// applies, as applying it resolved it, when it applies one.
#[derive(Debug)]
pub struct Step {
    pub after: After,
    pub maps: Vec<RowMap>,
    pub applied: Option<ResolvedOp>,
    images: BTreeMap<u64, Vec<u64>>,
}

impl Step {
    /// Returns the step to `after` moving rows by `maps` and applying `applied`, where each
    /// unique and index of `images` the step gives a new id is the image of the clauses it lists,
    /// each by its catalog id.
    pub fn new(
        after: After,
        maps: Vec<RowMap>,
        applied: Option<ResolvedOp>,
        images: BTreeMap<u64, Vec<u64>>,
    ) -> Step {
        Step {
            after,
            maps,
            applied,
            images,
        }
    }

    /// Returns whether the unique or index `id`, given a new id by the step, is the image of
    /// clause `source`: a structural operator re-scoped, replaced or narrowed `source` into it.
    pub fn is_image_of(&self, id: CatIndexId, source: CatIndexId) -> bool {
        self.images
            .get(&id.raw())
            .is_some_and(|was| was.contains(&source.raw()))
    }
}
