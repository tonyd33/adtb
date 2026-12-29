use std::collections::BTreeMap;

use super::ids::{HeapId, IndexId};
use adtb_lang::schema::{IndexDef, Schema};
use adtb_lang::types::{CtorSet, RelId};

/// The heaps and indexes of every relation variable a planned term may read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    relations: BTreeMap<RelId, RelationDesc>,
    /// The relation and constructor of each heap of `relations`.
    heaps: BTreeMap<HeapId, (RelId, u32)>,
    /// The relation whose index or key index each index is.
    indexes: BTreeMap<IndexId, RelId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationDesc {
    /// The heap of each constructor of the relation's sum.
    pub heaps: BTreeMap<u32, HeapId>,
    /// The index over every constructor whose fields are the relation's key fields.
    pub key_index: IndexId,
    /// Every index of the relation, the key index included.
    pub indexes: Vec<IndexDesc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDesc {
    pub id: IndexId,
    pub ctors: CtorSet,
    /// The elements of its key, in key order.
    pub elements: Vec<Element>,
    pub unique: bool,
    /// Whether a probe may fix a proper prefix of the elements.
    pub ordered: bool,
}

/// One element of an index's key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Element {
    /// A field every constructor of the index has.
    Field(String),
    /// Element `element` of the relation's declared index `index`, a computed field or another
    /// expression of the row.
    Derived { index: usize, element: usize },
    /// Element `element` of the relation's declared index `index`, a path through a constructor of
    /// a value-level sum. A row that holds another constructor there has no entry in the index.
    Through { index: usize, element: usize },
}

/// An index with an entry for every row a read wants, as [`IndexDesc::entering`] found it.
#[derive(Clone, Debug)]
pub(super) struct Entering(IndexDesc);

impl Entering {
    pub(super) fn desc(&self) -> &IndexDesc {
        &self.0
    }
}

impl IndexDesc {
    /// Returns the fields of an index whose every element is a field.
    pub fn fields(&self) -> Option<Vec<&str>> {
        self.elements
            .iter()
            .map(|e| match e {
                Element::Field(f) => Some(f.as_str()),
                Element::Derived { .. } | Element::Through { .. } => None,
            })
            .collect()
    }

    /// Returns the index for a read of rows of `ctors` to probe, or `None` when a row the read
    /// wants may have no entry in it. `holds` returns whether each row wanted holds every
    /// constructor on the path that is element `element` of declared index `index`.
    pub(super) fn entering(
        &self,
        ctors: &CtorSet,
        mut holds: impl FnMut(usize, usize) -> bool,
    ) -> Option<Entering> {
        let every = ctors.iter().all(|c| self.ctors.contains(c))
            && self.elements.iter().all(|e| match e {
                Element::Field(_) | Element::Derived { .. } => true,
                Element::Through { index, element } => holds(*index, *element),
            });
        every.then(|| Entering(self.clone()))
    }
}

impl Catalog {
    pub fn new(relations: BTreeMap<RelId, RelationDesc>) -> Catalog {
        let mut heaps = BTreeMap::new();
        let mut indexes = BTreeMap::new();
        for (r, d) in &relations {
            heaps.extend(d.heaps.iter().map(|(c, h)| (*h, (*r, *c))));
            indexes.insert(d.key_index, *r);
            indexes.extend(d.indexes.iter().map(|i| (i.id, *r)));
        }
        Catalog {
            relations,
            heaps,
            indexes,
        }
    }

    pub fn relations(&self) -> &BTreeMap<RelId, RelationDesc> {
        &self.relations
    }

    /// Returns the relation and constructor whose heap `h` is.
    pub fn heap_of(&self, h: HeapId) -> Option<(RelId, u32)> {
        self.heaps.get(&h).copied()
    }

    /// Returns the relation whose index or key index `i` is, with its description, also for an
    /// index [`Catalog::retain_indexes`] dropped.
    pub fn index_of(&self, i: IndexId) -> Option<(RelId, &RelationDesc)> {
        let r = *self.indexes.get(&i)?;
        Some((r, &self.relations[&r]))
    }

    /// Keep only the indexes `keep` admits; each relation's `key_index` still names its index.
    pub fn retain_indexes(&mut self, mut keep: impl FnMut(&IndexDesc) -> bool) {
        for d in self.relations.values_mut() {
            d.indexes.retain(&mut keep);
        }
    }

    /// Returns what this catalog, describing the relations of `now`, stores of the relations of
    /// `past`, an earlier version of the same log, named as `past` names them: each relation and
    /// constructor by its catalog id, its key index alone among its indexes, with the key's fields
    /// named as at `past`. A relation of `past` is left out when `now` lacks it, one of its
    /// constructors or a field of its key.
    pub fn viewed(&self, now: &Schema, past: &Schema) -> Catalog {
        let mut relations = BTreeMap::new();
        for (r, id) in past.ids().relation_ids() {
            let held = now.ids().relation_of(id);
            let Some(desc) = held.and_then(|n| Some((n, self.relations.get(&n)?))) else {
                continue;
            };
            if let Some(d) = viewed_relation(now, past, desc.0, r, desc.1) {
                relations.insert(r, d);
            }
        }
        Catalog::new(relations)
    }

    pub fn relation(&self, r: RelId) -> &RelationDesc {
        self.relations
            .get(&r)
            .unwrap_or_else(|| panic!("the catalog describes relation {r:?}"))
    }

    pub fn heap(&self, r: RelId, ctor: u32) -> HeapId {
        *self
            .relation(r)
            .heaps
            .get(&ctor)
            .unwrap_or_else(|| panic!("relation {r:?} has a heap for constructor {ctor}"))
    }
}

/// Returns `desc`, the description of relation `rel.0` of `now`, as relation `rel.1` of `past`
/// stores it, or `None` when `now` lacks one of its constructors or a field of its key.
fn viewed_relation(
    now: &Schema,
    past: &Schema,
    at_now: RelId,
    at_past: RelId,
    desc: &RelationDesc,
) -> Option<RelationDesc> {
    let (now_def, past_def) = (
        now.ty(now.relation(at_now).elem_def),
        past.ty(past.relation(at_past).elem_def),
    );
    let mut heaps = BTreeMap::new();
    let mut ctors = BTreeMap::new();
    for c in past_def.ctor_refs() {
        let k = now.ids().ctor_of(past.ids().ctor_id(c)?)?;
        heaps.insert(c.index(), *desc.heaps.get(&k.index())?);
        ctors.insert(k.index(), c.index());
    }
    let mut indexes = Vec::new();
    if let Some(key) = desc.indexes.iter().find(|i| i.id == desc.key_index) {
        let first = now_def.ctor_at(*key.ctors.first()?);
        let mut elements = Vec::with_capacity(key.elements.len());
        for e in &key.elements {
            let Element::Field(name) = e else {
                return None;
            };
            let f = now.ids().field_id(now_def.field(first, name)?)?;
            let held = past.ids().field_of(f)?;
            elements.push(Element::Field(past_def.field_def(held).name.clone()));
        }
        let mut cs: CtorSet = key
            .ctors
            .iter()
            .filter_map(|k| ctors.get(k).copied())
            .collect();
        cs.sort_unstable();
        indexes.push(IndexDesc {
            ctors: cs,
            elements,
            ..key.clone()
        });
    }
    Some(RelationDesc {
        heaps,
        key_index: desc.key_index,
        indexes,
    })
}

/// Returns the key elements of `def`, the declared index `i` of its relation.
pub fn declared_elements(i: usize, def: &IndexDef) -> Vec<Element> {
    (0..def.fields.len())
        .map(|k| match def.stored_field(k) {
            Some(f) => Element::Field(f.to_owned()),
            None if def.through_ctor(k) => Element::Through {
                index: i,
                element: k,
            },
            None => Element::Derived {
                index: i,
                element: k,
            },
        })
        .collect()
}
