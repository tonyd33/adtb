//! The admission of the rows a catalog transaction inserts to the row, value and key limits.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use adtb_lang::ids::CatIndexId;
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::{Schema, TypeDefKind};
use adtb_lang::types::{RelId, Ty, TypeId};

use crate::btree::{self, Index};
use crate::catalog::Judged;
use crate::delta::NamedDenial;
use crate::heap::{self, EncodedRow, Heap, Oversize, RowLimits};
use crate::key::{KeySchema, Value};
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::change::Data;
use super::indexed::HeldIndex;
use super::roots::RootsRow;
use super::{
    Broken, CatRelId, Catalog, Depths, Error, IndexKeys, IndexSpec, OrderKeys, Readers, ctor_id,
    ctor_relations, index_ctors, index_keys, index_program, key_schema, owner, pending, rel_id,
    row_key, row_type, stored, too_deep,
};
use crate::exec;

/// Rows of constructor relations, each within the row and value limits of its heap and the key
/// limit of every index over its constructor. Only this module builds one.
#[derive(Debug)]
pub(super) struct Admitted(Data);

impl Admitted {
    pub(super) fn rows(&self) -> &Data {
        &self.0
    }
}

/// A row encoded for its heap, with its key in each index that holds an entry for it.
#[derive(Debug)]
pub(super) struct Keyed {
    pub(super) row: EncodedRow,
    pub(super) keys: Vec<(CatIndexId, Vec<Value>)>,
}

/// Rows of one constructor relation, each within the row and value limits of its heap and the key
/// limit of every index over its constructor. Only this module builds one.
#[derive(Debug)]
pub(super) struct Entering {
    relation: RelId,
    ctor: u32,
    rows: Vec<Keyed>,
}

impl Entering {
    /// Returns the relation, the constructor's index and the rows.
    pub(super) fn parts(self) -> (RelId, u32, Vec<Keyed>) {
        (self.relation, self.ctor, self.rows)
    }
}

/// Rows of the roots heap, each within its row and value limits. Only this module builds one.
#[derive(Debug)]
pub(super) struct RootsAdmitted(Vec<EncodedRow>);

impl RootsAdmitted {
    pub(super) fn rows(self) -> Vec<EncodedRow> {
        self.0
    }
}

/// Admit `rows` to the row and value limits of the roots heap `roots`.
///
/// Fail with [`Error::Refused`] naming each row past one.
pub(super) fn admit_roots(
    roots: &Heap,
    rows: impl IntoIterator<Item = RootsRow>,
) -> Result<RootsAdmitted, Error> {
    let mut why = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        match roots.admit(&row.encode()) {
            Ok(encoded) => out.push(encoded),
            Err(Oversize::Value { len, limit }) => why.push(format!(
                "the roots row holding {} is stored in {len} bytes, over the value limit of {limit}",
                row.what()
            )),
            Err(Oversize::Row { len, limit }) => why.push(format!(
                "the roots row holding {} is stored in {len} bytes, over the row limit of {limit}",
                row.what()
            )),
            Err(Oversize::Unencodable(e)) => return Err(Error::Heap(heap::Error::Unencodable(e))),
        }
    }
    if why.is_empty() {
        Ok(RootsAdmitted(out))
    } else {
        Err(Error::Refused(why))
    }
}

/// The indexes a migration's result keeps, keyed as its build creates them.
pub(super) struct Indexing<'a> {
    held: &'a Schema,
    keys: OrderKeys,
    fresh: OrderKeys,
    normal: Option<NormalProgram>,
    specs: BTreeMap<CatIndexId, IndexSpec>,
    keyed: BTreeMap<CatIndexId, Arc<IndexKeys>>,
}

impl<'a> Indexing<'a> {
    /// Returns the indexes of `next` built over `catalog`, held to the enforced version of
    /// `readers` and kept for its pending drops.
    pub(super) fn new(
        catalog: &Catalog,
        next: Judged<'a>,
        readers: &'a Readers,
    ) -> Result<Indexing<'a>, Error> {
        let mut keys = catalog.keys.clone();
        let fresh = exec::new_order_keys(next.compiled.committed(), &keys);
        keys.extend(fresh.clone());
        let Judged { compiled, texts } = readers.checking(next);
        let held = compiled.committed();
        let pending = &readers.pending[..];
        let specs = pending::kept_indexes(held, texts, pending).map_err(Error::Internal)?;
        let normal = index_program(compiled, specs.values())?;
        let mut keyed = BTreeMap::new();
        for (id, spec) in &specs {
            keyed.insert(
                *id,
                index_keys(held, normal.as_ref(), spec, &catalog.hosts)?,
            );
        }
        Ok(Indexing {
            held,
            keys,
            fresh,
            normal,
            specs,
            keyed,
        })
    }

    /// Returns the schema the indexes are declared in.
    pub(super) fn held(&self) -> &'a Schema {
        self.held
    }

    /// Returns the order keys of the result: the catalog's, then the fresh ones.
    pub(super) fn keys(&self) -> &OrderKeys {
        &self.keys
    }

    /// Returns the order keys the result adds.
    pub(super) fn fresh(&self) -> &OrderKeys {
        &self.fresh
    }

    pub(super) fn normal(&self) -> Option<&NormalProgram> {
        self.normal.as_ref()
    }

    pub(super) fn specs(&self) -> &BTreeMap<CatIndexId, IndexSpec> {
        &self.specs
    }

    pub(super) fn keyed(&self, id: CatIndexId) -> &Arc<IndexKeys> {
        &self.keyed[&id]
    }

    /// Returns index `id`, created with no entry.
    pub(super) fn create<R: Runtime>(
        &self,
        pager: &Pager<R>,
        id: CatIndexId,
    ) -> Result<HeldIndex, Error> {
        let spec = &self.specs[&id];
        let past = || vec![format!("index id {id} is past the ids an index takes")];
        let index = Index::create(
            pager,
            owner(id).ok_or_else(|| Error::Refused(past()))?,
            self.key_schema(spec)?,
            index_ctors(self.held, spec),
        )?;
        Ok(self.over(id, index))
    }

    /// Returns index `id` over tree `index`, each element at the place the schema gives it.
    pub(super) fn over(&self, id: CatIndexId, index: Index) -> HeldIndex {
        HeldIndex {
            spec: self.specs[&id].clone(),
            index,
            keys: self.keyed(id).clone(),
        }
    }

    pub(super) fn key_schema(&self, spec: &IndexSpec) -> Result<KeySchema, Error> {
        key_schema(self.held, self.normal(), &self.keys, spec)
    }
}

/// The most type nodes a constructor relation's row may expand to, as a multiple of the type
/// nodes the schema declares. Admission expands at most this many times the declared nodes for
/// each relation, and a chain of links each doubling its row passes it 4 links after the row
/// outgrows the declared nodes.
const EXPANSION: u64 = 16;

/// Refuse each constructor relation of the schema's own modules whose row, its constructor with
/// its fields, expands to more than [`EXPANSION`] times the type nodes the schema declares: those
/// of the types of its own modules and of each type of the engine's modules that they or the
/// element types of its relations reach.
///
/// Fail with [`Error::Refused`] naming each such relation, its row's nodes and the schema's.
fn expansion(schema: &Schema) -> Result<(), Error> {
    let rows = schema.ids().relation_ids().map(|(r, _)| r);
    let rows = rows.filter(|r| !schema.is_engine(*r));
    let mut tys: Vec<&Ty> = rows.map(|r| &schema.relation(r).elem).collect();
    let mut todo: Vec<TypeId> = (schema.types.iter())
        .filter(|d| !schema.module(d.module).engine)
        .map(|d| d.id())
        .collect();
    named_types(&mut tys, &mut todo);
    let mut seen = BTreeSet::new();
    let (mut memo, mut declared) = (HashMap::new(), Some(0u64));
    while let Some(def) = todo.pop() {
        if !seen.insert(def) {
            continue;
        }
        let d = schema.ty(def);
        let n = match &d.kind {
            TypeDefKind::Newtype { base, .. } => exec::type_nodes(schema, base, false, &mut memo),
            TypeDefKind::Sum { .. } => {
                let args = (0..d.params.len() as u32).map(Ty::Param).collect();
                let ty = Ty::Data {
                    def,
                    args,
                    ctors: None,
                };
                exec::definition_nodes(schema, &ty, false, &mut memo)
            }
        };
        declared = declared.zip(n).and_then(|(a, b)| a.checked_add(b));
        let mut tys: Vec<&Ty> = d.field_refs().map(|(_, f)| &f.ty).collect();
        if let TypeDefKind::Newtype { base, .. } = &d.kind {
            tys.push(base);
        }
        named_types(&mut tys, &mut todo);
    }
    let Some(limit) = declared.and_then(|d| d.checked_mul(EXPANSION)) else {
        let most = u64::MAX / EXPANSION;
        return Err(Error::Refused(vec![format!(
            "the schema declares more than {most} type nodes"
        )]));
    };
    let mut memo = HashMap::new();
    let mut why = Vec::new();
    for (r, c) in ctor_relations(schema) {
        let rel = schema.relation(r);
        if schema.is_engine(r) {
            continue;
        }
        let n = exec::ctor_nodes(schema, &exec::row(schema, r, c), true, &mut memo);
        if n.is_some_and(|n| n <= limit) {
            continue;
        }
        let ctor = &schema.ty(rel.elem_def).ctors()[c as usize].name;
        let n = n.map_or_else(|| format!("more than {}", u64::MAX), |n| n.to_string());
        why.push(format!(
            "constructor relation {}.{ctor} expands its row to {n} type nodes, over {EXPANSION} times the {} the schema declares",
            rel.name,
            limit / EXPANSION
        ));
    }
    why.is_empty().then_some(()).ok_or(Error::Refused(why))
}

/// Move each type `tys` name, at any depth, to `defs`, leaving `tys` empty.
fn named_types(tys: &mut Vec<&Ty>, defs: &mut Vec<TypeId>) {
    while let Some(t) = tys.pop() {
        if let Ty::Data { def, .. } = t {
            defs.push(*def);
        }
        tys.extend(t.children());
    }
}

/// Refuse what [`expansion`] and [`nesting`] refuse, each with its reasons.
pub(super) fn bounded(schema: &Schema) -> Result<(), Error> {
    expansion(schema)?;
    nesting(schema)
}

/// Refuse each type of the schema's own modules that takes no parameters, and each row type of
/// their relations, whose wire descriptor nests deeper than the wire codec's limit.
///
/// Fail with [`Error::Refused`] naming each such type, how deep it nests and the limit.
fn nesting(schema: &Schema) -> Result<(), Error> {
    let own = |m| !schema.module(m).engine;
    let types = (schema.types.iter())
        .filter(|d| own(d.module) && d.params.is_empty())
        .map(|d| {
            let ty = Ty::Data {
                def: d.id(),
                args: Vec::new(),
                ctors: None,
            };
            (
                format!("type {}::{}", schema.module(d.module).name, d.name),
                ty,
            )
        });
    let rows = (schema.relations.iter())
        .filter(|r| own(r.module) && !matches!(&r.elem, Ty::Data { args, .. } if args.is_empty()))
        .map(|r| {
            let name = format!(
                "the row type of relation {}::{}",
                schema.module(r.module).name,
                r.name
            );
            (name, r.elem.clone())
        });
    let mut depths = Depths::default();
    let why: Vec<String> = types
        .chain(rows)
        .filter_map(|(name, ty)| too_deep(schema, &name, &ty, &mut depths))
        .collect();
    why.is_empty().then_some(()).ok_or(Error::Refused(why))
}

/// Refuse each constraint and check of `schema` whose report's row type, the element type of its
/// normal form in `normal`, has a wire descriptor nesting deeper than the wire codec's limit.
///
/// Fail with [`Error::Refused`] naming each such constraint, its row type, how deep it nests and
/// the limit.
pub(super) fn reports(schema: &Schema, normal: &NormalProgram) -> Result<(), Error> {
    let denials =
        crate::delta::denials(schema, normal).map_err(|b| Error::from(Broken::Admission(b)))?;
    let mut depths = Depths::default();
    let why: Vec<String> = (denials.into_iter())
        .filter_map(|NamedDenial { name, body: t, .. }| {
            let (Ty::Set(row) | Ty::NonEmpty(row)) = normal.terms().ty(t) else {
                return None;
            };
            let what = format!(
                "the report row type `{}` of constraint {name}",
                schema.show_ty_qualified(row)
            );
            too_deep(schema, &what, row, &mut depths)
        })
        .collect();
    why.is_empty().then_some(()).ok_or(Error::Refused(why))
}

/// Admit `data`, the rows a migration gives the relations of `schema` that `rewritten` names, as
/// heaps on `pager` and the indexes of `indexing` store them.
///
/// Fail with [`Error::Refused`] naming each constructor relation whose smallest row passes the row
/// limit, each that `data` gives a row past the row limit or a field past the value limit, and
/// each index that `data` gives a row whose key passes the key limit, each with its first such row.
pub(super) fn admit<R: Runtime>(
    pager: &Pager<R>,
    schema: &Schema,
    rewritten: &BTreeSet<CatRelId>,
    indexing: &Indexing,
    data: Data,
) -> Result<Admitted, Error> {
    let mut why = Vec::new();
    for (r, c) in ctor_relations(schema) {
        let rid = rel_id(schema, r);
        if !rewritten.contains(&rid) {
            continue;
        }
        let rel = schema.relation(r);
        let ctor = &schema.ty(rel.elem_def).ctors()[c as usize].name;
        let name = format!("constructor relation {}.{ctor}", rel.name);
        let limits = match RowLimits::new(pager, row_type(schema, r, c)) {
            Ok(limits) => limits,
            Err(Oversize::Row { len, limit } | Oversize::Value { len, limit }) => {
                why.push(format!(
                    "{name} stores its smallest row in {len} bytes, over the row limit of {limit}"
                ));
                continue;
            }
            Err(Oversize::Unencodable(e)) => return Err(Error::Heap(heap::Error::Unencodable(e))),
        };
        let rows = data
            .get(&rid)
            .and_then(|ctors| ctors.get(&ctor_id(schema, r, c)));
        let past = rows
            .into_iter()
            .flatten()
            .find_map(|row| limits.check(row).err());
        match past {
            Some(Oversize::Row { len, limit }) => why.push(format!(
                "{name} gets a row stored in {len} bytes, over the row limit of {limit}"
            )),
            Some(Oversize::Value { len, limit }) => why.push(format!(
                "{name} gets a row with a field stored in {len} bytes, over the value limit of {limit}"
            )),
            Some(Oversize::Unencodable(e)) => {
                return Err(Error::Heap(heap::Error::Unencodable(e)));
            }
            None => {}
        }
    }
    for (id, spec) in indexing.specs() {
        let rid = rel_id(schema, spec.relation);
        let Some(ctors) = data.get(&rid).filter(|_| rewritten.contains(&rid)) else {
            continue;
        };
        let ks = indexing.key_schema(spec)?;
        'rows: for &c in &spec.ctors {
            let cid = ctor_id(schema, spec.relation, c);
            for row in ctors.get(&cid).into_iter().flatten() {
                let Some(key) = row_key(indexing.keyed(*id), &ks, c, row)? else {
                    continue;
                };
                if let Err(e) = btree::check_key(&ks, pager.page_size(), &key, stored(cid)) {
                    why.push(too_long(schema, spec, &ks, &key, e)?);
                    break 'rows;
                }
            }
        }
    }
    if why.is_empty() {
        Ok(Admitted(data))
    } else {
        Err(Error::Refused(why))
    }
}

impl Catalog {
    /// Admit `rows` of constructor `c` of relation `r` to the row and value limits of its heap and
    /// the key limit of each index over `c`, as heaps and indexes on `pager` store them. Fail at
    /// the first row in order past one.
    pub(super) fn admitted<'v, R: Runtime>(
        &self,
        pager: &Pager<R>,
        r: RelId,
        c: u32,
        rows: impl IntoIterator<Item = &'v [Value]>,
    ) -> Result<Entering, Error> {
        let heap = self.heap(r, c);
        let cid = ctor_id(self.schema(), r, c);
        let mut admitted = Vec::new();
        for row in rows {
            let encoded = heap.admit(row).map_err(heap::Error::from)?;
            let mut entries = Vec::new();
            for HeldIndex { spec, index, keys } in self.indexes.of(r) {
                let Some(key) = row_key(keys, index.schema(), c, row)? else {
                    continue;
                };
                if let Err(e) = index.check_key(pager.page_size(), &key, stored(cid)) {
                    let why = too_long(self.schema(), spec, index.schema(), &key, e)?;
                    return Err(Error::Refused(vec![why]));
                }
                entries.push((spec.id, key));
            }
            admitted.push(Keyed {
                row: encoded,
                keys: entries,
            });
        }
        Ok(Entering {
            relation: r,
            ctor: c,
            rows: admitted,
        })
    }
}

/// Returns the refusal of `e`, met checking key `key` of index `spec` of `schema`, whose key
/// schema is `ks`, against the key limit.
fn too_long(
    schema: &Schema,
    spec: &IndexSpec,
    ks: &KeySchema,
    key: &[Value],
    e: btree::Error,
) -> Result<String, Error> {
    let btree::Error::TooLong { len, max } = e else {
        return Err(e.into());
    };
    let rel = schema.relation(spec.relation);
    let module = &schema.module(rel.module).name;
    let size = ks.encode(key)?.len();
    Ok(format!(
        "index `{module}::{}.{}` needs a key payload of {size} bytes; the limit is {} bytes",
        rel.name,
        spec.clause,
        max - (len - size)
    ))
}
