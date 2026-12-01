//! What the callables of a bundle read and write, as a reader of the catalog states it.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::BTreeSet;

use adtb_lang::check::{Compiled, Source};
use adtb_lang::kernel::{Kind, Terms, Tm};
use adtb_lang::reads::{self, ReadSet};
use adtb_lang::schema::{Committed as CommittedSchema, Schema};
use adtb_lang::types::{RelId, Ty, TypeId};

use crate::catalog::{Read, Reader};

/// The reads and writes of some terms over one schema: what checked terms read by occurrence as
/// written, and what normal forms write.
#[derive(Clone, Debug, Default)]
pub(super) struct Reads {
    source: ReadSet,
    writes: BTreeSet<(RelId, u32)>,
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

    /// Add what `src` reads by occurrence, through the functions of the program of `compiled` it
    /// calls.
    pub(super) fn add_source(&mut self, compiled: &Compiled, src: Source<'_>) {
        let (schema, program) = (compiled.committed(), compiled.program());
        self.source.union(reads::of(schema, program, src));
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
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Delete(..)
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
        let qualified = |r: RelId| {
            let rel = schema.relation(r);
            format!("{}::{}", schema.module(rel.module).name, rel.name)
        };
        let mut reads: Vec<Read> = self
            .source
            .whole()
            .iter()
            .map(|&r| Read::Relation(qualified(r)))
            .collect();
        for (r, ctors) in self.source.references() {
            let set = ctors.as_ref().and_then(|cs| {
                schema
                    .relation(*r)
                    .sets
                    .iter()
                    .find(|s| same(&s.ctors, cs))
                    .map(|s| s.name.clone())
            });
            reads.push(Read::Reference {
                relation: qualified(*r),
                set,
            });
        }
        for &r in self.source.reached() {
            let def = schema.relation(r).elem_def;
            let names: BTreeSet<&str> = if self.source.rows().contains(&def) {
                field_names(schema, def)
            } else {
                self.source
                    .fields()
                    .iter()
                    .filter(|(d, n)| *d == def && field_names(schema, def).contains(n.as_str()))
                    .map(|(_, n)| n.as_str())
                    .collect()
            };
            reads.extend(names.into_iter().map(|n| Read::Field {
                relation: qualified(r),
                field: n.to_owned(),
            }));
        }
        let writes = self
            .writes
            .iter()
            .map(|&(r, c)| {
                let def = schema.relation(r).elem_def;
                (
                    qualified(r),
                    schema.ty(def).ctors()[c as usize].name.clone(),
                )
            })
            .collect();
        Reader {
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

fn ctor_count(schema: &Schema, r: RelId) -> u32 {
    let n = schema.ty(schema.relation(r).elem_def).ctors().len();
    u32::try_from(n).expect("a sum has fewer than 2^32 constructors")
}

fn same(a: &[u32], b: &[u32]) -> bool {
    let a: BTreeSet<&u32> = a.iter().collect();
    let b: BTreeSet<&u32> = b.iter().collect();
    a == b
}

/// Returns the name of every field of the rows of type `def`, header and constructors.
fn field_names(schema: &Schema, def: TypeId) -> BTreeSet<&str> {
    let t = schema.ty(def);
    t.header()
        .iter()
        .chain(t.ctors().iter().flat_map(|c| &c.fields))
        .map(|f| f.name.as_str())
        .collect()
}
