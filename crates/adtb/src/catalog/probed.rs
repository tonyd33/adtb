use std::collections::BTreeSet;

use adtb_lang::schema::{ModuleDef, Schema, ValueDef};
use adtb_lang::types::RelId;

use crate::key::CtorId;
use crate::mvcc::Lock;
use crate::runtime::Runtime;
use adtb_store::storage::{PageError, Pager, Pid};

use super::Catalog;
use super::ids::{ctor_id, stored};
use super::indexed::HeldIndex;
use super::root::{Changing, Root};

impl Catalog {
    /// Returns the structures of the relations of the modules the engine declares when `engine`,
    /// else of every other module, each line naming relations and constructors by name: the
    /// root's change in progress, the next heap id, then for each module in name order a line
    /// `RELATION.CTOR heap N` for each constructor, followed by `RELATION.CTOR history heap N`
    /// when it has a history heap, a line `RELATION history key index N` when the relation has a
    /// history key index, a line `RELATION CLAUSE over CTOR | ...` for each index, and a line
    /// `TYPE order CTOR < ...` for each sum of several constructors the module declares, its
    /// constructors in order key order. A heap id or history key index owner counts from 0 at one
    /// past the highest id a structure of a relation the engine declares holds, its history
    /// included, and is negative below it; a relation the engine declares shows no id.
    pub(crate) fn probed<R: Runtime>(
        &self,
        pager: &Pager<R>,
        engine: bool,
    ) -> Result<Vec<String>, PageError> {
        let schema: &Schema = self.schema();
        let declared = |r| schema.module(schema.relation(r).module).engine;
        let own = self.heaps.iter().filter(|((r, _), _)| declared(*r));
        let base = own
            .map(|(_, h)| h.id().get())
            .chain(self.kept.ids(declared))
            .max()
            .map_or(0, |top| top + 1);
        let changing = match Root::read(&pager.read(self.root)?).changing() {
            Changing::Schema(_) => "Schema".to_owned(),
            Changing::None => "None".to_owned(),
            Changing::NamingSequences => "NamingSequences".to_owned(),
            Changing::Reindexing => "Reindexing".to_owned(),
        };
        let mut out = vec![
            format!("change {changing}"),
            format!("next heap {}", i64::from(self.next_heap) - i64::from(base)),
        ];
        let mut modules: Vec<&ModuleDef> = schema
            .modules
            .iter()
            .map(|m| &**m)
            .filter(|m| m.engine == engine)
            .collect();
        modules.sort_by(|a, b| a.name.cmp(&b.name));
        for m in modules {
            self.relations_of(m, base, &mut out);
            self.orders_of(m, &mut out);
        }
        Ok(out)
    }

    /// Add the lines of the heaps and indexes of each relation of `m` to `out`.
    fn relations_of(&self, m: &ModuleDef, base: u32, out: &mut Vec<String>) {
        let schema: &Schema = self.schema();
        for (name, value) in &m.values {
            let &ValueDef::Relation(r) = value else {
                continue;
            };
            let qualified = format!("{}::{name}", m.name);
            let ctors = schema.ty(schema.relation(r).elem_def).ctors();
            let ctor_names = ctors.iter().map(|c| c.name.as_str());
            let id = |id: u32| {
                if m.engine {
                    String::new()
                } else {
                    format!(" {}", i64::from(id) - i64::from(base))
                }
            };
            for (c, ctor) in ctor_names.enumerate() {
                let heap = &self.heaps[&(r, c as u32)];
                out.push(format!("{qualified}.{ctor} heap{}", id(heap.id().get())));
                if let Some(past) = self.kept.heap_id(r, c as u32) {
                    out.push(format!("{qualified}.{ctor} history heap{}", id(past)));
                }
            }
            if let Some(owner) = self.kept.index_owner(r) {
                out.push(format!("{qualified} history key index{}", id(owner)));
            }
            let named = |c: &u32| ctors[*c as usize].name.as_str();
            let mut indexes: Vec<String> = self
                .indexes
                .of(r)
                .map(|HeldIndex { spec: s, .. }| {
                    let over: Vec<&str> = s.ctors.iter().map(named).collect();
                    format!("{qualified} {} over {}", s.clause, over.join(" | "))
                })
                .collect();
            indexes.sort();
            out.extend(indexes);
        }
    }

    /// Add a line of the constructors of each sum of several constructors `m` declares, in order
    /// key order, to `out`.
    fn orders_of(&self, m: &ModuleDef, out: &mut Vec<String>) {
        let schema: &Schema = self.schema();
        for (name, &t) in &m.types {
            let ty = schema.ty(t);
            if ty.ctors().len() < 2 {
                continue;
            }
            let mut ordered: Vec<(Option<&_>, &str)> = ty
                .ctor_refs()
                .map(|c| {
                    let id = schema.ids().ctor_id(c);
                    let key = id.and_then(|id| self.keys.get(&id.raw()));
                    (key, ty.ctors()[c.index() as usize].name.as_str())
                })
                .collect();
            ordered.sort();
            let names: Vec<&str> = ordered.into_iter().map(|(_, n)| n).collect();
            out.push(format!("{}::{name} order {}", m.name, names.join(" < ")));
        }
    }

    /// Returns `lock` named by relation and constructor: `tuple REL.CTOR`, `page REL.CTOR`,
    /// `heap REL.CTOR` or `scan REL.CTOR`, or `range REL CLAUSE over CTOR | ...` or `index REL
    /// CLAUSE over CTOR | ...` naming the constructors it covers in declaration order. A heap or
    /// index no relation of the catalog holds is `another heap` or `another index`.
    pub(crate) fn lock_named(&self, lock: &Lock) -> String {
        match lock {
            Lock::Tuple(h) => format!("tuple {}", self.heap_named(*h)),
            Lock::Page(h) => format!("page {}", self.heap_named(*h)),
            Lock::Heap(h) => format!("heap {}", self.heap_named(*h)),
            Lock::Scan(h) => format!("scan {}", self.heap_named(*h)),
            Lock::Range(i, ctors) => format!("range {}", self.index_named(*i, ctors)),
            Lock::Index(i, ctors) => format!("index {}", self.index_named(*i, ctors)),
        }
    }

    fn qualified(&self, r: RelId) -> String {
        let relation = self.schema().relation(r);
        format!(
            "{}::{}",
            self.schema().module(relation.module).name,
            relation.name
        )
    }

    fn heap_named(&self, id: u32) -> String {
        let schema: &Schema = self.schema();
        let found = self.heaps.iter().find(|(_, h)| h.id().get() == id);
        found.map_or_else(
            || "another heap".to_owned(),
            |(&(r, c), _)| {
                let ctors = schema.ty(schema.relation(r).elem_def).ctors();
                format!("{}.{}", self.qualified(r), ctors[c as usize].name)
            },
        )
    }

    fn index_named(&self, root: Pid, ctors: &BTreeSet<CtorId>) -> String {
        let schema: &Schema = self.schema();
        let found = self
            .indexes
            .values()
            .find(|h| h.index.tree().root() == root);
        let Some(HeldIndex { spec, .. }) = found else {
            return "another index".to_owned();
        };
        let names = schema.ty(schema.relation(spec.relation).elem_def).ctors();
        let over: Vec<&str> = spec
            .ctors
            .iter()
            .filter(|&&c| ctors.contains(&stored(ctor_id(schema, spec.relation, c))))
            .map(|&c| names[c as usize].name.as_str())
            .collect();
        let relation = self.qualified(spec.relation);
        format!("{relation} {} over {}", spec.clause, over.join(" | "))
    }
}
