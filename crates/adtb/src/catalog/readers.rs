use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::ast::{CtorOperator, Operator, OperatorKind};
use adtb_lang::check::{AsSchema, Compiled};
use adtb_lang::evolve::Source;
use adtb_lang::schema::{FieldPart, Schema, Stage, Uniqueness};
use adtb_lang::translate::operator_text;
use adtb_lang::types::{RelId, RelRef, Ty, TypeId};

use super::ids::{
    CatConstraintId, CatCtorId, CatFieldId, CatIndexId, CatRelId, CatSetId, CatTypeId, ctor_id,
    ctor_index, rel_id, relation,
};
use super::relied::{Lost, Object, lacking, lost, objects};
use super::steps::Stepped;
use super::{Catalog, Checked, Error, ctor_count};

/// A live reader of the database: a bundle with its feeds and registered change consumers, at
/// the version it is pinned to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reader {
    pub bundle: String,
    pub version: u64,
    /// The bundle's header declares `hide new constructors`.
    pub hides_new: bool,
    /// What its queries and feeds read, by the catalog ids of `version`.
    pub reads: Vec<Read>,
    /// The constructor relations its queries and transactions can write into, each a relation
    /// and a constructor of it.
    pub writes: Vec<(CatRelId, CatCtorId)>,
    /// Each relation its queries and transactions read, follow a reference to, write or delete from.
    pub uses: BTreeSet<CatRelId>,
}

/// One thing a reader reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Read {
    /// A query ranges over the whole relation variable, or a feed names it whole. A feed or a
    /// query that reads its rows whole also reads each of their fields.
    Relation(CatRelId),
    /// A query follows a reference to the relation: a key that `field` holds, or one no field holds,
    /// as a parameter is. `set` is `None` for a type `Key relation`, else a named set within the
    /// type.
    Reference {
        relation: CatRelId,
        set: Option<CatSetId>,
        /// With the relation whose rows the field is read of where its type is a parameter's.
        field: Option<(CatFieldId, Option<CatRelId>)>,
    },
    /// A query reads the field of the rows of the relation.
    Field(CatRelId, CatFieldId),
}

/// A [`Read::Reference`]: its relation, its set and its field.
type Reference = (
    CatRelId,
    Option<CatSetId>,
    Option<(CatFieldId, Option<CatRelId>)>,
);

/// A reader pinned in the schema of its version.
#[derive(Clone, Debug)]
pub(crate) struct Pinned {
    pub(super) version: u64,
    hides_new: bool,
    whole: BTreeSet<CatRelId>,
    references: Vec<Reference>,
    fields: BTreeSet<(CatRelId, CatFieldId)>,
    writes: BTreeSet<(CatRelId, CatCtorId)>,
    /// The relations it reads or writes at all.
    pub(super) uses: BTreeSet<CatRelId>,
    /// What `version` enforces.
    pub(super) objects: Vec<Object>,
    /// The source and the program of `version`.
    pub(super) source: Source,
    pub(super) compiled: Compiled,
}

/// The identity of an object a version enforces.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Constraint(CatConstraintId),
    Check(CatConstraintId),
    Unique(CatIndexId),
    /// The domain of a newtype.
    Domain(CatTypeId),
    /// The key of `relation`, over `fields`.
    Key {
        relation: CatRelId,
        fields: Vec<CatFieldId>,
    },
}

/// Why a bundle does not fit a later version than its pin.
#[derive(Debug)]
pub(crate) enum Unfit {
    Gained(Gained),
    Lost(Lost),
}

impl Unfit {
    /// Returns the name of the constructor gained, as `relation.Ctor` or `Type.Ctor`, or of the
    /// object lost, a constraint, check or domain after its kind.
    pub(crate) fn named(&self) -> String {
        match self {
            Unfit::Gained(g) => g.shown.clone(),
            Unfit::Lost(l) => l.object.shown(),
        }
    }
}

/// A constructor the pin lacks whose rows or values a bundle may meet.
#[derive(Debug)]
pub(crate) struct Gained {
    /// The relation variable, `None` for a constructor of a type held as a value.
    relation: Option<CatRelId>,
    ctor: CatCtorId,
    pub(crate) shown: String,
    /// How the bundle meets it.
    pub(crate) reads: String,
}

/// Returns why `pin` does not fit `now`, the program of `source`, a later version of the log that
/// holds its own: each constructor it may meet there and lacks, then each object it relies on that
/// is lost there.
pub(crate) fn unfit(
    pin: &Pinned,
    source: &Source,
    now: &Compiled<impl AsSchema>,
) -> Result<Vec<Unfit>, Error> {
    let gained = pin.gained(now.schema()).into_iter().map(Unfit::Gained);
    let lost = lost(source, now, pin)?.into_iter().map(Unfit::Lost);
    Ok(gained.chain(lost).collect())
}

impl Pinned {
    /// Returns each constructor of `now` that this version lacks, that may have rows or values
    /// there and that the bundle may meet.
    fn gained(&self, now: &Schema) -> Vec<Gained> {
        let lacks = |id| self.compiled.schema().ids().ctor_of(id).is_none();
        let mut out = Vec::new();
        for (r, rid) in now.ids().relation_ids().filter(|_| !self.hides_new) {
            for c in 0..ctor_count(now, r) {
                let ctor = ctor_id(now, r, c);
                if now.stage(r, c) == Stage::Declared || !lacks(ctor) {
                    continue;
                }
                let shown = shown(now, r, c);
                if let Some(reads) = self.meets(now, r, c, &shown) {
                    out.push(Gained {
                        relation: Some(rid),
                        ctor,
                        shown,
                        reads,
                    });
                }
            }
        }
        let held = self.held(now);
        for (c, ctor) in now.ids().ctor_ids() {
            if let Some(field) = held.get(&c.def())
                && now.value_stage(c.def(), c.index()) != Stage::Declared
                && lacks(ctor)
            {
                let t = now.ty(c.def());
                let shown = format!("{}.{}", t.name, t.ctors()[c.index() as usize].name);
                out.push(Gained {
                    relation: None,
                    ctor,
                    reads: format!("reads {field}, whose type reaches {shown}"),
                    shown,
                });
            }
        }
        out
    }

    /// Returns how the bundle may meet a row of constructor `c` of relation `r` of `now`, which is
    /// `shown`.
    fn meets(&self, now: &Schema, r: RelId, c: u32, shown: &str) -> Option<String> {
        let rid = rel_id(now, r);
        if self.whole.contains(&rid) {
            return Some(format!("reads {} whole", now.relation(r).name));
        }
        let admits = |t: &Ty| {
            matches!(t, Ty::Key { rel, ctors } if *rel == RelRef::Declared(r)
                && ctors.committed().is_none_or(|cs| cs.contains(&c)))
        };
        let follows = self.references.iter().any(|&(to, set, field)| {
            to == rid
                && match field.and_then(|(f, of)| field_type(now, of, f)) {
                    Some(ty) => ty.mentions(&admits),
                    None => set.is_none_or(|s| in_set(now, r, s, c)),
                }
        });
        follows.then(|| format!("follows a reference that admits {shown}"))
    }

    /// Returns each type of `now` that the type of a field the bundle reads reaches both at its
    /// version and in `now`, with the first such field.
    fn held(&self, now: &Schema) -> BTreeMap<TypeId, String> {
        let was = self.compiled.schema();
        let reached = |schema: &Schema, (r, f): (CatRelId, CatFieldId)| {
            let mut defs = BTreeSet::new();
            if let Some(ty) = field_type(schema, Some(r), f) {
                schema.reached(&ty, &mut defs, &mut BTreeSet::new());
            }
            defs
        };
        let mut out = BTreeMap::new();
        for &read in &self.fields {
            let before = reached(was, read);
            for def in reached(now, read) {
                let id = now.ids().type_id(def);
                if id
                    .and_then(|id| was.ids().type_of(id))
                    .is_some_and(|t| before.contains(&t))
                {
                    out.entry(def)
                        .or_insert_with(|| field_name(now, read.0, read.1));
                }
            }
        }
        out
    }
}

/// Returns the type of field `f` in `schema`, as the rows of relation `of` hold it when given,
/// `None` when `schema` lacks the field.
fn field_type(schema: &Schema, of: Option<CatRelId>, f: CatFieldId) -> Option<Ty> {
    let f = schema.ids().field_of(f)?;
    let of = of.and_then(|of| relation(schema, of));
    let args = of.map_or(&[][..], |of| schema.relation(of).elem_args());
    Some(schema.ty(f.def()).field_def(f).ty.subst(args))
}

/// Returns the name of field `f` of relation `r`, after its constructor's where the type has
/// another.
fn field_name(schema: &Schema, r: CatRelId, f: CatFieldId) -> String {
    let rel = relation(schema, r).map(|r| schema.relation(r).name.clone());
    let field = schema.ids().field_of(f).map(|f| {
        let t = schema.ty(f.def());
        let name = &t.field_def(f).name;
        match f.part() {
            FieldPart::Ctor(c) if t.ctors().len() > 1 => {
                format!("{}.{name}", t.ctors()[c as usize].name)
            }
            FieldPart::Header | FieldPart::Ctor(_) => name.clone(),
        }
    });
    rel.into_iter().chain(field).collect::<Vec<_>>().join(".")
}

/// Returns the name of constructor `c` of relation `r`, after the relation's.
fn shown(schema: &Schema, r: RelId, c: u32) -> String {
    let rel = schema.relation(r);
    let ctor = &schema.ty(rel.elem_def).ctors()[c as usize].name;
    format!("{}.{ctor}", rel.name)
}

impl Catalog {
    /// Record `reader`, `compiled` the program of its version, as live.
    ///
    /// Fail with [`Error::Refused`] when a reader of the same bundle is live, when its version
    /// is not one of the log's, or when an id it reads or writes names nothing at its version.
    pub(crate) fn register(&mut self, reader: Reader, compiled: Compiled) -> Result<(), Error> {
        if self.readers.contains_key(&reader.bundle) {
            let why = format!("bundle {} is already live", reader.bundle);
            return Err(Error::Refused(vec![why]));
        }
        let pinned = pinned(&self.source, compiled, &reader)?;
        self.readers.insert(reader.bundle, pinned);
        Ok(())
    }

    /// Take the reader of `bundle` out of the live ones.
    #[cfg(test)]
    pub(crate) fn release(&mut self, bundle: &str) {
        let held = self.readers.remove(bundle);
        assert!(held.is_some(), "bundle {bundle} is live");
    }

    /// Refuse the migration of `text`, whose result is `next` and whose operators take `stepped`,
    /// where a live reader does not fit `next` or can write into a constructor relation a step stops
    /// writes into, naming each such reader.
    ///
    /// Fail with [`Error::RefusedBy`], naming the first operator a reader is refused for.
    pub(super) fn readable(
        &self,
        text: &str,
        next: &Checked,
        stepped: &Stepped,
    ) -> Result<(), Error> {
        let mut gained = Vec::new();
        let mut missed = Vec::new();
        for (bundle, p) in &self.readers {
            for why in unfit(p, &next.source, &next.compiled)? {
                match why {
                    Unfit::Gained(g) => gained.push((bundle, p, g)),
                    Unfit::Lost(l) => missed.push((bundle, p, l)),
                }
            }
        }
        gained.sort_by_key(|(_, _, g)| (g.relation.is_none(), g.relation, g.ctor));
        let gives = |op: &Operator| !matches!(op.kind, OperatorKind::Ctor(CtorOperator::Enable(_)));
        let mut refused: Vec<(usize, String)> = Vec::new();
        for (bundle, p, g) in gained {
            let meets = |s: &Schema| {
                let mut now = p.gained(s).into_iter();
                now.any(|o| (o.relation, o.ctor) == (g.relation, g.ctor))
            };
            let at = stepped.turning(self.schema(), meets);
            let why = match stepped.ops().nth(at).map(|(op, _)| op) {
                Some(op) if gives(op) && self.schema().ids().ctor_of(g.ctor).is_none() => {
                    let reads = format!("{}, and {} is new to it", g.reads, g.shown);
                    blocked(&operator_text(text, op), bundle, p, &reads)
                }
                _ => blocked(&format!("enable {}", g.shown), bundle, p, &g.reads),
            };
            refused.push((at, why));
        }
        refused.extend(self.stopping(next.schema(), stepped));
        if !missed.is_empty() {
            let shown = objects(&self.source, self.schema())?;
            let taken = next.source.log().last().map(|m| {
                m.taken(
                    &missed
                        .iter()
                        .filter(|(_, _, l)| l.changed)
                        .filter_map(|(_, _, l)| l.object.promise())
                        .collect(),
                )
            });
            let taken = taken
                .transpose()
                .map_err(super::unresolved)?
                .unwrap_or_default();
            for (bundle, p, l) in missed {
                let at = if l.changed {
                    l.object
                        .promise()
                        .and_then(|x| taken.get(&x))
                        .copied()
                        .unwrap_or(0)
                } else {
                    stepped.turning(self.schema(), |s| {
                        !lacking(std::slice::from_ref(&l.object), s).is_empty()
                    })
                };
                let op = stepped.ops().nth(at);
                let op = op.map_or_else(String::new, |(op, _)| operator_text(text, op));
                let current = shown.iter().find(|o| o.kind == l.object.kind);
                refused.push((
                    at,
                    self.losing(&op, bundle, p, &l, current.unwrap_or(&l.object)),
                ));
            }
        }
        let Some(first) = refused.iter().map(|(op, _)| *op).min() else {
            return Ok(());
        };
        let op = stepped.ops().nth(first);
        Err(Error::RefusedBy {
            operator: op.map_or_else(String::new, |(op, _)| operator_text(text, op)),
            why: refused.into_iter().map(|(_, why)| why).collect(),
        })
    }

    /// Returns why the live readers refuse each deprecate and disable of a constructor relation
    /// among `stepped`, the steps of a migration whose result is `next`, with the position of its
    /// operator: each bundle that can write into it.
    fn stopping(&self, next: &Schema, stepped: &Stepped) -> Vec<(usize, String)> {
        let mut stopped = BTreeMap::new();
        let mut before: &Schema = self.schema();
        for (at, (_, steps)) in stepped.ops().enumerate() {
            for (_, after) in steps {
                let stage =
                    |s: &Schema, (rid, cid)| ctor_of(s, rid, cid).map(|(r, c)| s.stage(r, c));
                for &id in self.readers.values().flat_map(|p| &p.writes) {
                    let verb = match (stage(before, id), stage(after, id)) {
                        (Some(Stage::Enabled), Some(Stage::Deprecated)) => "deprecate",
                        (Some(Stage::Enabled), Some(Stage::Declared)) => "disable",
                        _ => continue,
                    };
                    stopped.entry((id, verb)).or_insert(at);
                }
                before = after;
            }
        }
        let mut out = Vec::new();
        for (((rid, cid), verb), at) in stopped {
            let Some((r, c)) = ctor_of(next, rid, cid) else {
                continue;
            };
            let shown = shown(next, r, c);
            let writers = self
                .readers
                .iter()
                .filter(|(_, p)| p.writes.contains(&(rid, cid)));
            out.extend(writers.map(|(bundle, p)| {
                let why = format!(
                    "`{verb} {shown}` is refused: bundle {bundle}, pinned at version {}, can write into {shown}",
                    p.version
                );
                (at, why)
            }));
        }
        out
    }

    /// Returns the refusal of `op`, which loses `l` under `bundle`, pinned as `p`; `current` is the
    /// object before the migration.
    fn losing(&self, op: &str, bundle: &str, p: &Pinned, l: &Lost, current: &Object) -> String {
        let way = match (&current.kind, current.promised(self.schema())) {
            (Kind::Key { .. }, _) => {
                "keep the key as a unique of its fields over every constructor"
            }
            (_, true) => "deprecate it first and ship one that pins a version after that",
            (_, false) => "ship one that pins a version since its deprecation",
        };
        let how = if l.changed { "changed" } else { "dropped" };
        let reads = format!(
            "reads or writes {}, which the {how} {} ranges over",
            l.over.join(", "),
            current.shown()
        );
        let why = blocked(op, bundle, p, &reads);
        format!(
            "{why}: retire it, or, when the program ships it, ship a later release of it that pins the version this migration makes, or {way}"
        )
    }
}

/// Returns the refusal of `op` for `bundle`, pinned as `p`, which `reads` as stated.
fn blocked(op: &str, bundle: &str, p: &Pinned, reads: &str) -> String {
    format!(
        "`{op}` is refused: bundle {bundle}, pinned at version {}, {reads}; a bundle stops \
         blocking only when it is released",
        p.version
    )
}

/// Returns the schema of the version `v` of `source`'s log.
pub(super) fn schema_at(source: &Source, v: u64) -> Option<Schema> {
    source_at(source, v)?.schema().ok()
}

/// Returns the source of the version `v` of `source`'s log.
pub(crate) fn source_at(source: &Source, v: u64) -> Option<Source> {
    source.at_version(v)
}

/// Returns `reader` pinned at its version in `source`'s log, which `compiled` is the program of.
///
/// Fail with [`Error::Refused`] when the log does not hold that version, or an id the reader reads or
/// writes names no object of it.
pub(crate) fn pinned(
    source: &Source,
    compiled: Compiled,
    reader: &Reader,
) -> Result<Pinned, Error> {
    let Some(at) = source_at(source, reader.version) else {
        return Err(Error::Refused(vec![format!(
            "bundle {} is pinned at version {}, which the log does not hold",
            reader.bundle, reader.version
        )]));
    };
    let schema = compiled.schema();
    let mut promised = objects(&at, schema)?;
    promised.retain(|o| o.promised(schema));
    let mut p = Pinned {
        version: reader.version,
        hides_new: reader.hides_new,
        whole: BTreeSet::new(),
        references: Vec::new(),
        fields: BTreeSet::new(),
        writes: BTreeSet::new(),
        uses: reader.uses.clone(),
        objects: promised,
        source: at,
        compiled: compiled.clone(),
    };
    let lacks = |verb: &str, named: &dyn Fn(&Schema) -> Option<String>| {
        Error::Refused(vec![missing(source, reader, verb, named)])
    };
    let held =
        |r: CatRelId| relation(schema, r).ok_or_else(|| lacks("reads", &|s| relation_name(s, r)));
    let known = |f: CatFieldId| match schema.ids().field_of(f) {
        Some(_) => Ok(()),
        None => Err(lacks("reads", &|v| {
            let f = v.ids().field_of(f)?;
            let t = v.ty(f.def());
            Some(format!("field `{}` of `{}`", t.field_def(f).name, t.name))
        })),
    };
    for read in &reader.reads {
        match *read {
            Read::Relation(r) => {
                held(r)?;
                p.whole.insert(r);
            }
            Read::Reference {
                relation,
                set,
                field,
            } => {
                let r = held(relation)?;
                field.map_or(Ok(()), |(f, _)| known(f))?;
                if let Some(s) = set
                    && schema.ids().set_of(s).is_none_or(|(of, _)| of != r)
                {
                    return Err(lacks("reads", &|v| {
                        let (r, name) = v.ids().set_of(s)?;
                        (super::ids::relation(v, relation) == Some(r))
                            .then(|| format!("set `{name}` of relation `{}`", v.relation(r).name))
                    }));
                }
                p.references.push((relation, set, field));
            }
            Read::Field(r, f) => {
                known(f)?;
                p.fields.insert((r, f));
            }
        }
    }
    for &(r, c) in &reader.writes {
        if ctor_of(schema, r, c).is_none() {
            return Err(lacks("writes", &|v| {
                let (rel, k) = ctor_of(v, r, c)?;
                let rel = v.relation(rel);
                let ctor = &v.ty(rel.elem_def).ctors()[k as usize].name;
                Some(format!("constructor relation `{}.{ctor}`", rel.name))
            }));
        }
        p.writes.insert((r, c));
    }
    Ok(p)
}

/// Returns the refusal of `reader`, which `verb` an object its version lacks, the object named
/// by `named` in the newest version of `source`'s log that holds it.
fn missing(
    source: &Source,
    reader: &Reader,
    verb: &str,
    named: &dyn Fn(&Schema) -> Option<String>,
) -> String {
    let object = (1..=source.version())
        .rev()
        .filter_map(|v| schema_at(source, v))
        .find_map(|s| named(&s))
        .unwrap_or_else(|| "an object no version of the log holds".to_owned());
    format!(
        "bundle {}, pinned at version {}, {verb} {object}, which does not exist at its version",
        reader.bundle, reader.version
    )
}

/// Returns the relation of `schema` whose catalog id is `r`, as a refusal names it.
fn relation_name(schema: &Schema, r: CatRelId) -> Option<String> {
    relation(schema, r).map(|r| format!("relation `{}`", schema.relation(r).name))
}

#[cfg(test)]
impl Read {
    /// Returns the read of the whole relation `module::name` of `schema`.
    pub(crate) fn whole(schema: &Schema, qualified: &str) -> Read {
        Read::Relation(rel_id(schema, relation_named(schema, qualified)))
    }

    /// Returns the read of a reference to relation `module::name` of `schema`, of its named set
    /// `set` when there is one.
    pub(crate) fn follows(schema: &Schema, qualified: &str, set: Option<&str>) -> Read {
        let r = relation_named(schema, qualified);
        let set = set.map(|s| {
            (schema.ids().set_id(r, s)).unwrap_or_else(|| panic!("{qualified} has a set {s}"))
        });
        Read::Reference {
            relation: rel_id(schema, r),
            set,
            field: None,
        }
    }

    /// Returns the reads of each field `name` of a constructor of relation `module::name` of
    /// `schema`.
    pub(crate) fn fields(schema: &Schema, qualified: &str, name: &str) -> Vec<Read> {
        let r = relation_named(schema, qualified);
        let td = schema.ty(schema.relation(r).elem_def);
        let out: Vec<Read> = (schema.ids().type_field_ids(td.id()))
            .filter(|(f, _)| td.field_def(*f).name == name)
            .map(|(_, id)| Read::Field(rel_id(schema, r), id))
            .collect();
        assert!(!out.is_empty(), "{qualified} has a field {name}");
        out
    }
}

/// Returns the relation `module::name` of `schema`.
#[cfg(test)]
fn relation_named(schema: &Schema, qualified: &str) -> RelId {
    let found = qualified.split_once("::").and_then(|(m, n)| {
        let m = schema.module_named(m)?;
        match schema.module(m).values.get(n) {
            Some(adtb_lang::schema::ValueDef::Relation(r)) => Some(*r),
            _ => None,
        }
    });
    found.unwrap_or_else(|| panic!("the schema declares relation {qualified}"))
}

/// Returns whether named set `set` of relation `r` holds constructor `c`.
fn in_set(schema: &Schema, r: RelId, set: CatSetId, c: u32) -> bool {
    schema
        .relation(r)
        .sets
        .iter()
        .any(|s| schema.ids().set_id(r, &s.name) == Some(set) && s.ctors.contains(&c))
}

/// Returns the relation and constructor index of constructor relation `(rid, cid)` of `schema`.
fn ctor_of(schema: &Schema, rid: CatRelId, cid: CatCtorId) -> Option<(RelId, u32)> {
    let r = relation(schema, rid)?;
    Some((r, ctor_index(schema, r, cid)?))
}

/// Returns the catalog id of each declared unique of `schema`.
pub(super) fn unique_ids(schema: &Schema) -> BTreeSet<CatIndexId> {
    schema
        .ids()
        .index_ids()
        .filter(|&((r, i), _)| schema.relation(r).indexes[i].unique != Uniqueness::Plain)
        .map(|(_, id)| id)
        .collect()
}
