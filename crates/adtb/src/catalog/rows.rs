use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use adtb_lang::ast::{Decl, RelationClause, RelationDecl};
use adtb_lang::canon::canonical_term;
use adtb_lang::check::Compiled;
use adtb_lang::evolve::{Code, Source};
use adtb_lang::ids::{
    BESIDE, CatIndexId, CatRelId, CatalogIds, EngineRel, ImpliedId, Rule, SetId, engine_ctor as k,
    engine_rel,
};
use adtb_lang::kernel::{IndexFieldAt, PathStep};
use adtb_lang::lex::lex;
use adtb_lang::schema::{
    DefaultValue, File, IndexDef, RuleName, Schema, ScopePart, Stage, TypeDefKind, Uniqueness,
    anonymous_row, field_path,
};
use adtb_lang::span::{FileId, Span};
use adtb_lang::textual::key_names;
use adtb_lang::types::{CtorSet, FnId, RelId, Ty, TypeId};

use crate::exec::RowStep;
use crate::exec::{self, Broken};
use crate::key::Value;
use crate::plan::{Element, declared_elements, repr};

use super::codec::{
    Codec, Decode, Field, MIGRATION_APPLIED, MIGRATION_HASH, MIGRATION_TEXT, MIGRATION_VERSION,
    MigrationRow, Sum,
};
use super::described::{
    AGGREGATE_BODY, AGGREGATE_HEAD, COMPUTED_DROPPED, COMPUTED_FIELD_TYPE, COMPUTED_ID,
    COMPUTED_NAME, COMPUTED_RELATION, COMPUTED_TEXT, CONSTRAINT_DROPPED, CONSTRAINT_ID,
    CONSTRAINT_MODULE, CONSTRAINT_NAME, CONSTRAINT_STAGE, CONSTRAINT_TEXT, CONSTRUCTOR_DROPPED,
    CONSTRUCTOR_ID, CONSTRUCTOR_NAME, CONSTRUCTOR_POSITION, CONSTRUCTOR_SUM, CTOR_STATE_CTOR,
    CTOR_STATE_RELATION, CTOR_STATE_STAGE, ComputedRow, ConstraintRow, ConstructorRow,
    CtorStateRow, DEFAULT_DROPPED, DEFAULT_FIELD, DEFAULT_ID, DEFAULT_RELATION, DEFAULT_TEXT,
    DefaultRow, FIELD_CTOR, FIELD_HEADER_HEAD, FIELD_PAYLOAD_HEAD, FIELD_SUM, FieldRow,
    FunctionRow, HOST_HEAD, HOST_SYMBOL, HOST_VERSION, INDEX_CLAUSE, INDEX_CTOR_CTOR,
    INDEX_CTOR_INDEX, INDEX_DROPPED, INDEX_ID, INDEX_KIND, INDEX_RELATION, IndexCtorRow, IndexRow,
    LANGUAGE_BODY, LANGUAGE_HEAD, NAMED_SET_DROPPED, NAMED_SET_ID, NAMED_SET_NAME,
    NAMED_SET_RELATION, NamedSetRow, RELATION_DROPPED, RELATION_ID, RELATION_KIND, RELATION_MODULE,
    RELATION_NAME, RELATION_SUM, RelationRow, SET_MEMBER_CTOR, SET_MEMBER_SET, SetMemberRow,
    TYPE_NEWTYPE_HEAD, TYPE_ORDERED, TYPE_OVER, TYPE_SUM_HEAD, TypeRow, VALUE_STATE_CTOR,
    VALUE_STATE_STAGE, ValueStateRow,
};
use super::ids::{CatCtorId, engine_relation, held_id, type_ctor_id};
use super::operators::{
    MIGRATION_OP_MIGRATION, MIGRATION_OP_OP, MIGRATION_OP_ORDINAL, OP_CLAUSE_BODY,
    OP_CLAUSE_CLAUSE, OP_CLAUSE_MIGRATION, OP_CLAUSE_ORDINAL,
};
use super::{oplog, values};

/// Rows of relations, each with its constructor index and as a heap of that constructor holds it.
pub(crate) type Rows = BTreeMap<RelId, Vec<StoredRow>>;

/// The relations of `catalog::` whose rows are a function of the log alone, but
/// `catalog::migrations`, a row of which also holds when its migration applied.
pub(super) const LOGGED: [EngineRel; 16] = [
    engine_rel::TYPES,
    engine_rel::CONSTRUCTORS,
    engine_rel::CTOR_STATES,
    engine_rel::VALUE_STATES,
    engine_rel::FIELDS,
    engine_rel::RELATIONS,
    engine_rel::NAMED_SETS,
    engine_rel::SET_MEMBERS,
    engine_rel::INDEXES,
    engine_rel::INDEX_CTORS,
    engine_rel::CONSTRAINTS,
    engine_rel::FUNCTIONS,
    engine_rel::DEFAULTS,
    engine_rel::COMPUTED,
    engine_rel::MIGRATION_OPS,
    engine_rel::MIGRATION_CLAUSES,
];

/// Returns no row of each relation of [`LOGGED`].
fn unfilled(schema: &Schema) -> Rows {
    LOGGED
        .iter()
        .map(|r| (engine_relation(schema, *r), Vec::new()))
        .collect()
}

/// Returns the rows `catalog::` relations hold for the objects of the schema of `compiled`,
/// built from `source`, that have catalog ids, with every relation of the schema present, each
/// index element that is not a field path as `texts` holds it.
#[cfg(test)]
pub(crate) fn declared(compiled: &Compiled, source: &Source, texts: &ElementTexts) -> Rows {
    let schema = compiled.committed();
    let mut rows = objects_of(schema.ids(), compiled, source, texts);
    for l in source.log() {
        let ops = oplog::operators(&oplog::LOG, source, l.number());
        add_operators(schema, source, l.number(), &ops, &mut rows);
    }
    for (r, _) in schema.ids().relation_ids() {
        rows.entry(r).or_default();
    }
    rows
}

/// Returns the rows [`objects_of`] returns of the objects outside the engine's modules, whose own
/// every version holds alike.
///
/// Preconditions: as for [`objects_of`].
pub(super) fn objects(compiled: &Compiled, source: &Source, texts: &ElementTexts) -> Rows {
    let ids = compiled.committed().ids().declared();
    objects_of(&ids, compiled, source, texts)
}

/// Returns the rows `catalog::` relations hold for the objects of `source`, whose schema and
/// program are `compiled`, whose ids `ids` holds, and of each constructor of every sum a field of
/// the schema holds, with every relation of [`LOGGED`] present.
///
/// Preconditions:
/// - `compiled` is the check of `source`.
pub(super) fn objects_of(
    ids: &CatalogIds,
    compiled: &Compiled,
    source: &Source,
    texts: &ElementTexts,
) -> Rows {
    let schema = compiled.committed();
    let mut b = Builder {
        ids,
        ..Builder::new(schema, source)
    };
    b.types();
    b.ctors();
    b.fields();
    b.relations();
    b.sets();
    b.indexes(texts);
    b.constraints(texts);
    b.defaults();
    b.computed();
    b.ctor_states();
    b.value_states();
    b.functions(compiled);
    b.rows
}

/// Returns the row of `catalog::migrations` for the last migration of `source`, whose hash is
/// `hash`, applied at `applied` microseconds since 1970-01-01T00:00:00Z, or no row if the log is
/// empty.
pub(super) fn applied_hash(
    schema: &Schema,
    source: &Source,
    hash: oplog::Hash,
    applied: i64,
) -> Rows {
    let mut rows = Rows::new();
    if let Some(m) = source.log().last() {
        let codec = Codec::<MigrationRow>::new(schema);
        let row = codec.encode(
            k::MIGRATION,
            [
                (MIGRATION_VERSION, key(m.number())),
                (MIGRATION_HASH, Value::Bytes(hash.to_vec())),
                (MIGRATION_TEXT, Value::Text(m.text().to_string())),
                (MIGRATION_APPLIED, Value::Instant(applied)),
            ],
        );
        rows.insert(codec.relation(), vec![row]);
    }
    rows
}

pub(super) fn recorded(
    schema: &Schema,
    source: &Source,
    ops: &[oplog::OperatorRow],
    hash: oplog::Hash,
    applied: i64,
) -> Rows {
    let mut rows = applied_hash(schema, source, hash, applied);
    add_operators(schema, source, source.version(), ops, &mut rows);
    rows
}

/// Add to `rows` the rows of `catalog::migration_ops` and `catalog::migration_clauses` of
/// migration `version` of `source`, whose operators are `ops`.
pub(super) fn add_operators(
    schema: &Schema,
    source: &Source,
    version: u64,
    ops: &[oplog::OperatorRow],
    rows: &mut Rows,
) {
    let mut b = Builder::new(schema, source);
    b.migration(&oplog::LOG, version, ops);
    for (r, added) in b.rows {
        if !added.is_empty() {
            rows.entry(r).or_default().extend(added);
        }
    }
}

/// A stored row of a relation: its constructor and its fields.
pub(super) type StoredRow = (u32, Vec<Value>);

/// The rows of a relation before a migration, those of the objects it drops apart.
#[derive(Default)]
pub(super) struct Before<'r> {
    /// The rows of the other objects.
    pub(super) kept: Vec<&'r StoredRow>,
    /// The stored row of each object it drops.
    pub(super) dropped: Vec<StoredRow>,
    /// Those rows with `dropped` set to the version where they held `None`.
    pub(super) marked: Vec<StoredRow>,
}

impl<'r> Before<'r> {
    /// Returns `before` apart, where `before` and `after` are the rows [`objects_of`] gives for `r`
    /// before and after migration `version` and `stored` reads those the file holds of `r`. Calls
    /// `stored` only when `after` lacks an object of `before`, and drops none of a relation that is
    /// not keyed by id or keeps no row of a dropped object.
    pub(super) fn of<E>(
        schema: &Schema,
        r: RelId,
        before: &'r [StoredRow],
        after: &[StoredRow],
        version: u64,
        stored: impl FnOnce() -> Result<Vec<StoredRow>, E>,
    ) -> Result<Before<'r>, E> {
        let mut out = Before {
            kept: before.iter().collect(),
            ..Before::default()
        };
        let Some(at) = dropped_at(schema, r) else {
            return Ok(out);
        };
        let id = |(c, row): &StoredRow| row[at[*c as usize].id].clone();
        let held: HashSet<Value> = after.iter().map(id).collect();
        let indexes = engine_relation(schema, engine_rel::INDEXES);
        // The id of an index a reference has beside one with a path comes back with it, so its row
        // goes.
        let returns =
            |id: &Value| r == indexes && matches!(id, Value::I64(n) if *n >= BESIDE.cast_signed());
        let gone: HashSet<Value> = (before.iter().map(id))
            .filter(|id| !held.contains(id) && !returns(id))
            .collect();
        if gone.is_empty() {
            return Ok(out);
        }
        out.kept.retain(|row| !gone.contains(&id(row)));
        out.dropped = stored()?;
        out.dropped.retain(|row| gone.contains(&id(row)));
        out.marked.clone_from(&out.dropped);
        for (c, row) in &mut out.marked {
            let dropped = &mut row[at[*c as usize].dropped];
            if *dropped == values::none() {
                *dropped = values::some(key(version));
            }
        }
        Ok(out)
    }
}

/// Returns the rows of `rows`, stored rows of `r`, whose objects the version holds: for a
/// relation that keeps the rows of dropped objects, those whose `dropped` is `None`.
#[cfg(test)]
pub(super) fn live(schema: &Schema, r: RelId, rows: Vec<StoredRow>) -> Vec<StoredRow> {
    let Some(at) = dropped_at(schema, r) else {
        return rows;
    };
    rows.into_iter()
        .filter(|(c, row)| row[at[*c as usize].dropped] == values::none())
        .collect()
}

/// The places of the `id` and `dropped` fields in a row.
#[derive(Clone, Copy)]
pub(super) struct DroppedAt {
    id: usize,
    pub(super) dropped: usize,
}

/// Returns the place of the `id` and `dropped` fields in a row of each constructor of `r`, by
/// constructor, when `r` is keyed by `id` and every constructor holds `dropped`.
pub(super) fn dropped_at(schema: &Schema, r: RelId) -> Option<Vec<DroppedAt>> {
    if key_names(schema, r) != ["id"] {
        return None;
    }
    let n = schema.ty(schema.relation(r).elem_def).ctors().len() as u32;
    (0..n)
        .map(|c| {
            let fields = exec::row(schema, r, c);
            let at = |name: &str| fields.iter().position(|(f, _)| f == name);
            Some(DroppedAt {
                id: at("id")?,
                dropped: at("dropped")?,
            })
        })
        .collect()
}

/// One index of a relation, as the engine stores it.
#[derive(Clone, Debug)]
pub(crate) struct IndexSpec {
    pub id: CatIndexId,
    pub relation: RelId,
    pub unique: bool,
    /// Constructor indexes, in order.
    pub ctors: Vec<u32>,
    pub elements: Vec<Element>,
    kind: CatCtorId,
    /// The clause as the catalog writes it.
    pub clause: String,
}

impl IndexSpec {
    /// Returns the key index `id` of relation `r` of `schema` over `fields`.
    pub(crate) fn key(schema: &Schema, r: RelId, id: CatIndexId, fields: Vec<String>) -> IndexSpec {
        let clause = key_clause(&fields);
        IndexSpec {
            id,
            relation: r,
            unique: true,
            ctors: all_ctors(schema, r),
            elements: fields.into_iter().map(Element::Field).collect(),
            kind: k::INDEX_PRIMARY_KEY,
            clause,
        }
    }
}

/// What declares an index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Indexed {
    Relation(RelId),
    View(FnId),
}

/// The canonical source text of each declared index element, by relation variable or stored view,
/// index position and element position.
#[derive(Clone, Debug, Default)]
pub(crate) struct ElementTexts(BTreeMap<IndexFieldAt<Indexed>, String>);

impl ElementTexts {
    /// Returns the texts of the index elements of `schema`, the schema `source` builds.
    ///
    /// Fail with [`super::Broken::Unnamed`] when an element writes a name the source does not
    /// resolve.
    pub(crate) fn of(source: &Source, schema: &Schema) -> Result<ElementTexts, super::Error> {
        let mut names = None;
        let mut texts = BTreeMap::new();
        let mut files = BTreeMap::new();
        let relations = schema.ids().index_ids().map(|((r, i), _)| {
            let rel = schema.relation(r);
            (
                Indexed::Relation(r),
                i,
                &rel.indexes[i],
                rel.file,
                &rel.name,
            )
        });
        let views = schema.ids().view_ids().flat_map(|(f, _)| {
            let view = schema.function(f);
            let file = view.stored.as_ref().map(|(file, _)| *file);
            let file = file.unwrap_or_else(|| panic!("`{}` with an id is stored", view.name));
            let at = view.indexes().iter().enumerate();
            at.map(move |(i, def)| (Indexed::View(f), i, def, file, &view.name))
        });
        for (owner, i, def, file, name) in relations.chain(views) {
            for (j, e) in def.fields.iter().enumerate() {
                let at = IndexFieldAt {
                    of: owner,
                    index: i,
                    field: j,
                };
                if let Some(path) = field_path(e) {
                    texts.insert(at, path);
                    continue;
                }
                let names = names.get_or_insert_with(|| {
                    source.names().unwrap_or_else(|ds| {
                        panic!("the source of a built schema names its objects: {ds:?}")
                    })
                });
                let names = names.get(file.get() as usize).unwrap_or_else(|| {
                    panic!(
                        "an index element of `{name}` is not a field path and has no source file"
                    )
                });
                let text = files.entry(file).or_insert_with(|| source.file_text(file));
                let canonical = canonical_term(text, e.span, names)
                    .map_err(|u| super::Error::from(super::Broken::Unnamed(u)))?;
                texts.insert(at, canonical);
            }
        }
        Ok(ElementTexts(texts))
    }

    /// Returns the text of element `j` of declared index `i` of `r`.
    pub(super) fn get(&self, r: RelId, i: usize, j: usize) -> String {
        self.of_index(Indexed::Relation(r), i, j)
    }

    fn of_index(&self, owner: Indexed, i: usize, j: usize) -> String {
        self.0
            .get(&IndexFieldAt { of: owner, index: i, field: j })
            .unwrap_or_else(|| {
                panic!("every declared index element has a canonical text, and element {j} of index {i} of {owner:?} has none")
            })
            .clone()
    }
}

/// A row of `catalog::indexes`.
struct IndexRowOf {
    id: CatIndexId,
    relation: CatRelId,
    kind: CatCtorId,
    clause: String,
    ctors: Vec<CatCtorId>,
}

/// Returns the row of each key, unique and index of each stored view of `schema`, each element
/// that is not a field path as `texts` holds it.
fn view_indexes(schema: &Schema, texts: &ElementTexts) -> Vec<IndexRowOf> {
    let mut out = Vec::new();
    for (f, relation) in schema.ids().view_ids() {
        let view = schema.function(f);
        let Some((_, store)) = &view.stored else {
            panic!(
                "a stored view with an id is stored, and `{}` is not",
                view.name
            )
        };
        let ids = schema.ids();
        let td = match &view.result {
            Ty::Set(row) => match &**row {
                Ty::Data { def, .. } => Some(schema.ty(*def)),
                _ => None,
            },
            _ => panic!("a stored view returns a set, and `{}` does not", view.name),
        };
        let ctors = |scope: Option<&CtorSet>| match td {
            Some(td) => (td.ctor_refs())
                .filter(|c| scope.is_none_or(|s| s.contains(&c.index())))
                .map(|c| held_id(ids.ctor_id(c)))
                .collect(),
            None => vec![held_id(ids.view_ctor_id(f))],
        };
        let keyed = store.clauses.iter().filter_map(|c| match c {
            RelationClause::Key(names, _) => Some(names.iter().map(|n| &n.text)),
            _ => None,
        });
        if let Some(id) = ids.view_key_id(f) {
            let clause = key_clause(&keyed.flatten().collect::<Vec<_>>());
            out.push(IndexRowOf {
                id,
                relation,
                kind: k::INDEX_PRIMARY_KEY,
                clause,
                ctors: ctors(None),
            });
        }
        for (i, def) in view.indexes().iter().enumerate() {
            let Some(id) = ids.view_index_id(f, i) else {
                panic!(
                    "each index of a stored view has an id, and {i} of `{}` has none",
                    view.name
                )
            };
            let fields: Vec<String> = (0..def.fields.len())
                .map(|j| texts.of_index(Indexed::View(f), i, j))
                .collect();
            let clause = written_clause(def, &fields, |p| match (*p, td) {
                (ScopePart::Ctor(c), Some(td)) => td.ctors()[c as usize].name.clone(),
                _ => panic!("a stored view's index scope names constructors of its rows"),
            });
            out.push(IndexRowOf {
                id,
                relation,
                kind: index_kind(def),
                clause,
                ctors: ctors(def.scope.as_ref()),
            });
        }
    }
    out
}

fn key_clause(fields: &[impl AsRef<str>]) -> String {
    let fields: Vec<&str> = fields.iter().map(AsRef::as_ref).collect();
    if let [k] = fields.as_slice() {
        format!("key {k}")
    } else {
        format!("key ({})", fields.join(", "))
    }
}

fn index_kind(def: &IndexDef) -> CatCtorId {
    match (def.unique, def.interval) {
        (Uniqueness::Promised | Uniqueness::Deprecated, _) => k::INDEX_UNIQUE,
        (Uniqueness::Plain, true) => k::INDEX_INTERVAL,
        (Uniqueness::Plain, false) => k::INDEX_PLAIN,
    }
}

/// Returns every index of the relations of `schema` with catalog ids, by index id: the key
/// indexes, the declared uniques and indexes, and the implied indexes, each element that is not a
/// field path as `texts` holds it.
pub(crate) fn indexes(schema: &Schema, texts: &ElementTexts) -> BTreeMap<CatIndexId, IndexSpec> {
    indexes_of(schema, schema.ids(), texts)
}

/// Returns those of [`indexes`] whose ids `ids` holds.
fn indexes_of(
    schema: &Schema,
    ids: &CatalogIds,
    texts: &ElementTexts,
) -> BTreeMap<CatIndexId, IndexSpec> {
    let mut out = BTreeMap::new();
    for (r, id) in ids.key_ids() {
        out.insert(
            id,
            IndexSpec::key(schema, r, id, schema.relation(r).key.clone()),
        );
    }
    for ((r, i), id) in ids.index_ids() {
        let def = &schema.relation(r).indexes[i];
        let fields: Vec<String> = (0..def.fields.len()).map(|j| texts.get(r, i, j)).collect();
        let elements = declared_elements(i, def);
        let spec = IndexSpec {
            id,
            relation: r,
            unique: def.unique != Uniqueness::Plain,
            ctors: def.scope.clone().unwrap_or_else(|| all_ctors(schema, r)),
            clause: clause(schema, r, def, &fields),
            elements,
            kind: index_kind(def),
        };
        out.insert(id, spec);
    }
    for ImpliedId {
        rel: r,
        field: f,
        id,
    } in ids.implied_ids()
    {
        let (ctor, field) = (f.ctor(), &schema.ty(f.def()).field_def(f).name);
        let ctors = ctor.map_or_else(|| all_ctors(schema, r), |c| vec![c]);
        let clause = match ctor {
            None => format!("index ({field})"),
            Some(c) => {
                let td = schema.ty(schema.relation(r).elem_def);
                format!("index ({field}) in {}", td.ctors()[c as usize].name)
            }
        };
        let spec = IndexSpec {
            id,
            relation: r,
            unique: false,
            ctors,
            elements: vec![Element::Field(field.to_string())],
            kind: k::INDEX_IMPLIED,
            clause,
        };
        out.insert(id, spec);
    }
    out
}

/// An index of a schema: its relation, whether it is unique and its constructors.
pub(super) struct IndexHead {
    pub(super) rel: RelId,
    pub(super) unique: bool,
    pub(super) ctors: Vec<u32>,
}

/// Returns every index of `schema` with a catalog id, by index id.
pub(super) fn index_heads(schema: &Schema) -> BTreeMap<u64, IndexHead> {
    let keys = schema.ids().key_ids().map(|(r, id)| {
        (
            id.raw(),
            IndexHead {
                rel: r,
                unique: true,
                ctors: all_ctors(schema, r),
            },
        )
    });
    let declared = schema.ids().index_ids().map(|((r, i), id)| {
        let def = &schema.relation(r).indexes[i];
        let ctors = def.scope.clone().unwrap_or_else(|| all_ctors(schema, r));
        (
            id.raw(),
            IndexHead {
                rel: r,
                unique: def.unique != Uniqueness::Plain,
                ctors,
            },
        )
    });
    let implied = schema.ids().implied_ids().map(
        |ImpliedId {
             rel: r,
             field: f,
             id,
         }| {
            let ctors = f.ctor().map_or_else(|| all_ctors(schema, r), |c| vec![c]);
            (
                id.raw(),
                IndexHead {
                    rel: r,
                    unique: false,
                    ctors,
                },
            )
        },
    );
    keys.chain(declared).chain(implied).collect()
}

/// Returns the steps of field path `path` through a row of the fields `row`, and the type of the
/// value it reaches.
///
/// Errors:
/// - `exec::Error::Internal` if `path` names no field or constructor at a step.
pub(super) fn path_steps(
    schema: &Schema,
    row: &[(String, Ty)],
    path: &[PathStep],
) -> Result<(Vec<RowStep>, Ty), exec::Error> {
    let Some((PathStep::Field(first), rest)) = path.split_first() else {
        return Err(Broken::PathStart(path.to_vec()).into());
    };
    let reached = |field: &str| Broken::PathValueField {
        path: path.to_vec(),
        field: field.into(),
    };
    let at = row
        .iter()
        .position(|(n, _)| n == first)
        .ok_or_else(|| Broken::PathRowField {
            path: path.to_vec(),
            field: first.clone(),
        })?;
    let mut steps = vec![RowStep::Field(at)];
    let mut ty = row[at].1.clone();
    let mut fields: Option<Vec<(String, Ty)>> = None;
    for step in rest {
        let name = match step {
            PathStep::Ctor(k) => {
                steps.push(RowStep::Ctor(*k));
                let mut ctors = exec::stored_ctors(schema, &repr(schema, &ty));
                if *k as usize >= ctors.len() {
                    return Err(Broken::PathCtor {
                        path: path.to_vec(),
                        ctor: *k,
                    }
                    .into());
                }
                fields = Some(ctors.swap_remove(*k as usize).1);
                continue;
            }
            PathStep::Field(name) => name,
        };
        let fs = match fields.take() {
            Some(fs) => fs,
            None => match repr(schema, &ty) {
                Ty::Record(fs) => fs.into(),
                t => match exec::stored_ctors(schema, &t).into_iter().next() {
                    Some((_, fs)) => fs,
                    None => return Err(reached(name).into()),
                },
            },
        };
        let at = fs
            .iter()
            .position(|(n, _)| n == name)
            .ok_or_else(|| reached(name))?;
        steps.push(RowStep::Field(at));
        ty = fs[at].1.clone();
    }
    Ok((steps, ty))
}

/// Returns the value `steps` reach in `row`, or `None` when a value on the way holds another
/// constructor than a step names.
///
/// Errors:
/// - `exec::Error::Corrupt` when a value on the way does not have the shape the steps
///   give it.
pub(super) fn at_path<'v>(
    row: &'v [Value],
    steps: &[RowStep],
) -> Result<Option<&'v Value>, exec::Error> {
    let corrupt = || exec::Error::from(exec::Rot::StoredPath(steps.to_vec()));
    let Some((first, rest)) = steps.split_first() else {
        return Ok(None);
    };
    let RowStep::Field(i) = first else {
        return Err(Broken::StepsStart(steps.to_vec()).into());
    };
    let mut at = row.get(*i).ok_or_else(corrupt)?;
    for step in rest {
        at = match (step, at) {
            (RowStep::Ctor(k), Value::Sum { ctor, .. }) => {
                if ctor != k {
                    return Ok(None);
                }
                at
            }
            (RowStep::Field(i), Value::Sum { fields, .. } | Value::Record(fields)) => {
                fields.get(*i).ok_or_else(corrupt)?
            }
            _ => return Err(corrupt()),
        };
    }
    Ok(Some(at))
}

fn all_ctors(schema: &Schema, r: RelId) -> Vec<u32> {
    let n = schema.ty(schema.relation(r).elem_def).ctors().len();
    (0..n as u32).collect()
}

fn clause(schema: &Schema, r: RelId, def: &IndexDef, fields: &[String]) -> String {
    let rel = schema.relation(r);
    let td = schema.ty(rel.elem_def);
    written_clause(def, fields, |p| match *p {
        ScopePart::Ctor(c) => td.ctors()[c as usize].name.clone(),
        ScopePart::Set(at) => rel.sets[at].name.clone(),
    })
}

/// Returns the clause of `def` over `fields`, each part of its written scope named by `name`.
fn written_clause(
    def: &IndexDef,
    fields: &[String],
    name: impl Fn(&ScopePart) -> String,
) -> String {
    let verb = match (def.unique, def.interval) {
        (Uniqueness::Promised | Uniqueness::Deprecated, _) => "unique",
        (Uniqueness::Plain, true) => "interval index",
        (Uniqueness::Plain, false) => "index",
    };
    let mut out = format!("{verb} ({})", fields.join(", "));
    if let Some(written) = def.written() {
        let names: Vec<String> = written.iter().map(name).collect();
        match names.as_slice() {
            [one] => out.push_str(&format!(" in {one}")),
            many => out.push_str(&format!(" in ({})", many.join(" | "))),
        }
    }
    out
}

/// The rows of the relations of [`LOGGED`] a build adds.
pub(super) struct Builder<'s> {
    schema: &'s Schema,
    /// The ids of the objects whose rows it adds.
    ids: &'s CatalogIds,
    source: &'s Source,
    /// The module files of `source`, by their position.
    files: OnceCell<Vec<File>>,
    rows: Rows,
}

impl<'s> Builder<'s> {
    /// Returns the build, no row added, of the rows of `source`, whose schema is `schema`.
    pub(super) fn new(schema: &'s Schema, source: &'s Source) -> Builder<'s> {
        Builder {
            schema,
            ids: schema.ids(),
            source,
            files: OnceCell::new(),
            rows: unfilled(schema),
        }
    }

    pub(super) fn into_rows(self) -> Rows {
        self.rows
    }
}

impl Builder<'_> {
    /// Returns the declaration of file `file` of `source`.
    fn decl(&self, file: FileId) -> Option<&Decl> {
        let files = self
            .files
            .get_or_init(|| self.source.files().expect("the source parses"));
        let (_, f) = files
            .get(file.get() as usize)
            .filter(|(id, _)| *id == file)?;
        f.decls.first()
    }

    /// Add the row of constructor `id` of `codec`'s relation holding `given`.
    fn put<T: Decode>(&mut self, codec: &Codec<T>, id: CatCtorId, given: Vec<(Field, Value)>) {
        let row = codec.encode(id, given);
        let rows = self.rows.get_mut(&codec.relation());
        rows.expect("`LOGGED` lists each relation a build fills")
            .push(row);
    }

    fn none(&self) -> Value {
        values::none()
    }

    /// Returns the value of `s` in sum field `stage` of `codec`'s relation.
    fn stage<T: Decode>(&self, codec: &Codec<T>, stage: Sum, s: Stage) -> Value {
        let id = match s {
            Stage::Declared => k::STAGE_DECLARED,
            Stage::Enabled => k::STAGE_ENABLED,
            Stage::Deprecated => k::STAGE_DEPRECATED,
        };
        tag(codec, stage, id)
    }

    fn module_of(&self, def: TypeId) -> Value {
        let td = self.schema.ty(def);
        Value::Text(self.schema.module(td.module).name.clone())
    }

    fn types(&mut self) {
        let codec = Codec::<TypeRow>::new(self.schema);
        for (def, id) in self.ids.type_ids() {
            let td = self.schema.ty(def);
            let (ctor, head, own) = match &td.kind {
                TypeDefKind::Sum { .. } => (
                    k::TYPE_SUM,
                    TYPE_SUM_HEAD,
                    (TYPE_ORDERED, values::boolean(td.ordered)),
                ),
                TypeDefKind::Newtype { base, .. } => {
                    let over = self.schema.show_ty_with(base, &td.params);
                    (
                        k::TYPE_NEWTYPE,
                        TYPE_NEWTYPE_HEAD,
                        (TYPE_OVER, Value::Text(over)),
                    )
                }
            };
            let fields = vec![
                (head.id(), key(id.raw())),
                (head.module(), self.module_of(def)),
                (head.name(), Value::Text(td.name.clone())),
                (head.params(), Value::I32(td.params.len() as i32)),
                (head.dropped(), self.none()),
                own,
            ];
            self.put(&codec, ctor, fields);
        }
        let ids = self.schema.ids();
        for (f, id) in ids
            .view_ids()
            .filter_map(|(f, _)| Some((f, ids.view_type_id(f)?)))
        {
            let view = &self.schema.functions[f.0 as usize];
            let fields = vec![
                (TYPE_SUM_HEAD.id(), key(id.raw())),
                (
                    TYPE_SUM_HEAD.module(),
                    Value::Text(self.schema.module(view.module).name.clone()),
                ),
                (TYPE_SUM_HEAD.name(), Value::Text(view.name.clone())),
                (TYPE_SUM_HEAD.params(), Value::I32(0)),
                (TYPE_SUM_HEAD.dropped(), self.none()),
                (TYPE_ORDERED, values::boolean(false)),
            ];
            self.put(&codec, k::TYPE_SUM, fields);
        }
    }

    fn ctors(&mut self) {
        let codec = Codec::<ConstructorRow>::new(self.schema);
        for (c, id) in self.ids.ctor_ids() {
            let (def, at) = (c.def(), c.index());
            let td = self.schema.ty(def);
            let name = match &td.kind {
                TypeDefKind::Sum { .. } => td.ctor_def(c).name.clone(),
                TypeDefKind::Newtype { .. } => td.name.clone(),
            };
            let fields = vec![
                (CONSTRUCTOR_ID, key(id.raw())),
                (
                    CONSTRUCTOR_SUM,
                    key(held_id(self.schema.ids().type_id(def)).raw()),
                ),
                (CONSTRUCTOR_NAME, Value::Text(name)),
                (CONSTRUCTOR_POSITION, Value::I32(at as i32 + 1)),
                (CONSTRUCTOR_DROPPED, self.none()),
            ];
            self.put(&codec, k::CONSTRUCTOR, fields);
        }
        let ids = self.schema.ids();
        for (f, id) in ids
            .view_ids()
            .filter_map(|(f, _)| Some((f, ids.view_ctor_id(f)?)))
        {
            let sum = ids.view_type_id(f).unwrap_or_else(|| {
                panic!(
                    "the row constructor of stored view `{}` has a row type",
                    self.schema.functions[f.0 as usize].name
                )
            });
            let fields = vec![
                (CONSTRUCTOR_ID, key(id.raw())),
                (CONSTRUCTOR_SUM, key(sum.raw())),
                (
                    CONSTRUCTOR_NAME,
                    Value::Text(self.schema.functions[f.0 as usize].name.clone()),
                ),
                (CONSTRUCTOR_POSITION, Value::I32(1)),
                (CONSTRUCTOR_DROPPED, self.none()),
            ];
            self.put(&codec, k::CONSTRUCTOR, fields);
        }
    }

    fn fields(&mut self) {
        let codec = Codec::<FieldRow>::new(self.schema);
        let mut held: Vec<_> = self.ids.field_ids().collect();
        held.sort_by_key(|(f, _)| self.schema.field_order(*f));
        for (f, id) in held {
            let td = self.schema.ty(f.def());
            let declared = td.field_def(f);
            let field_type = self.schema.show_ty_with(&declared.ty, &td.params);
            let (ctor, head, own) = match f.ctor() {
                None => (
                    k::FIELD_HEADER,
                    FIELD_HEADER_HEAD,
                    (
                        FIELD_SUM,
                        key(held_id(self.schema.ids().type_id(f.def())).raw()),
                    ),
                ),
                Some(c) => (
                    k::FIELD_PAYLOAD,
                    FIELD_PAYLOAD_HEAD,
                    (FIELD_CTOR, key(type_ctor_id(self.schema, f.def(), c).raw())),
                ),
            };
            let fields = vec![
                (head.id(), key(id.raw())),
                (head.name(), Value::Text(declared.name.clone())),
                (head.field_type(), Value::Text(field_type)),
                (head.position(), Value::I32(f.pos() as i32 + 1)),
                (head.dropped(), self.none()),
                own,
            ];
            self.put(&codec, ctor, fields);
        }
        let ids = self.schema.ids();
        for (f, ctor) in ids
            .view_ids()
            .filter_map(|(f, _)| Some((f, ids.view_ctor_id(f)?)))
        {
            let view = &self.schema.functions[f.0 as usize];
            let Ty::Set(row) = &view.result else {
                continue;
            };
            let Ty::Record(declared) = &**row else {
                continue;
            };
            for (at, name) in self.written_row(f).iter().enumerate() {
                let id = ids.view_field_id(f, name).unwrap_or_else(|| {
                    panic!("field `{name}` of stored view `{}` has an id", view.name)
                });
                let ty = declared
                    .iter()
                    .find_map(|(n, ty)| (n == name).then_some(ty))
                    .unwrap_or_else(|| {
                        panic!(
                            "the rows of stored view `{}` have field `{name}`",
                            view.name
                        )
                    });
                let fields = vec![
                    (FIELD_PAYLOAD_HEAD.id(), key(id.raw())),
                    (FIELD_PAYLOAD_HEAD.name(), Value::Text(name.to_string())),
                    (
                        FIELD_PAYLOAD_HEAD.field_type(),
                        Value::Text(self.schema.show_ty(ty)),
                    ),
                    (FIELD_PAYLOAD_HEAD.position(), Value::I32(at as i32 + 1)),
                    (FIELD_PAYLOAD_HEAD.dropped(), self.none()),
                    (FIELD_CTOR, key(ctor.raw())),
                ];
                self.put(&codec, k::FIELD_PAYLOAD, fields);
            }
        }
    }

    fn relations(&mut self) {
        let catalog = (self.schema)
            .relation(engine_relation(self.schema, engine_rel::TYPES))
            .module;
        let mut rows = Vec::new();
        for (r, id) in self.ids.relation_ids() {
            let rel = self.schema.relation(r);
            let module = &self.schema.module(rel.module).name;
            let kind = match (rel.volatile, rel.module == catalog) {
                (true, _) => k::REL_VOLATILE,
                (false, true) => k::REL_CATALOG,
                (false, false) => k::REL_BASE,
            };
            let sum = held_id(self.schema.ids().type_id(rel.elem_def));
            rows.push((id, module.clone(), rel.name.clone(), sum, kind));
        }
        for (f, id) in self.schema.ids().view_ids() {
            let view = &self.schema.functions[f.0 as usize];
            let sum = match &view.result {
                Ty::Set(elem) => match &**elem {
                    Ty::Data { def, .. } => self.schema.ids().type_id(*def),
                    _ => self.schema.ids().view_type_id(f),
                },
                _ => None,
            }
            .unwrap_or_else(|| panic!("the rows of stored view `{}` have a type id", view.name));
            let module = self.schema.module(view.module).name.clone();
            rows.push((id, module, view.name.clone(), sum, k::REL_STORED));
        }
        let codec = Codec::<RelationRow>::new(self.schema);
        for (id, module, name, sum, kind) in rows {
            let fields = vec![
                (RELATION_ID, key(id.raw())),
                (RELATION_MODULE, Value::Text(module)),
                (RELATION_NAME, Value::Text(name)),
                (RELATION_SUM, key(sum.raw())),
                (RELATION_KIND.field(), tag(&codec, RELATION_KIND, kind)),
                (RELATION_DROPPED, self.none()),
            ];
            self.put(&codec, k::RELATION, fields);
        }
    }

    fn computed(&mut self) {
        let mut rows = Vec::new();
        for ((r, i), id) in self.ids.computed_ids() {
            let (decl, text) = self.relation_decl(r);
            let (name, ty, expr) = decl
                .clauses
                .iter()
                .filter_map(|c| match c {
                    RelationClause::Computed(name, ty, expr) => Some((name, ty, expr)),
                    _ => None,
                })
                .nth(i)
                .unwrap_or_else(|| panic!("relation {r:?} declares computed field {i}"));
            rows.push((
                id,
                r,
                name.text.clone(),
                text[ty.span.range()].to_string(),
                text[expr.span.range()].to_string(),
            ));
        }
        let codec = Codec::<ComputedRow>::new(self.schema);
        for (id, r, name, field_type, text) in rows {
            let fields = vec![
                (COMPUTED_ID, key(id.raw())),
                (
                    COMPUTED_RELATION,
                    key(held_id(self.schema.ids().relation_id(r)).raw()),
                ),
                (COMPUTED_NAME, Value::Text(name)),
                (COMPUTED_FIELD_TYPE, Value::Text(field_type)),
                (COMPUTED_TEXT, Value::Text(text)),
                (COMPUTED_DROPPED, self.none()),
            ];
            self.put(&codec, k::COMPUTED, fields);
        }
    }

    fn sets(&mut self) {
        let sets = Codec::<NamedSetRow>::new(self.schema);
        let members = Codec::<SetMemberRow>::new(self.schema);
        for SetId { rel: r, name, id } in self.ids.set_ids() {
            let id = id.raw();
            let rel = key(held_id(self.schema.ids().relation_id(r)).raw());
            let fields = vec![
                (NAMED_SET_ID, key(id)),
                (NAMED_SET_RELATION, rel),
                (NAMED_SET_NAME, Value::Text(name.to_string())),
                (NAMED_SET_DROPPED, self.none()),
            ];
            self.put(&sets, k::NAMED_SET, fields);
            let def = self.schema.relation(r).elem_def;
            let set = self
                .schema
                .relation(r)
                .sets
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("relation {r:?} declares set `{name}`"));
            for c in &set.ctors {
                let ctor = key(type_ctor_id(self.schema, def, *c).raw());
                self.put(
                    &members,
                    k::SET_MEMBER,
                    vec![(SET_MEMBER_SET, key(id)), (SET_MEMBER_CTOR, ctor)],
                );
            }
        }
    }

    /// Returns the fields of the anonymous rows of stored view `f` in the order its result type
    /// writes them.
    fn written_row(&self, f: FnId) -> Vec<String> {
        let view = &self.schema.functions[f.0 as usize];
        self.decl(view.file)
            .and_then(|d| match d {
                Decl::Fn(d) if d.name.text == view.name => anonymous_row(&d.result),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the file of stored view `{}` declares its rows", view.name))
    }

    /// Returns the declaration of relation `r` as `source` holds it, and the text of its file.
    fn relation_decl(&self, r: RelId) -> (&RelationDecl, String) {
        let file = self.schema.relation(r).file;
        match self.decl(file) {
            Some(Decl::Relation(d)) => (d, self.source.file_text(file)),
            _ => panic!("the file of relation {r:?} declares it"),
        }
    }

    fn defaults(&mut self) {
        let mut rows = Vec::new();
        for (r, id) in self.ids.generated_ids() {
            let (decl, text) = self.relation_decl(r);
            let (field, generator) = decl
                .clauses
                .iter()
                .find_map(|c| match c {
                    RelationClause::Key(fs, Some(g)) => Some((fs[0].text.clone(), g.span)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("relation {r:?} generates its key"));
            let written = generate_text(&text, generator);
            let td = self.schema.ty(self.schema.relation(r).elem_def);
            let filled = td.field(td.ctor_at(0), &field);
            let filled = held_id(filled.and_then(|f| self.schema.ids().field_id(f)));
            rows.push((id, r, filled.raw(), written));
        }
        for ((r, f), id) in self.ids.default_ids() {
            let text = self.source.file_text(self.schema.relation(r).file);
            let d = self
                .schema
                .relation(r)
                .defaults
                .iter()
                .find(|d| d.field == f)
                .unwrap_or_else(|| panic!("relation {r:?} declares the default of {f:?}"));
            let written = match d.value {
                DefaultValue::Generate(_) => generate_text(&text, d.written),
                DefaultValue::Expr(_) => text[d.written.range()].to_string(),
            };
            let filled = held_id(self.schema.ids().field_id(f)).raw();
            rows.push((id, r, filled, written));
        }
        let codec = Codec::<DefaultRow>::new(self.schema);
        for (id, r, field, text) in rows {
            let fields = vec![
                (DEFAULT_ID, key(id.raw())),
                (
                    DEFAULT_RELATION,
                    key(held_id(self.schema.ids().relation_id(r)).raw()),
                ),
                (DEFAULT_FIELD, key(field)),
                (DEFAULT_TEXT, Value::Text(text)),
                (DEFAULT_DROPPED, self.none()),
            ];
            self.put(&codec, k::DEFAULT, fields);
        }
    }

    fn constraints(&mut self, texts: &ElementTexts) {
        let schema = self.schema;
        let module = |m| schema.module(m).name.clone();
        let text = |file| self.source.decl(file).text.clone();
        let declared = schema.ids().constraint_ids().map(|(i, id)| {
            let c = schema.constraint(i);
            (id, module(c.module), c.name.clone(), text(c.file))
        });
        let checks = schema.ids().check_ids().map(|(i, id)| {
            let c = schema.check(i);
            (id, module(c.module), c.name.clone(), text(c.file))
        });
        let mut all: Vec<_> = declared.chain(checks).collect();
        let specs = indexes_of(schema, self.ids, texts);
        let clause = |id: Option<CatIndexId>| {
            let id = held_id(id);
            specs
                .get(&id)
                .unwrap_or_else(|| panic!("index {id} of a generated constraint has a clause"))
                .clause
                .clone()
        };
        for (rule, id) in schema.ids().rule_ids() {
            let RuleName { module: m, name } = schema.rule_name(rule);
            let stated = match rule {
                Rule::Key(r) => clause(schema.ids().key_id(r)),
                Rule::Unique(r, at) => clause(schema.ids().index_id(r, at)),
                Rule::Reference(_, f) => {
                    let td = schema.ty(f.def());
                    let field = td.field_def(f);
                    let ty = schema.show_ty_with(&field.ty, &td.params);
                    format!("{}: {ty}", field.name)
                }
                Rule::Domain(def) => text(schema.ty(def).file),
            };
            all.push((id, m, name, stated));
        }
        let codec = Codec::<ConstraintRow>::new(schema);
        let deprecated = schema.deprecated();
        for (id, module, name, text) in all {
            let stage = if deprecated.contains(&id) {
                k::RULE_DEPRECATED
            } else {
                k::RULE_PROMISED
            };
            let fields = vec![
                (CONSTRAINT_ID, key(id.raw())),
                (CONSTRAINT_MODULE, Value::Text(module)),
                (CONSTRAINT_NAME, Value::Text(name)),
                (CONSTRAINT_TEXT, Value::Text(text)),
                (
                    CONSTRAINT_STAGE.field(),
                    tag(&codec, CONSTRAINT_STAGE, stage),
                ),
                (CONSTRAINT_DROPPED, self.none()),
            ];
            self.put(&codec, k::CONSTRAINT, fields);
        }
    }

    fn indexes(&mut self, texts: &ElementTexts) {
        let codec = Codec::<IndexRow>::new(self.schema);
        let ctors = Codec::<IndexCtorRow>::new(self.schema);
        let relations = indexes_of(self.schema, self.ids, texts)
            .into_values()
            .map(|spec| {
                let def = self.schema.relation(spec.relation).elem_def;
                let relation = held_id(self.schema.ids().relation_id(spec.relation));
                let cs = spec
                    .ctors
                    .iter()
                    .map(|c| type_ctor_id(self.schema, def, *c));
                IndexRowOf {
                    id: spec.id,
                    relation,
                    kind: spec.kind,
                    clause: spec.clause,
                    ctors: cs.collect(),
                }
            });
        let rows: Vec<IndexRowOf> = relations.chain(view_indexes(self.schema, texts)).collect();
        for IndexRowOf {
            id,
            relation,
            kind,
            clause,
            ctors: cs,
        } in rows
        {
            let fields = vec![
                (INDEX_ID, key(id.raw())),
                (INDEX_RELATION, key(relation.raw())),
                (INDEX_KIND.field(), tag(&codec, INDEX_KIND, kind)),
                (INDEX_CLAUSE, Value::Text(clause)),
                (INDEX_DROPPED, self.none()),
            ];
            self.put(&codec, k::INDEX, fields);
            for c in cs {
                self.put(
                    &ctors,
                    k::INDEX_CTOR,
                    vec![
                        (INDEX_CTOR_INDEX, key(id.raw())),
                        (INDEX_CTOR_CTOR, key(c.raw())),
                    ],
                );
            }
        }
    }

    fn ctor_states(&mut self) {
        let codec = Codec::<CtorStateRow>::new(self.schema);
        for (r, id) in self.ids.relation_ids() {
            let def = self.schema.relation(r).elem_def;
            for c in all_ctors(self.schema, r) {
                let stage = self.stage(&codec, CTOR_STATE_STAGE, self.schema.stage(r, c));
                let fields = vec![
                    (CTOR_STATE_RELATION, key(id.raw())),
                    (
                        CTOR_STATE_CTOR,
                        key(type_ctor_id(self.schema, def, c).raw()),
                    ),
                    (CTOR_STATE_STAGE.field(), stage),
                ];
                self.put(&codec, k::CTOR_STATE, fields);
            }
        }
    }

    fn functions(&mut self, compiled: &Compiled) {
        let functions = self
            .source
            .functions_of(compiled)
            .unwrap_or_else(|ds| panic!("the functions of a checked source resolve: {ds:?}"));
        let codec = Codec::<FunctionRow>::new(self.schema);
        for f in functions {
            let (ctor, head, hashed, own) = match &f.code {
                Code::Language { body, canonical } => (
                    k::FUNCTION_LANGUAGE,
                    LANGUAGE_HEAD,
                    canonical,
                    vec![(LANGUAGE_BODY, Value::Text(body.clone()))],
                ),
                Code::Aggregate { body, canonical } => (
                    k::FUNCTION_AGGREGATE,
                    AGGREGATE_HEAD,
                    canonical,
                    vec![(AGGREGATE_BODY, Value::Text(body.clone()))],
                ),
                Code::Host { symbol, version } => (
                    k::FUNCTION_HOST,
                    HOST_HEAD,
                    version,
                    vec![
                        (HOST_SYMBOL, Value::Text(symbol.clone())),
                        (HOST_VERSION, Value::Text(version.clone())),
                    ],
                ),
                Code::Wasm { module, .. } => {
                    panic!(
                        "function `{}` names Wasm module `{module}`: a migration holding a Wasm function is refused before its log is kept",
                        f.name
                    )
                }
            };
            let mut fields = vec![
                (head.id(), key(f.id)),
                (head.module(), Value::Text(f.module)),
                (head.name(), Value::Text(f.name)),
                (head.signature(), Value::Text(f.signature)),
                (head.deterministic(), values::boolean(f.deterministic)),
                (
                    head.hash(),
                    Value::Bytes(blake3::hash(hashed.as_bytes()).as_bytes().to_vec()),
                ),
                (head.dropped(), self.none()),
            ];
            fields.extend(own);
            self.put(&codec, ctor, fields);
        }
    }

    /// Add the rows of the operators `ops` of migration `version`.
    pub(super) fn migration(&mut self, log: &oplog::Log, version: u64, ops: &[oplog::OperatorRow]) {
        let number = key(version);
        for (at, row) in ops.iter().enumerate() {
            let (op, clauses) = (row.op(), row.clauses());
            let ordinal = Value::I32(i32::try_from(at + 1).expect("an ordinal fits 31 bits"));
            for (j, body) in clauses.iter().enumerate() {
                let clause = Value::I32(i32::try_from(j + 1).expect("a clause fits 31 bits"));
                let fields = vec![
                    (OP_CLAUSE_MIGRATION, number.clone()),
                    (OP_CLAUSE_ORDINAL, ordinal.clone()),
                    (OP_CLAUSE_CLAUSE, clause),
                    (OP_CLAUSE_BODY.field(), body.clone()),
                ];
                self.put(log.clauses(), k::OP_CLAUSE, fields);
            }
            let fields = vec![
                (MIGRATION_OP_MIGRATION, number.clone()),
                (MIGRATION_OP_ORDINAL, ordinal),
                (MIGRATION_OP_OP.field(), op.clone()),
            ];
            self.put(log.ops(), k::MIGRATION_OP, fields);
        }
    }

    fn value_states(&mut self) {
        let mut sums = BTreeSet::new();
        for (def, _) in self.schema.ids().type_ids() {
            let td = self.schema.ty(def);
            let declared = td
                .header()
                .iter()
                .chain(td.ctors().iter().flat_map(|c| &c.fields));
            for f in declared {
                field_sums(self.schema, &f.ty, &mut sums);
            }
        }
        let codec = Codec::<ValueStateRow>::new(self.schema);
        for def in sums {
            for c in 0..self.schema.ty(def).ctors().len() as u32 {
                let found = self.schema.ty(def).ctor_at(c);
                let Some(id) = found.and_then(|c| self.schema.ids().ctor_id(c)) else {
                    continue;
                };
                let stage = self.stage(&codec, VALUE_STATE_STAGE, self.schema.value_stage(def, c));
                let fields = vec![
                    (VALUE_STATE_CTOR, key(id.raw())),
                    (VALUE_STATE_STAGE.field(), stage),
                ];
                self.put(&codec, k::VALUE_STATE, fields);
            }
        }
    }
}

/// Returns the text of `text` from the `generate` before the generator at `generator` to the
/// generator's end.
fn generate_text(text: &str, generator: Span) -> String {
    let (tokens, _) = lex(text);
    let word = tokens
        .iter()
        .rev()
        .find(|t| t.span.end <= generator.start && &text[t.span.range()] == "generate")
        .expect("a generator follows `generate`");
    text[word.span.start as usize..generator.end as usize].to_string()
}

/// Returns the value of nullary constructor `id` of sum field `s` of `codec`'s relation.
fn tag<T: Decode>(codec: &Codec<T>, s: Sum, id: CatCtorId) -> Value {
    Value::Sum {
        ctor: codec.tag(s, id),
        fields: Vec::new(),
    }
}

pub(super) fn key(id: u64) -> Value {
    Value::I64(i64::try_from(id).expect("a catalog id fits 63 bits"))
}

/// Add to `out` every declared sum a value of `ty` may hold at any depth.
fn field_sums(schema: &Schema, ty: &Ty, out: &mut BTreeSet<TypeId>) {
    match ty {
        Ty::Data { def, args, .. } => {
            if matches!(schema.ty(*def).kind, TypeDefKind::Sum { .. }) {
                out.insert(*def);
            }
            for a in args {
                field_sums(schema, a, out);
            }
        }
        Ty::Record(fs) => {
            for (_, t) in fs {
                field_sums(schema, t, out);
            }
        }
        Ty::Sum { ctors, .. } => {
            for (_, fs) in ctors {
                for (_, t) in fs {
                    field_sums(schema, t, out);
                }
            }
        }
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => field_sums(schema, t, out),
        _ => {}
    }
}
