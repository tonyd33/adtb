//! What a statement reads besides the database file: the rows of its transaction's temp
//! relations and the records of the files it scans.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use adtb_file::Seen;
use adtb_lang::evolve::Source;
use adtb_lang::ids::TempRelId;
use adtb_lang::kernel::{Build, FileFormat, Prim, StatedVersion, Terms, Tm, Var};
use adtb_lang::schema::{Committed, Schema};
use adtb_lang::types::{CtorSet, RelId, Ty};
use adtb_store::storage::Driver;

use crate::exec::key_fields;
use crate::exec::{self, Val};

use super::eval::Eff;
use super::{Database, Error, Rejection, Stop, Withheld};
use crate::catalog;
use crate::runtime::{Completion, Op, Runtime};

/// What one transaction holds outside the database file: the rows of its temp relations and
/// the files its scans read.
#[derive(Clone, Debug, Default)]
pub(crate) struct Local {
    /// The rows of each temp relation, by its declaration and by key.
    temps: BTreeMap<TempRelId, Arc<BTreeMap<Val, Val>>>,
    /// The files each scanned path named, by name, with the BLAKE3 checksum of each read whole.
    pins: BTreeMap<String, Vec<Seen>>,
}

/// What a variable [`rewrite`] introduced stands for.
#[derive(Clone, Debug)]
pub(super) enum Input {
    /// The rows of temp relation `rel`, declared as `id`, of the constructors `ctors`, or of all.
    Temp {
        rel: RelId,
        id: TempRelId,
        ctors: Option<CtorSet>,
    },
    /// The rows the engine holds for volatile relation `rel` of the constructors `ctors`, or of
    /// all.
    Volatile { rel: RelId, ctors: Option<CtorSet> },
    /// The rows of the files `path` names, read in `format` at `row`, their constructor names
    /// at version `pins`, or at the schema's when `None`.
    File {
        format: FileFormat,
        path: Tm,
        row: Ty,
        pins: Option<u64>,
    },
}

/// Returns each read of a temp or volatile relation and each file scan reachable from `root`,
/// with what it reads.
pub(super) fn inputs(schema: &Schema, terms: &Terms, root: Tm) -> Vec<(Tm, Input)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut todo = vec![root];
    while let Some(t) = todo.pop() {
        if !seen.insert(t) {
            continue;
        }
        let kind = terms.kind(t);
        let input = if let Some((rel, s)) = kind.as_rel() {
            let ctors = s.clone();
            if let Some(id) = schema.temp_id(rel) {
                Some(Input::Temp { rel, id, ctors })
            } else if schema.relation(rel).volatile {
                Some(Input::Volatile { rel, ctors })
            } else {
                None
            }
        } else if let Some((Prim::ReadFile { format, pins }, args)) = kind.as_prim() {
            let Ty::Set(row) = terms.ty(t) else {
                panic!("a file scan is a set, by the typing of `ReadFile`")
            };
            Some(Input::File {
                format: *format,
                path: args[0],
                row: row.as_ref().clone(),
                pins: pins.as_ref().map(StatedVersion::number),
            })
        } else {
            None
        };
        todo.extend(terms.children(t));
        if let Some(input) = input {
            out.push((t, input));
        }
    }
    out
}

/// Returns `root` with each of its [`inputs`] replaced by a variable of its own, and what each
/// variable stands for.
pub(super) fn rewrite(schema: &Schema, terms: &mut Terms, root: Tm) -> (Tm, BTreeMap<Var, Input>) {
    let mut found: HashMap<Tm, (Var, Input)> = inputs(schema, terms, root)
        .into_iter()
        .map(|(t, input)| (t, (terms.var("input·", terms.ty(t).clone()), input)))
        .collect();
    let mut out = BTreeMap::new();
    let root = terms.substitute(schema, root, |terms, t, children| {
        let (v, mut input) = found.remove(&t)?;
        if let Input::File { path, .. } = &mut input {
            *path = children[0];
        }
        out.insert(v, input);
        Some(Build::new(schema, terms).var(v))
    });
    (root, out)
}

/// Returns `schema` with its constructors named as version `v` of `source`, the log `schema`
/// is a version of, names them, for the scan of `path`.
///
/// Errors: `Unscanned` naming `path` when the log holds no version `v` whose schema builds.
pub(super) fn named_at(
    schema: &Committed,
    source: &Source,
    v: u64,
    path: &str,
) -> Result<Committed, Error> {
    let at = catalog::source_at(source, v)
        .and_then(|s| s.schema().ok())
        .ok_or_else(|| Error::Unscanned {
            source: path.to_owned(),
            line: 0,
            detail: format!("the scan pins version {v}, which the log does not hold"),
        })?;
    Ok(schema.named_at(&at))
}

/// Returns the key of `row`, a row of temp relation `rel`: its one key field's value, or the
/// record of its key fields.
pub(super) fn temp_key(schema: &Schema, rel: RelId, row: &Val) -> Result<Val, Error> {
    let (at, single) = key_fields(schema, rel, &schema.relation(rel).elem)?;
    let c = row.ctor_of()?;
    let fs = row.fields()?;
    let mut parts = Vec::with_capacity(at.len());
    for a in &at {
        parts.push(fs[a.of(c)?].clone());
    }
    Ok(if single {
        parts.swap_remove(0)
    } else {
        Val::record(parts)
    })
}

impl Local {
    /// Put back the temp relation rows of `before`, keeping every file pinned since.
    pub(crate) fn restore_temps(&mut self, before: Local) {
        self.temps = before.temps;
    }

    /// Returns the rows of temp relation `id` of the constructors `ctors`, or of all.
    pub(super) fn rows(
        &self,
        id: TempRelId,
        ctors: Option<&CtorSet>,
    ) -> Result<BTreeSet<Val>, Error> {
        let mut out = BTreeSet::new();
        for v in self
            .temps
            .get(&id)
            .into_iter()
            .flat_map(|rows| rows.values())
        {
            if let Some(s) = ctors
                && !s.contains(&v.ctor_of()?)
            {
                continue;
            }
            out.insert(v.clone());
        }
        Ok(out)
    }

    /// Returns the row of temp relation `id` with key `key`.
    pub(super) fn by_key(&self, id: TempRelId, key: &Val) -> Option<&Val> {
        self.temps.get(&id).and_then(|rows| rows.get(key))
    }

    /// Apply `effects` on temp relations of `schema` as one change set.
    ///
    /// Errors:
    /// - `KeyViolation`, changing nothing, when an inserted row's key is held by a row
    ///   the change set keeps, or two rows of the result share a key.
    pub(crate) fn apply<'e>(
        &mut self,
        schema: &Schema,
        effects: impl IntoIterator<Item = &'e Eff>,
    ) -> Result<(), Error> {
        let mut plus: BTreeSet<(RelId, Val)> = BTreeSet::new();
        let mut minus: BTreeSet<(RelId, Val)> = BTreeSet::new();
        let mut inserted: Vec<(RelId, Val)> = Vec::new();
        for e in effects {
            match e {
                Eff::Ins(r, v) => {
                    plus.insert((*r, v.clone()));
                    inserted.push((*r, v.clone()));
                }
                Eff::Del(r, v) => {
                    minus.insert((*r, v.clone()));
                }
                Eff::Rep(r, v, n) => {
                    minus.insert((*r, v.clone()));
                    plus.insert((*r, n.clone()));
                }
            }
        }
        let id = |rel: RelId| {
            (schema.temp_id(rel)).expect("the effects applied here are of temp relations")
        };
        let violation = |relation: RelId, key: Val| {
            Err(Error::Rejected(Rejection::KeyViolation {
                relation,
                key: Withheld::key(relation, key),
            }))
        };
        for (r, v) in &inserted {
            let k = temp_key(schema, *r, v)?;
            if self
                .by_key(id(*r), &k)
                .is_some_and(|held| !minus.contains(&(*r, held.clone())))
            {
                return violation(*r, k);
            }
        }
        let mut next = self.temps.clone();
        for (r, v) in &minus {
            let k = temp_key(schema, *r, v)?;
            let rows = Arc::make_mut(next.entry(id(*r)).or_default());
            if rows.get(&k) == Some(v) {
                rows.remove(&k);
            }
        }
        let mut placed: BTreeSet<(RelId, Val)> = BTreeSet::new();
        for (r, v) in plus {
            let k = temp_key(schema, r, &v)?;
            if !placed.insert((r, k.clone())) {
                return violation(r, k);
            }
            Arc::make_mut(next.entry(id(r)).or_default()).insert(k, v);
        }
        self.temps = next;
        Ok(())
    }

    /// Pin the files `seen` that `path` named to the transaction. Fail with `FileChanged` when it
    /// read `path` before and it named others, or one of another checksum.
    pub(super) fn pin(&mut self, path: &str, seen: Vec<Seen>) -> Result<(), Error> {
        let pinned = (self.pins.entry(path.to_owned())).or_insert_with(|| seen.clone());
        let same = pinned.len() == seen.len()
            && (pinned.iter_mut().zip(seen)).all(|((name, sum), (now, read))| {
                *sum = sum.or(read);
                *name == now && (read.is_none() || *sum == read)
            });
        match same {
            true => Ok(()),
            false => Err(Error::FileChanged(path.to_owned())),
        }
    }
}

/// What the files of a statement are read through, in memory of its grant.
pub(crate) struct Reading<'s, R: Runtime> {
    rt: &'s R,
    drv: Driver<R>,
    arena: exec::Arena,
    stop: &'s Stop,
}

impl<R: Runtime> Database<R> {
    /// Returns what reads files in memory of `grant` until `stop` stops it.
    pub(crate) fn reading<'s>(
        &'s self,
        grant: &Arc<exec::Grant>,
        stop: &'s Stop,
    ) -> Reading<'s, R> {
        Reading {
            rt: &self.rt,
            drv: self.pager.drives().driver(),
            arena: grant.arena(),
            stop,
        }
    }
}

impl<R: Runtime> adtb_file::Host for Reading<'_, R> {
    type Error = Error;

    fn run(&mut self, op: Op) -> Result<Completion, Error> {
        if !matches!(op, Op::Close { .. }) {
            self.stop.check(self.rt.now())?;
        }
        Ok(self.drv.run(op))
    }

    fn take(&mut self, bytes: usize) -> Result<(), Error> {
        Ok(self.arena.grow(bytes)?)
    }

    fn give(&mut self, bytes: usize) {
        self.arena.release(bytes);
    }
}

impl From<adtb_file::Error> for Error {
    fn from(e: adtb_file::Error) -> Error {
        match e {
            adtb_file::Error::Outside(file) => {
                Error::Denied(format!("file `{file}` is outside file_roots"))
            }
            adtb_file::Error::Unreadable { source, detail } => Error::Unscanned {
                source,
                line: 0,
                detail,
            },
            adtb_file::Error::Changed(path) => Error::FileChanged(path),
            adtb_file::Error::NotYet(what) => {
                Error::Exec(exec::Error::Unsupported(what.to_owned()))
            }
        }
    }
}
