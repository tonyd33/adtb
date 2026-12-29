use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use adtb_lang::ids::{CatIndexId, Rule, Stored};
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::{Committed, FieldRef, Generator, OnDelete, ReferenceIndex, ctor};
use adtb_lang::textual::key_names;
use adtb_lang::types::{CtorSet, RelId, Ty};

use crate::catalog::{
    IndexKeys, IndexSpec, ctor_relations, engine_declarations, relation_name, row_convs,
};
use crate::exec::ctors;
use crate::exec::{Conv, Routes, Val};
use crate::plan::{Catalog, HeapId, IndexDesc, IndexId};

use super::{Broken, Error, Rot};

/// A direct reference field of a constructor.
#[derive(Clone, Debug)]
pub(super) struct RefField {
    pub name: String,
    field: FieldRef,
    /// Its position in a row of the constructor.
    pub at: usize,
    pub header: bool,
    pub target: RelId,
    pub ctors: Option<CtorSet>,
    /// The field is an `Option` of the key.
    pub optional: bool,
    pub action: OnDelete,
    pub found: FoundBy,
}

/// How the rows that name a target in a reference field are found.
#[derive(Clone, Copy, Debug)]
pub(super) enum FoundBy {
    /// By an index leading with the field that has an entry for every row with the field.
    Index(IndexId),
    /// By a scan of the constructors with the field, as no index holds every such row.
    Scan,
    /// The relation variable is one of an engine module, which has no index for its references.
    Unindexed,
}

impl RefField {
    /// Returns the generated constraint of this field of relation variable `rel`.
    pub(super) fn rule(&self, rel: RelId) -> Rule {
        Rule::Reference(rel, self.field)
    }

    /// Returns the key this field of `row` names, `None` for an optional field holding none.
    pub(super) fn names(&self, row: &Val) -> Result<Option<Val>, Error> {
        let v = &row.fields()?[self.at];
        if !self.optional {
            return Ok(Some(v.clone()));
        }
        Ok(match v {
            Val::Ctor(ctor::SOME, fs) => fs.first().cloned(),
            _ => None,
        })
    }
}

/// A constructor of a relation variable's sum.
#[derive(Debug)]
pub(super) struct Ctor {
    pub name: String,
    pub heap: HeapId,
    pub convs: Arc<[Conv]>,
    pub refs: Vec<RefField>,
    /// The position of each key field, in name order.
    pub key_at: Vec<usize>,
    indexed: Vec<usize>,
}

/// An index of the catalog over a relation variable.
#[derive(Debug)]
pub(super) struct Indexed {
    pub desc: IndexDesc,
    pub clause: String,
    pub keys: IndexKeys,
    /// The canonical name of the key or unique it holds; `None` for an index that holds none.
    pub unique: Option<String>,
}

/// A declared unique of a relation variable.
#[derive(Debug)]
pub(super) struct Unique {
    /// Its position among the relation's declared indexes.
    pub pos: usize,
    pub scope: Vec<u32>,
    /// The catalog index that holds it.
    pub index: IndexId,
    pub name: String,
}

/// What the engine derives from one relation variable's declaration.
#[derive(Debug)]
pub(super) struct Rel {
    pub id: RelId,
    /// The name qualified by its module, as constraint names give it.
    pub qualified: String,
    pub name: String,
    pub elem: Ty,
    pub ctors: Vec<Ctor>,
    pub single_key: bool,
    pub key_index: IndexId,
    /// The key fields in the key index's order.
    pub key_fields: Vec<String>,
    pub generate: Option<Generator>,
    pub indexes: Vec<(IndexId, Indexed)>,
    pub uniques: Vec<Unique>,
}

pub(super) type Rels = BTreeMap<RelId, Rel>;

impl Rel {
    pub(super) fn all_ctors(&self) -> Vec<u32> {
        (0..self.ctors.len() as u32).collect()
    }

    /// Returns the position of each field of a row of constructor `c` that an index of the
    /// relation reads, which an update leaves unchanged for its version to be heap-only.
    pub(super) fn heap_only_fields(&self, c: u32) -> &[usize] {
        &self.ctors[c as usize].indexed
    }

    /// Returns the heap of each constructor position of `ctors`, by position.
    pub(super) fn routes(&self, ctors: impl IntoIterator<Item = u32>) -> Routes {
        ctors
            .into_iter()
            .map(|c| (c, self.ctors[c as usize].heap))
            .collect()
    }
}

/// Returns the field path an index field is written as, if it is one.
fn refs(schema: &Committed, rel: RelId, c: u32, indexes: &[IndexDesc]) -> Vec<RefField> {
    let ids = &schema.ids();
    schema
        .reference_fields(rel)
        .into_iter()
        .filter(|f| f.ctor.is_none_or(|own| own == c))
        .map(|f| {
            let index = match f.index {
                ReferenceIndex::Key => ids.key_id(rel),
                ReferenceIndex::Declared(i) => ids.index_id(rel, i),
                ReferenceIndex::Implied => ids.implied_id(rel, f.field_ref()),
                ReferenceIndex::Unserved => None,
            };
            let index = index
                .map(IndexId::of)
                .filter(|id| indexes.iter().any(|d| d.id == *id));
            let found = match (index, f.index) {
                (Some(id), _) => FoundBy::Index(id),
                (None, ReferenceIndex::Unserved) => FoundBy::Scan,
                (None, _) => FoundBy::Unindexed,
            };
            RefField {
                field: f.field_ref(),
                at: f.at,
                header: f.ctor.is_none(),
                target: schema.declared(f.target),
                ctors: f.target_ctors,
                optional: f.optional,
                action: f.on_delete,
                found,
                name: f.field,
            }
        })
        .collect()
}

type Convs = BTreeMap<(RelId, u32), Arc<[Conv]>>;

/// How the fields of a stored row of each constructor relation of the engine convert. Every schema
/// holds these relations alike, by the same ids.
static ENGINE: LazyLock<Convs> = LazyLock::new(|| {
    let schema = engine_declarations();
    let of = |(r, c)| ((r, c), row_convs(schema, r, c).into());
    ctor_relations(schema).into_iter().map(of).collect()
});

/// Returns what the engine derives from every relation variable `catalog` describes, whose
/// declared indexes are `specs`, by index id.
pub(super) fn rels(
    schema: &Committed,
    normal: &NormalProgram,
    catalog: &Catalog,
    specs: &BTreeMap<CatIndexId, IndexSpec>,
) -> Result<Rels, Error> {
    let mut out = Rels::new();
    for (rel, desc) in catalog.relations() {
        let r = schema.relation(*rel);
        let cs = ctors(schema, &r.elem).expect("a relation's element type is a sum");
        let def = schema.ty(r.elem_def);
        let key = key_names(schema, *rel);
        let mut ctor_list = cs
            .iter()
            .enumerate()
            .map(|(c, fields)| {
                let c = c as u32;
                let pos = |n: &str| fields.iter().position(|(f, _)| f == n);
                Ctor {
                    name: def.ctors()[c as usize].name.clone(),
                    heap: desc.heaps[&c],
                    convs: (ENGINE.get(&(*rel, c)).cloned())
                        .unwrap_or_else(|| row_convs(schema, *rel, c).into()),
                    refs: refs(schema, *rel, c, &desc.indexes),
                    key_at: key
                        .iter()
                        .map(|n| pos(n).expect("every constructor has the key fields"))
                        .collect(),
                    indexed: Vec::new(),
                }
            })
            .collect::<Vec<_>>();
        let mut uniques = Vec::new();
        for (i, ix) in r.indexes.iter().enumerate() {
            if !ix.unique {
                continue;
            }
            let scope = ix
                .scope
                .clone()
                .unwrap_or_else(|| (0..cs.len() as u32).collect());
            let index = schema
                .ids()
                .index_id(*rel, i)
                .map(IndexId::of)
                .filter(|id| desc.indexes.iter().any(|d| d.unique && d.id == *id))
                .ok_or_else(|| Broken::UniqueUnindexed {
                    position: i,
                    relation: r.name.clone(),
                })?;
            uniques.push(Unique {
                pos: i,
                scope,
                index,
                name: schema.unique_name(*rel, i),
            });
        }
        let mut indexes = Vec::new();
        for d in &desc.indexes {
            let keys = IndexKeys::new(schema, Some(normal), *rel, &d.ctors, &d.elements)?;
            let id: CatIndexId = Stored::new(d.id.get()).id();
            let (clause, old_key) = match (specs.get(&id), d.fields()) {
                (Some(spec), _) => (spec.clause.clone(), false),
                (None, Some(fields)) if d.unique => {
                    let fields = fields.into_iter().map(str::to_string).collect();
                    (IndexSpec::key(schema, *rel, id, fields).clause, true)
                }
                (None, _) => panic!(
                    "index {} of relation {} is neither declared nor an old key",
                    d.id.get(),
                    r.name
                ),
            };
            let unique = if d.id == desc.key_index {
                Some(format!("{}.key", relation_name(schema, *rel)))
            } else if let Some(u) = uniques.iter().find(|u| u.index == d.id) {
                Some(u.name.clone())
            } else if !d.unique {
                None
            } else if old_key {
                Some(format!("{}.{clause}", relation_name(schema, *rel)))
            } else {
                return Err(Broken::UniqueUnnamed {
                    index: d.id.get(),
                    relation: r.name.clone(),
                }
                .into());
            };
            let indexed = Indexed {
                desc: d.clone(),
                clause,
                keys,
                unique,
            };
            indexes.push((d.id, indexed));
        }
        for (c, ctor) in ctor_list.iter_mut().enumerate() {
            ctor.indexed = indexes
                .iter()
                .flat_map(|(_, ix)| ix.keys.reads(c as u32))
                .collect();
        }
        let key_desc = desc
            .indexes
            .iter()
            .find(|d| d.id == desc.key_index)
            .ok_or_else(|| Rot::NoKeyIndex(r.name.clone()))?;
        out.insert(
            *rel,
            Rel {
                id: *rel,
                qualified: relation_name(schema, *rel),
                name: r.name.clone(),
                elem: r.elem.clone(),
                ctors: ctor_list,
                single_key: r.key.len() == 1,
                key_index: desc.key_index,
                key_fields: key_desc
                    .fields()
                    .ok_or_else(|| Broken::KeyNotFields(r.name.clone()))?
                    .into_iter()
                    .map(String::from)
                    .collect(),
                generate: r.generate,
                indexes,
                uniques,
            },
        );
    }
    Ok(out)
}
