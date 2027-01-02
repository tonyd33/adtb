//! What the callables of a bundle read and write, as a reader of the catalog states it.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::BTreeSet;

use adtb_lang::check::{Compiled, Source};
use adtb_lang::ids::{CatFieldId, CatRelId, CatSetId, held_id};
use adtb_lang::kernel::{Kind, Terms, Tm};
use adtb_lang::limit::Spent;
use adtb_lang::reads::{self, KeySource, ReadSet};
use adtb_lang::schema::{Committed as CommittedSchema, Schema};
use adtb_lang::types::{RelId, Ty};

use crate::catalog::{Read, Reader, ctor_count};

/// The reads and writes of some terms over one schema: what checked terms read by inspection as
/// written, and what normal forms write.
#[derive(Clone, Debug, Default)]
pub(super) struct Reads {
    source: ReadSet,
    writes: BTreeSet<(RelId, u32)>,
    deletes: BTreeSet<RelId>,
}

impl Reads {
    /// Add what the normal form `root` of `terms` writes.
    pub(super) fn add_writes(&mut self, schema: &CommittedSchema, terms: &Terms, root: Tm) {
        let mut seen = BTreeSet::new();
        let mut stack = vec![root];
        while let Some(t) = stack.pop() {
            if seen.insert(t) {
                self.writes_of(schema, terms, t);
                stack.extend(terms.children(t));
            }
        }
    }

    /// Add what `src` reads by inspection, through the functions of the program of `compiled` it
    /// calls.
    ///
    /// Fail when its read set passes its limit.
    pub(super) fn add_source(&mut self, compiled: &Compiled, src: Source<'_>) -> Result<(), Spent> {
        self.add(reads::of(compiled, src)?);
        Ok(())
    }

    /// Add what `read` reads.
    pub(super) fn add(&mut self, read: ReadSet) {
        self.source.union(read);
    }

    /// Record the writes `t` makes itself.
    fn writes_of(&mut self, schema: &Schema, terms: &Terms, t: Tm) {
        match terms.kind(t) {
            Kind::Insert(r, rows) | Kind::Upsert { rel: r, rows, .. } => {
                self.written(schema, *r, element(terms.ty(*rows)));
            }
            Kind::Replace(r, _, f) => {
                let out = if let Ty::Fn(_, out) = terms.ty(*f) {
                    Some(&**out)
                } else {
                    None
                };
                self.written(schema, *r, out);
            }
            Kind::Rejects { into, .. } => self.written(schema, *into, None),
            Kind::Delete(r, _) => {
                self.deletes.insert(*r);
            }
            Kind::Var(..)
            | Kind::Const(..)
            | Kind::Prim(..)
            | Kind::Record(..)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(..)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(..)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {}
        }
    }

    /// Record a write into `r` of rows of type `row`: into its constructors, else into every
    /// constructor of `r`.
    fn written(&mut self, schema: &Schema, r: RelId, row: Option<&Ty>) {
        let ctors = if let Some(Ty::Data {
            ctors: Some(cs), ..
        }) = row
        {
            cs.clone()
        } else {
            (0..ctor_count(schema, r)).collect()
        };
        self.writes.extend(ctors.into_iter().map(|c| (r, c)));
    }

    /// Returns the reader of `bundle`, pinned at `version` with `schema` its schema, that reads
    /// and writes what these reads do.
    pub(super) fn reader(
        &self,
        schema: &Schema,
        bundle: &str,
        version: u64,
        hides_new: bool,
    ) -> Reader {
        let ids = schema.ids();
        let rel = |r: RelId| held_id(ids.relation_id(r));
        let mut reads: Vec<Read> = self
            .source
            .whole()
            .iter()
            .map(|&r| Read::Relation(rel(r)))
            .collect();
        for ((r, ctors), from) in self.source.references() {
            let sets: Vec<Option<CatSetId>> = match ctors {
                None => vec![None],
                Some(cs) => (schema.relation(*r).sets.iter())
                    .filter(|s| s.ctors.iter().all(|c| cs.contains(c)))
                    .map(|s| Some(held_id(ids.set_id(*r, &s.name))))
                    .collect(),
            };
            for &source in from {
                let field = match source {
                    KeySource::Row => continue,
                    KeySource::Field(f, of) => Some((held_id(ids.field_id(f)), of.map(rel))),
                    KeySource::Unknown => None,
                };
                // A key a field typed by the relation holds fits a selection of its every constructor.
                let sets = match field {
                    Some(_) if sets.is_empty() => &[None][..],
                    _ => &sets,
                };
                reads.extend(sets.iter().map(|&set| Read::Reference {
                    relation: rel(*r),
                    set,
                    field,
                }));
            }
        }
        let fields: BTreeSet<(CatRelId, CatFieldId)> = (self.source.charged().keys())
            .map(|c| (rel(c.rel), held_id(ids.field_id(c.field))))
            .collect();
        reads.extend(fields.into_iter().map(|(r, f)| Read::Field(r, f)));
        let writes = self
            .writes
            .iter()
            .map(|&(r, c)| {
                let ctor = schema.ty(schema.relation(r).elem_def).ctor_at(c);
                (rel(r), held_id(ctor.and_then(|c| ids.ctor_id(c))))
            })
            .collect();
        let written = self.writes.iter().map(|(r, _)| r).chain(&self.deletes);
        let uses = self.source.reached().iter().chain(written);
        Reader {
            uses: uses.map(|&r| rel(r)).collect(),
            bundle: bundle.to_owned(),
            version,
            hides_new,
            reads,
            writes,
        }
    }
}

/// Returns the element type of a set type.
fn element(ty: &Ty) -> Option<&Ty> {
    if let Ty::Set(t) | Ty::NonEmpty(t) = ty {
        Some(t)
    } else {
        None
    }
}
