//! Translation of a callable's normal form at a pinned schema version to a later version: every
//! relation, type, constructor and field mapped by catalog id, a write's missing fields filled.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use walk::Spliced;

use crate::check::Compiled;
use crate::evolve::{
    Code, Does, Failed, Logged, Reached, Resolved, ResolvedBody, ResolvedField, ResolvedOp, RowFn,
    RowMap, Source,
};
use crate::ids::{CatCtorId, CatFieldId, CatFunctionId, CatRelId, CatTypeId, Space};
use crate::kernel::{Kind, Terms, Tm};
use crate::norm::{self, NormalProgram, NormalQuery};
use crate::permission::ReadNeeds;
use crate::reads::{Charge, ReadSet};
use crate::schema::{AheadRelation, Committed, FieldRef, Schema, Stage};
use crate::span::{Diag, FileDiag, Span};
use crate::types::*;

mod forms;
mod map;
mod past;
#[cfg(test)]
mod tests;
mod walk;

use map::Later;
pub use map::{Loss, Map, Part};
pub use past::{Kept, LogPasts, LogVersion, OfLog, Unkept, kept_apart};

/// Why a callable has no translation: the operator it fails across, when one is to blame, and
/// the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Untranslatable {
    pub operator: Option<String>,
    pub reason: String,
}

impl fmt::Display for Untranslatable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.operator {
            Some(op) => write!(f, "across `{op}`: {}", self.reason),
            None => f.write_str(&self.reason),
        }
    }
}

/// Why a callable's translation was not returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    Untranslatable(Untranslatable),
    /// The translation breaks an invariant of the kernel.
    Broken(norm::Error),
    /// The migration model fails on a migration of the log.
    Model(String),
    /// The text being compiled spent past its allowance.
    Spent(crate::limit::Spent),
}

impl From<Failed<Untranslatable>> for Refused {
    fn from(f: Failed<Untranslatable>) -> Refused {
        match f {
            Failed::Refused(u) => Refused::Untranslatable(u),
            Failed::Broken(d) => Refused::Model(d.message),
        }
    }
}

impl From<norm::Error> for Refused {
    fn from(e: norm::Error) -> Refused {
        match e.cause {
            norm::Cause::TooLarge(Some(s)) => Refused::Spent(s),
            norm::Cause::TooLarge(None) => Refused::Untranslatable(Untranslatable {
                operator: None,
                reason: e.to_string(),
            }),
            norm::Cause::Stuck(_) | norm::Cause::Invalid(_) => Refused::Broken(e),
        }
    }
}

impl From<Untranslatable> for Refused {
    fn from(u: Untranslatable) -> Refused {
        Refused::Untranslatable(u)
    }
}

/// One operator logged after the pin, or applied by a revert logged after it.
#[derive(Debug)]
struct Op {
    from: Origin,
    /// The logged operator's text, a revert's for each operator it applies.
    text: String,
    touches: Vec<Touch>,
    reverts: bool,
}

/// The fill of an operator that adds a field.
struct Fill {
    /// The fill, a function of the row before the operator.
    fun: Rc<RowFn>,
    /// The operator's text.
    text: String,
    /// The source the fill was written at.
    written: Source,
    /// What each relation the fill's schema takes as added later is at the later version.
    ahead: BTreeMap<Adder, Later>,
}

#[derive(Debug)]
enum Origin {
    /// Operator `.1` of migration `.0` of the log.
    Logged(usize, usize),
    /// A step of a revert, with the fill of the field it adds and the source it leaves.
    Reverted(Option<(Rc<RowFn>, Rc<Source>)>),
}

/// The translation from a pinned version to a later one.
#[derive(Debug)]
pub struct Pinned<'a> {
    map: Map<'a>,
    from_source: &'a Source,
    /// The source a fill was written at, while translating that fill's terms.
    fill_source: Option<&'a Source>,
    to_source: &'a Source,
    /// The later version's schema and program.
    to: Compiled<&'a Schema>,
    hide_new: bool,
    ops: Rc<[Op]>,
    normal: Rc<RefCell<Option<Rc<NormalProgram>>>>,
}

type R<T> = Result<T, Failed<Untranslatable>>;

/// The constructors at the later version new since the pin a translation reaches, each with its
/// relation.
type Fresh = BTreeSet<(RelId, u32)>;

/// A header field projected of rows that may hold a constructor new since the pin, the type and
/// the constructor at the later version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ProjectedField {
    def: TypeId,
    ctor: u32,
    field: FieldRef,
}

/// Header fields projected of rows that may hold a constructor new since the pin: the type and
/// the constructor at the later version, with the field.
type Projected = BTreeSet<ProjectedField>;

/// What an operator does to an object, and the object.
type Touch = (Does, Reached);

fn shared(d: Does, id: u64) -> Touch {
    (d, Reached::Object(Space::Shared, id))
}

fn field(d: Does, id: u64) -> Touch {
    (d, Reached::Object(Space::Field, id))
}

fn refused(operator: Option<String>, reason: impl Into<String>) -> Failed<Untranslatable> {
    Failed::Refused(Untranslatable {
        operator,
        reason: reason.into(),
    })
}

impl<'a> Pinned<'a> {
    /// Returns the translation from `from`, the schema of `from_source` with any functions of
    /// the bundle, to `to`, the schema of `to_source` and its program, a later version of the
    /// same log. A bundle that declares `hide new constructors` is `hide_new`.
    pub fn new(
        from: &'a Schema,
        from_source: &'a Source,
        to: &'a Compiled<impl crate::check::AsSchema>,
        to_source: &'a Source,
        hide_new: bool,
    ) -> Result<Pinned<'a>, Refused> {
        let compiled = to.viewed();
        let to = to.schema();
        let mut ops = Vec::new();
        for (i, logged) in to_source.log().iter().enumerate() {
            if logged.number() <= from_source.version() {
                continue;
            }
            let resolved = to_source.resolved(logged.number()).map_err(|f| {
                let first = logged.operators().first();
                failed(first.map(|op| operator_text(logged.text(), op)), f)
            })?;
            for (k, (op, r)) in logged.operators().iter().zip(resolved).enumerate() {
                let text = operator_text(logged.text(), op);
                let reverts = matches!(r.op, Resolved::Revert { .. });
                ops.push(Op {
                    from: Origin::Logged(i, k),
                    text: text.clone(),
                    touches: r.objects(),
                    reverts,
                });
                if reverts {
                    ops.extend(reverted(logged, k, &text)?);
                }
            }
        }
        Ok(Pinned {
            map: Map::new(from, to),
            from_source,
            fill_source: None,
            to_source,
            to: compiled,
            hide_new,
            ops: ops.into(),
            normal: Rc::default(),
        })
    }

    /// Returns this translation over terms of `from`, the schema of an operator's fill written
    /// at `fill_source` or the later version itself, to the same later version, where the
    /// relation `from` takes as one `by` adds later is `ahead[by]`.
    fn over<'b>(
        &self,
        from: &'b Schema,
        fill_source: Option<&'b Source>,
        ahead: BTreeMap<Adder, Later>,
    ) -> Pinned<'b>
    where
        'a: 'b,
    {
        Pinned {
            map: Map::over(from, self.map.to, ahead),
            from_source: self.from_source,
            fill_source,
            to_source: self.to_source,
            to: self.to.clone(),
            hide_new: self.hide_new,
            ops: self.ops.clone(),
            normal: self.normal.clone(),
        }
    }

    pub fn map(&self) -> &Map<'a> {
        &self.map
    }

    /// Returns the translation of `q`, the normal form of a query or transaction at the pinned
    /// version, with the requirements at the later version of what the translation reads: what
    /// `reads`, the read set of `q`, reads, of the constructors and fields the later version
    /// keeps; each constructor new since the pin it ranges over or follows a reference into, with
    /// each header field `reads` charges of a constructor of the same relation; and what each
    /// default and fill it splices reads.
    ///
    /// Fail when it reads a field or constructor the later version lost, or when a value it
    /// returns, takes, compares, orders or passes to a function does not carry whole; when a
    /// constructor it writes is enabled at the pin and not later; when an operator it meets is
    /// one this translation does not cross; when a relation `reads` reaches is gone or a field it
    /// charges of a kept constructor has no image. Fail with [`Refused::Broken`] when the
    /// translation breaks an invariant of the kernel.
    pub fn query(
        &self,
        q: &NormalQuery,
        reads: &ReadSet,
    ) -> Result<(NormalQuery, ReadNeeds), Refused> {
        self.query_split(q, reads, reads, None)
    }

    /// Returns what [`Pinned::query`] does, where `present` is what `q` reads outside the bodies
    /// of its reads of the past, `reads` all it reads and `typed` the schema `q` is typed at.
    /// Each read of the past keeps its body at the pin, typed at `typed`, and fails only on what
    /// `present` reads; of what `reads` alone reads, the requirements hold what the later version
    /// keeps. With no `typed`, translate each read of the past as any other term.
    pub fn query_split(
        &self,
        q: &NormalQuery,
        present: &ReadSet,
        reads: &ReadSet,
        typed: Option<&Arc<Committed>>,
    ) -> Result<(NormalQuery, ReadNeeds), Refused> {
        self.uncrossed(q)?;
        let mut out = Terms::default();
        let mut w = walk::Walk::new(self, q.valid().shared(), typed);
        w.mark()?;
        let mut params = Vec::with_capacity(q.params().len());
        for &p in q.params() {
            let ty = &q.terms().var_info(p).ty;
            self.map
                .whole(ty, true, false)
                .map_err(|l| self.lost(&l, "takes a parameter of"))?;
            params.push(w.var(&mut out, p)?);
        }
        self.map
            .whole(q.terms().ty(q.body()), false, false)
            .map_err(|l| self.lost(&l, "returns"))?;
        let writes = q.terms().kind(q.body()).as_transact().is_some();
        let body = w.tm(&mut out, q.body(), None)?;
        w.written_once()?;
        let Spliced {
            mut needs,
            fresh,
            projected,
        } = w.spliced();
        needs.union(self.read_set(present, &fresh, &projected, false)?);
        needs.union(self.read_set(reads, &Fresh::new(), &Projected::new(), true)?);
        Ok((
            NormalQuery::validated(self.map.to, out, params, body).map_err(|e| match e.cause {
                norm::Cause::Invalid(why) if writes && why.0.misfit() => {
                    let why = "a value it writes has a type its place no longer admits";
                    Refused::from(refused(None, why))
                }
                _ => Refused::from(e),
            })?,
            needs,
        ))
    }

    /// Returns the image of `rel` at the later version and of its constructor set `set`, every
    /// constructor at the later version when `hide_new` does not hold and `set` is `None`, noting
    /// in `fresh` each constructor of the image new since the pin.
    fn image(
        &self,
        rel: RelId,
        set: &Option<CtorSet>,
        hide_new: bool,
        fresh: &mut Fresh,
    ) -> R<(RelId, Option<CtorSet>)> {
        let at = self
            .map
            .relation(rel)
            .ok_or_else(|| self.gone_relation(rel))?;
        let def = self.map.from.relation(rel).elem_def;
        let set = self.map.set(def, set, hide_new);
        let to = self.map.to;
        let count = to.ty(to.relation(at).elem_def).ctors().len() as u32;
        let images = set.clone().unwrap_or_else(|| (0..count).collect());
        for k in images {
            if self.map.ctor_back(def, k).is_none() {
                fresh.insert((at, k));
            }
        }
        Ok((at, set))
    }

    /// Returns the requirements of reading what the default at position `i` among those of `rel`,
    /// the default of field `name`, reads at the later version.
    fn default_reads(&self, rel: RelId, i: usize, name: &str) -> R<ReadNeeds> {
        let src =
            self.to.program().default_source(rel, i).ok_or_else(|| {
                refused(None, format!("the default of `{name}` has no checked term"))
            })?;
        let same = self.over(self.map.to, None, BTreeMap::new());
        let reads = crate::reads::of(&self.to, src).map_err(|_| {
            refused(
                None,
                format!("the reads of the default of `{name}` pass this build's limits"),
            )
        })?;
        same.read_set(&reads, &Fresh::new(), &Projected::new(), false)
    }

    /// Returns the requirements at the later version of reading what `reads`, a read set at the
    /// pinned version, reads: each constructor it ranges over, follows a reference into or reads
    /// a field of, with its key, and each field it reads, of the constructors the later version
    /// keeps; and each constructor of `fresh` ranged, with each header field `projected` holds of
    /// it.
    ///
    /// Fail, unless `kept`, when a relation `reads` reaches is gone, or a field it charges of a
    /// kept constructor has no image; when `kept`, leave each out.
    fn read_set(
        &self,
        reads: &ReadSet,
        fresh: &Fresh,
        projected: &Projected,
        kept: bool,
    ) -> R<ReadNeeds> {
        let (from, to) = (self.map.from, self.map.to);
        let mut out = ReadNeeds::none();
        let referenced = reads
            .references()
            .keys()
            .map(|(r, admits)| (*r, from.selected(from.relation(*r).elem_def, admits)));
        let ranged = reads.ranged().iter().map(|(&r, cs)| (r, cs.clone()));
        for (r, cs) in ranged.chain(referenced) {
            let Some(at) = self.map.relation(r) else {
                if kept {
                    continue;
                }
                return Err(self.gone_relation(r));
            };
            let def = from.relation(r).elem_def;
            for k in cs.into_iter().filter_map(|c| self.map.ctor(def, c)) {
                out.range(to, at, k);
            }
        }
        for &Charge {
            rel: r,
            ctor: c,
            field: f,
        } in reads.charged().keys()
        {
            let Some(at) = self.map.relation(r) else {
                if kept {
                    continue;
                }
                return Err(self.gone_relation(r));
            };
            let def = from.relation(r).elem_def;
            let Some(k) = self.map.ctor(def, c) else {
                continue;
            };
            let name = &from.ty(def).field_def(f).name;
            let image = self.map.field(def, Some(c), name).and_then(|n| {
                let td = to.ty(to.relation(at).elem_def);
                td.field(td.ctor_at(k), &n)
            });
            let Some(image) = image else {
                if kept {
                    continue;
                }
                let id = map::field_id(from, def, c, name);
                return Err(refused(
                    self.blame_field(id, false),
                    format!(
                        "it reads field `{name}` of `{}`, which the current version lacks",
                        self.ctor_name(def, c)
                    ),
                ));
            };
            out.read_field(to, at, k, image);
        }
        for &(at, n) in fresh {
            out.range(to, at, n);
            let def = to.relation(at).elem_def;
            for &ProjectedField { field: f, .. } in
                projected.iter().filter(|p| (p.def, p.ctor) == (def, n))
            {
                out.read_field(to, at, n, f);
            }
        }
        Ok(out)
    }

    /// Returns the refusal of a value that `what` a type that does not carry whole.
    fn lost(&self, l: &Loss, what: &str) -> Failed<Untranslatable> {
        let from = self.map.from;
        match l {
            Loss::Type(def) => {
                let id = from.ids().type_id(*def).map(CatTypeId::raw);
                refused(
                    self.blame(id.map(|id| shared(Does::Drops, id))),
                    format!(
                        "it {what} `{}`, which the current version lacks",
                        from.ty(*def).name
                    ),
                )
            }
            Loss::Relation(rel) => self.gone_relation(*rel),
            Loss::Ctor(def, c) => refused(
                self.blame_ctor(*def, *c),
                format!(
                    "it {what} `{}`, which the current version lacks",
                    self.ctor_name(*def, *c)
                ),
            ),
            Loss::Field {
                ty,
                field,
                id,
                added,
            } => refused(
                self.blame_field(*id, *added),
                format!("it {what} `{ty}` whole, and its field `{field}` differs"),
            ),
            Loss::Order(def) => refused(
                self.blame(self.reorders(*def)),
                format!(
                    "it {what} `{}` ordered, and its order differs",
                    from.ty(*def).name
                ),
            ),
            Loss::KeyOrder(rel) => {
                let r = from.relation(*rel);
                let key: Vec<u64> = r
                    .key
                    .iter()
                    .filter_map(|f| map::field_id(from, r.elem_def, 0, f))
                    .collect();
                refused(
                    self.blame(key.iter().map(|&f| field(Does::Renames, f))),
                    format!("it {what} `Key {}` ordered, and its order differs", r.name),
                )
            }
            Loss::Later(name) => refused(
                None,
                format!("it reaches `{name}`, which the current version lacks"),
            ),
            Loss::Inferred => Failed::Broken(Diag::internal(
                Span::default(),
                format!("it {what} a sum still being inferred"),
            )),
            Loss::Unlinked(name) => refused(
                None,
                format!("it reaches `{name}`, which the fill's migration adds after the fill"),
            ),
            Loss::Renamed { part, name, id } => refused(
                self.blame(id.map(|id| match part {
                    Part::Field => field(Does::Renames, id),
                    Part::Type | Part::Ctor | Part::Relation => shared(Does::Renames, id),
                })),
                format!("it {what} `{name}`, which the current version names otherwise"),
            ),
        }
    }

    fn gone_relation(&self, rel: RelId) -> Failed<Untranslatable> {
        let id = self.map.from.ids().relation_id(rel).map(CatRelId::raw);
        refused(
            self.blame(id.map(|id| shared(Does::Drops, id))),
            format!(
                "it reaches `{}`, which the current version lacks",
                self.map.from.relation(rel).name
            ),
        )
    }

    /// Returns the text of the first operator since the pin that does one of `of`, else of the
    /// first revert since the pin.
    fn blame(&self, of: impl IntoIterator<Item = Touch>) -> Option<String> {
        let of: Vec<Touch> = of.into_iter().collect();
        (self.ops.iter())
            .find(|o| o.touches.iter().any(|t| of.contains(t)))
            .or_else(|| self.ops.iter().find(|o| o.reverts))
            .map(|o| o.text.clone())
    }

    /// Returns the catalog id constructor `c` of `def` has at the earlier version.
    fn ctor_id(&self, def: TypeId, c: u32) -> Option<u64> {
        let from = self.map.from;
        let c = from.ty(def).ctor_at(c)?;
        from.ids().ctor_id(c).map(CatCtorId::raw)
    }

    /// Returns the text of the first operator that removes, splits, unnests, merges or nests
    /// constructor `c` of `def`.
    fn blame_ctor(&self, def: TypeId, c: u32) -> Option<String> {
        let id = self.ctor_id(def, c);
        self.blame(
            id.into_iter()
                .flat_map(|x| [shared(Does::Drops, x), shared(Does::Restructures, x)]),
        )
    }

    /// Returns the text of the first operator that defines, redefines or drops function or
    /// aggregate `id`.
    fn blame_code(&self, id: Option<CatFunctionId>) -> Option<String> {
        self.blame(id.map(|id| (Does::Recodes, Reached::Object(Space::Function, id.raw()))))
    }

    /// Returns the text of the first operator that adds field `id` when `added`, else drops it,
    /// or that moves or alters it.
    fn blame_field(&self, id: Option<u64>, added: bool) -> Option<String> {
        self.blame(id.into_iter().flat_map(|f| {
            let gone = if added { Does::Adds } else { Does::Drops };
            [gone, Does::Moves, Does::Alters].map(|d| field(d, f))
        }))
    }

    /// Returns what an operator does that changes the order of `def`: it adds a constructor to
    /// `def`, or adds, drops or moves a field of `def` at either version.
    fn reorders(&self, def: TypeId) -> Vec<Touch> {
        let to = self.map.def(def);
        let from = self
            .map
            .from
            .ids()
            .field_ids()
            .filter(|(f, _)| f.def() == def);
        let later = self.map.to.ids().field_ids();
        let fields = from
            .chain(later.filter(|(f, _)| Some(f.def()) == to))
            .flat_map(|(_, f)| [Does::Adds, Does::Drops, Does::Moves].map(|d| field(d, f.raw())));
        let id = self.map.from.ids().type_id(def);
        let extends = id.map(|t| shared(Does::Extends, t.raw()));
        extends.into_iter().chain(fields).collect()
    }

    /// Refuse a callable that meets an operator this translation does not cross: a split,
    /// merge, nest or unnest of a type it reaches, a move or alter of a field of one, a rekey of
    /// a relation it reaches. A revert is judged by the operators it applies, which follow it.
    fn uncrossed(&self, q: &NormalQuery) -> R<()> {
        let from = self.map.from;
        let mut defs = BTreeSet::new();
        let mut rels = BTreeSet::new();
        for t in present_types(q) {
            from.reached(t, &mut defs, &mut rels);
        }
        defs.extend(rels.iter().map(|&r| from.relation(r).elem_def));
        let ids = &self.map.from.ids();
        let crosses = |(does, reached): &Touch| {
            let id = |space: Space| match reached {
                Reached::Object(s, id) if *s == space => Some(*id),
                Reached::Object(..) | Reached::Module(_) => None,
            };
            #[deny(
                clippy::wildcard_enum_match_arm,
                clippy::match_wildcard_for_single_variants
            )]
            match does {
                Does::Restructures => id(Space::Shared)
                    .and_then(|c| ids.ctor_of(CatCtorId::from_raw(c)))
                    .is_some_and(|c| defs.contains(&c.def())),
                Does::Moves | Does::Alters => id(Space::Field)
                    .and_then(|f| ids.field_of(CatFieldId::from_raw(f)))
                    .is_some_and(|f| defs.contains(&f.def())),
                Does::Rekeys => id(Space::Shared)
                    .and_then(|r| ids.relation_of(CatRelId::from_raw(r)))
                    .is_some_and(|r| rels.contains(&r)),
                Does::Names
                | Does::Adds
                | Does::Drops
                | Does::Renames
                | Does::Stops
                | Does::Recodes
                | Does::Extends => false,
            }
        };
        for o in self.ops.iter() {
            let hit = o.touches.iter().any(crosses);
            if hit {
                return Err(refused(
                    Some(o.text.clone()),
                    "it reaches what the operator changes, and this engine does not translate \
                     across it",
                ));
            }
        }
        Ok(())
    }

    /// Refuse a write into constructor `c` of relation `rel` that is enabled at the pin and not
    /// at the later version.
    fn writable(&self, rel: RelId, c: u32) -> R<()> {
        let to_rel = self.map.relation(rel);
        let def = self.map.from.relation(rel).elem_def;
        let (Some(to_rel), Some(k)) = (to_rel, self.map.ctor(def, c)) else {
            return Err(refused(
                self.blame_ctor(def, c),
                format!(
                    "it writes `{}`, which the current version lacks",
                    self.ctor_name(def, c)
                ),
            ));
        };
        let was = self.map.from.stage(rel, c);
        let now = self.map.to.stage(to_rel, k);
        if was == Stage::Enabled && now != Stage::Enabled {
            let id = self.ctor_id(def, c);
            let op = self.blame(id.map(|id| shared(Does::Stops, id)));
            let state = now.name();
            return Err(refused(
                op,
                format!(
                    "it writes `{}`, which is {state} now",
                    self.ctor_name(def, c)
                ),
            ));
        }
        Ok(())
    }

    fn ctor_name(&self, def: TypeId, c: u32) -> String {
        let t = self.map.from.ty(def);
        let ctor = t.ctors().get(c as usize).map_or("", |k| k.name.as_str());
        format!("{}.{ctor}", t.name)
    }

    /// Returns the normal forms of the later version's schema bodies.
    fn normal(&self) -> R<Rc<NormalProgram>> {
        if let Some(n) = self.normal.borrow().as_ref() {
            return Ok(n.clone());
        }
        let n = Rc::new(norm::program(&self.to).map_err(|e| refused(None, e.to_string()))?);
        *self.normal.borrow_mut() = Some(n.clone());
        Ok(n)
    }

    /// Returns the fill of the operator that added field `name` of constructor `c` of `def`, at
    /// the later version.
    fn fill(&self, def: TypeId, c: u32, name: &str) -> R<Option<Fill>> {
        let Some(id) = map::field_id(self.map.to, def, c, name) else {
            return Ok(None);
        };
        let Some(o) = self
            .ops
            .iter()
            .find(|o| o.touches.contains(&field(Does::Adds, id)))
        else {
            return Ok(None);
        };
        let found = match &o.from {
            Origin::Logged(i, k) => {
                let logged = &self.to_source.log()[*i];
                let (_, steps) = logged
                    .stepped(*k)
                    .map_err(|f| failed(Some(o.text.clone()), f))?;
                let after = steps.last().map(|s| s.after.source().clone());
                filled(steps.into_iter().flat_map(|s| s.maps)).zip(after)
            }
            Origin::Reverted(fill) => fill
                .as_ref()
                .map(|(f, after)| (f.clone(), (**after).clone())),
        };
        Ok(found.map(|(f, written)| Fill {
            ahead: self.ahead_at(&f.schema, &o.from),
            fun: f,
            text: o.text.clone(),
            written,
        }))
    }

    /// Returns what each relation `fill`, the schema of the fill of operator `origin`, takes as
    /// added later is at the later version, by what adds it.
    fn ahead_at(&self, fill: &Schema, origin: &Origin) -> BTreeMap<Adder, Later> {
        let later = |a: &AheadRelation| {
            let name = a.name.to_string();
            let (Origin::Logged(m, _), Adder::Operator(k)) = (origin, a.by) else {
                return Later::Unlinked(name);
            };
            let added = self
                .ops
                .iter()
                .find_map(|o| match (&o.from, o.touches.first()) {
                    (
                        Origin::Logged(i, j),
                        Some((Does::Adds, Reached::Object(Space::Shared, relation))),
                    ) if (*i, *j) == (*m, k) => Some(CatRelId::from_raw(*relation)),
                    _ => None,
                });
            let Some(added) = added else {
                return Later::Unlinked(name);
            };
            match self.map.to.ids().relation_of(added) {
                Some(rel) => Later::At(rel),
                None => Later::Lacked(name),
            }
        };
        fill.ahead.iter().map(|a| (a.by, later(a))).collect()
    }

    /// Returns whether function `f` of the pin has the same code at the later version, and its
    /// id there.
    fn function(&self, f: FnId) -> Option<FnId> {
        let id = self.map.from.ids().function_id(f)?;
        let to = self.map.to.ids().function_of(id)?;
        self.same_code(id.raw()).then_some(to)
    }

    fn aggregate(&self, a: u32) -> Option<u32> {
        let id = self.map.from.ids().aggregate_id(a as usize)?;
        let to = self.map.to.ids().aggregate_of(id)? as u32;
        self.same_code(id.raw()).then_some(to)
    }

    /// Returns whether function or aggregate `id` has its current code at the pin and, in a
    /// fill's terms, where the fill was written.
    fn same_code(&self, id: u64) -> bool {
        let Some(now) = code_of(self.to_source, id) else {
            return false;
        };
        let same = |s: &Source| code_of(s, id).is_some_and(|c| c.same(&now));
        same(self.from_source) && self.fill_source.is_none_or(same)
    }
}

fn failed(operator: Option<String>, f: Failed<Vec<Diag>>) -> Failed<Untranslatable> {
    f.map_refused(|ds| Untranslatable {
        operator,
        reason: ds
            .into_iter()
            .map(|d| d.message)
            .collect::<Vec<_>>()
            .join("; "),
    })
}

fn filled(maps: impl IntoIterator<Item = RowMap>) -> Option<Rc<RowFn>> {
    maps.into_iter().find_map(|m| match m {
        RowMap::Fill { fill, .. } => Some(Rc::new(fill)),
        _ => None,
    })
}

/// Returns each operator that revert `k` of `logged`, whose text is `text`, applies, as applying
/// it resolved it.
fn reverted(logged: &Logged, k: usize, text: &str) -> R<Vec<Op>> {
    let (_, steps) = logged
        .stepped(k)
        .map_err(|f| failed(Some(text.to_string()), f))?;
    let mut out = Vec::new();
    for s in steps {
        if let Some(a) = &s.applied {
            let r = a.clone();
            let fill = match r.op {
                Resolved::Field(ResolvedField::Add { .. }) => {
                    filled(s.maps).map(|f| (f, Rc::new(s.after.source().clone())))
                }
                _ => None,
            };
            out.push(Op {
                from: Origin::Reverted(fill),
                text: text.to_string(),
                touches: r.objects(),
                reverts: matches!(r.op, Resolved::Revert { .. }),
            });
        }
    }
    Ok(out)
}

fn code_of(s: &Source, id: u64) -> Option<Code> {
    let found = s.functions().ok()?.into_iter().find(|f| f.id == id);
    found.map(|f| f.code)
}

fn runs_outside(c: &Code) -> bool {
    matches!(c, Code::Host { .. } | Code::Wasm { .. })
}

/// An operator that takes a function from its host or Wasm code, and the function's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostConflict {
    pub operator: String,
    pub function: String,
}

/// Returns the first function `pin` holds that the last migration, by a `redefine fn`, a `drop fn`
/// or a `revert` when it resolves, takes from its code in `before` to one other than its code at
/// `pin`, a host or Wasm function's at any of the three, with the operator to blame. A function
/// `next` lacks has no code. Fail when a source's functions do not resolve.
pub fn host_conflict(
    before: &Source,
    pin: &Source,
    next: &Source,
) -> Result<Option<HostConflict>, Vec<FileDiag>> {
    let (was, now) = (codes(before)?, codes(next)?);
    let mut functions = pin.functions()?.into_iter().filter(|f| {
        let now = now.get(&f.id);
        let same = |c: &Code| now.is_some_and(|n| c.same(n));
        was.get(&f.id).is_some_and(|was| {
            !same(was)
                && !same(&f.code)
                && (runs_outside(&f.code) || runs_outside(was) || now.is_some_and(runs_outside))
        })
    });
    Ok(functions.find_map(|f| {
        blamed(next, f.id).map(|op| HostConflict {
            operator: op,
            function: f.name,
        })
    }))
}

fn codes(s: &Source) -> Result<BTreeMap<u64, Code>, Vec<FileDiag>> {
    Ok(s.functions()?.into_iter().map(|f| (f.id, f.code)).collect())
}

/// Returns the name at `pin` of the first function `pin` holds as a host or Wasm function that
/// `now` holds with other code or lacks. Fail when a source's functions do not resolve.
pub fn held_other_code(pin: &Source, now: &Source) -> Result<Option<String>, Vec<FileDiag>> {
    let now = codes(now)?;
    let other = pin
        .functions()?
        .into_iter()
        .find(|h| runs_outside(&h.code) && !now.get(&h.id).is_some_and(|c| h.code.same(c)));
    Ok(other.map(|h| h.name))
}

/// Returns the first line of the operator of the last migration of `next` that changes function
/// `id`, its first operator's when the migration does not resolve, and `None` when it resolves
/// and no operator changes `id`.
fn blamed(next: &Source, id: u64) -> Option<String> {
    let logged = next.log().last()?;
    let changes = |r: &ResolvedOp| match r.op {
        Resolved::Revert { .. } => true,
        Resolved::Body(
            ResolvedBody::RedefineFn { function, .. } | ResolvedBody::DropFn { function },
        ) => function == id,
        _ => false,
    };
    let at = match next.resolved(logged.number()) {
        Ok(ops) => ops.iter().position(changes)?,
        Err(_) => 0,
    };
    Some(
        logged
            .operators()
            .get(at)
            .map_or_else(String::new, |op| operator_text(logged.text(), op)),
    )
}

/// Returns the first line of operator `op` of migration `text`.
pub fn operator_text(text: &str, op: &crate::ast::Operator) -> String {
    text.get(op.span.start as usize..op.span.end as usize)
        .and_then(|s| s.lines().next())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The fields of a constructor value a fill reads its row through.
#[derive(Debug)]
struct Given {
    ctor: u32,
    fields: BTreeMap<String, Tm>,
}

/// Returns `kind`'s terms that stay the value of a write's row or a part of it: a branch, a body,
/// an element, a field.
#[deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]
fn carries(kind: &Kind) -> Vec<bool> {
    let n = kind.children().len();
    let mut out = vec![false; n];
    match kind {
        Kind::If(..) => {
            out[1] = true;
            out[2] = true;
        }
        Kind::Let(..) | Kind::LetBang(..) | Kind::For(..) | Kind::Block(..) => out[1] = true,
        Kind::Case { .. } => out.iter_mut().skip(1).for_each(|b| *b = true),
        Kind::Singleton(_)
        | Kind::Union(..)
        | Kind::Record(..)
        | Kind::Ctor { .. }
        | Kind::Restrict(..)
        | Kind::Fix(..) => out.iter_mut().for_each(|b| *b = true),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Field(..)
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
        | Kind::EmptySet
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Top { .. }
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Only(..)
        | Kind::At { .. }
        | Kind::AtApart { .. }
        | Kind::Present { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Upsert { .. }
        | Kind::Rejects { .. }
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::Transact(..) => {}
    }
    out
}

/// Returns the type of each parameter of `q`, of each term its body reaches outside the bodies of
/// its reads of the past, and of each variable those terms read or bind.
fn present_types(q: &NormalQuery) -> Vec<&Ty> {
    let terms = q.terms();
    let mut out: Vec<&Ty> = q.params().iter().map(|v| &terms.var_info(*v).ty).collect();
    let mut seen = std::collections::HashSet::new();
    let mut todo = vec![q.body()];
    while let Some(t) = todo.pop() {
        if !seen.insert(t) {
            continue;
        }
        let kind = terms.kind(t);
        out.push(terms.ty(t));
        if let Kind::Var(v) = kind {
            out.push(&terms.var_info(*v).ty);
        }
        out.extend(
            kind.bound()
                .into_iter()
                .flatten()
                .map(|v| &terms.var_info(v).ty),
        );
        if let Kind::At { point, .. } = kind {
            todo.push(*point);
        } else {
            todo.extend(kind.children());
        }
    }
    out
}
