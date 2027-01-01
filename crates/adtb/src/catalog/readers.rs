use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::check::{AsSchema, Compiled};
use adtb_lang::evolve::Source;
use adtb_lang::meaning::Promise;
use adtb_lang::norm::Root;
use adtb_lang::schema::{Schema, Stage, Uniqueness};
use adtb_lang::translate::operator_text;
use adtb_lang::types::{RelId, RelRef, Ty, TypeId};

use super::ids::{
    CatConstraintId, CatCtorId, CatFieldId, CatIndexId, CatRelId, CatSetId, CatTypeId, ctor_id,
    ctor_index, rel_id, relation, type_ctor_id,
};
use super::relied::{Object, changing, lacking, lost, objects};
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
    /// A query reads the field of the rows of its constructor.
    Field(CatFieldId),
}

/// A [`Read::Reference`]: its relation, its set and its field.
type Reference = (
    CatRelId,
    Option<CatSetId>,
    Option<(CatFieldId, Option<CatRelId>)>,
);

/// A reader pinned in the schema of its version.
#[derive(Clone, Debug)]
pub(super) struct Pinned {
    pub(super) version: u64,
    hides_new: bool,
    whole: BTreeSet<CatRelId>,
    references: Vec<Reference>,
    fields: BTreeSet<CatFieldId>,
    writes: BTreeSet<(CatRelId, CatCtorId)>,
    /// The constructors that exist at `version`.
    ctors: BTreeSet<CatCtorId>,
    /// The relations it reads or writes at all.
    pub(super) uses: BTreeSet<CatRelId>,
    /// What `version` enforces.
    pub(super) objects: Vec<Object>,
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

impl Pinned {
    /// Returns how this reader reads constructor `c` of relation `r` of `schema` such that
    /// enabling it is refused, `None` when enabling it is not.
    fn blocks(&self, schema: &Schema, r: RelId, c: u32) -> Option<String> {
        let rid = rel_id(schema, r);
        if self.hides_new || self.ctors.contains(&ctor_id(schema, r, c)) {
            return None;
        }
        let rel = schema.relation(r);
        if self.whole.contains(&rid) {
            return Some(format!("reads {} whole", rel.name));
        }
        let admits = |t: &Ty| {
            matches!(t, Ty::Key { rel, ctors } if *rel == RelRef::Declared(r)
                && ctors.committed().is_none_or(|cs| cs.contains(&c)))
        };
        let follows = self.references.iter().any(|&(to, set, field)| {
            to == rid
                && match field.and_then(|(f, of)| Some((schema.ids().field_of(f)?, of))) {
                    Some((f, of)) => {
                        let of = of.and_then(|of| relation(schema, of));
                        let args = of.map_or(&[][..], |of| schema.relation(of).elem_args());
                        let ty = schema.ty(f.def()).field_def(f).ty.subst(args);
                        ty.mentions(&admits)
                    }
                    None => set.is_none_or(|s| in_set(schema, r, s, c)),
                }
        });
        follows.then(|| {
            let ctor = &schema.ty(rel.elem_def).ctors()[c as usize].name;
            format!("follows a reference that admits {}.{ctor}", rel.name)
        })
    }

    /// Returns how this reader reads constructor `c` of type `def` of `schema` such that
    /// enabling it is refused, `None` when enabling it is not.
    fn blocks_value(&self, schema: &Schema, def: TypeId, c: u32) -> Option<String> {
        if self.ctors.contains(&type_ctor_id(schema, def, c)) {
            return None;
        }
        read_fields(schema, self)
            .any(|t| schema.reaches(t, def))
            .then(|| format!("reads a field whose type reaches {}", schema.ty(def).name))
    }
}

/// A constructor relation a step stops writes into, and the verb that does so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StoppedBy {
    rel: CatRelId,
    ctor: CatCtorId,
    verb: &'static str,
}

/// What the steps of a migration do to write states, by catalog id, each with the position of the
/// first operator whose step does it.
#[derive(Debug, Default)]
struct Changes {
    /// The constructor relations a step makes writable.
    enabled: BTreeMap<(CatRelId, CatCtorId), usize>,
    /// The value-level constructors a step makes writable.
    value_enabled: BTreeMap<CatCtorId, usize>,
    /// The constructor relations a step stops writes into, with the verb that does so.
    stopped: BTreeMap<StoppedBy, usize>,
}

impl Changes {
    /// Record what the step from `a` to `b` of operator `op` changes.
    fn add(&mut self, op: usize, a: &Schema, b: &Schema) {
        let ids = b.ids().declared();
        for (r, rid) in ids.relation_ids() {
            let Some(was) = relation(a, rid) else {
                continue;
            };
            for c in 0..ctor_count(b, r) {
                let cid = ctor_id(b, r, c);
                let Some(k) = ctor_index(a, was, cid) else {
                    continue;
                };
                match (a.stage(was, k), b.stage(r, c)) {
                    (Stage::Enabled, Stage::Deprecated) => {
                        self.stopped
                            .entry(StoppedBy {
                                rel: rid,
                                ctor: cid,
                                verb: "deprecate",
                            })
                            .or_insert(op);
                    }
                    (Stage::Enabled, Stage::Declared) => {
                        self.stopped
                            .entry(StoppedBy {
                                rel: rid,
                                ctor: cid,
                                verb: "disable",
                            })
                            .or_insert(op);
                    }
                    (Stage::Declared | Stage::Deprecated, Stage::Enabled) => {
                        self.enabled.entry((rid, cid)).or_insert(op);
                    }
                    _ => {}
                }
            }
        }
        for (bc, id) in ids.ctor_ids() {
            if let Some(ac) = a.ids().ctor_of(id)
                && a.value_stage(ac.def(), ac.index()) != Stage::Enabled
                && b.value_stage(bc.def(), bc.index()) == Stage::Enabled
            {
                self.value_enabled.entry(id).or_insert(op);
            }
        }
    }
}

/// Returns what `stepped`, the steps of a migration's operators applied to `source`, whose
/// schema is `schema`, do to write states.
fn changes(schema: &Schema, stepped: &Stepped) -> Changes {
    let mut before = schema;
    let mut changes = Changes::default();
    for (i, (_, steps)) in stepped.ops().enumerate() {
        for (_, schema) in steps {
            changes.add(i, before, schema);
            before = schema;
        }
    }
    changes
}

impl Catalog {
    /// Record `reader` as live.
    ///
    /// Fail with [`Error::Refused`] when a reader of the same bundle is live, when its version
    /// is not one of the log's, or when an id it reads or writes names nothing at its version.
    pub(crate) fn register(&mut self, reader: Reader) -> Result<(), Error> {
        if self.readers.contains_key(&reader.bundle) {
            let why = format!("bundle {} is already live", reader.bundle);
            return Err(Error::Refused(vec![why]));
        }
        let pinned = pinned(&self.source, &reader)?;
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
    /// where a live reader does, naming each such reader. `changed` holds the roots
    /// [`adtb_lang::depends::changed`] finds changed.
    ///
    /// Fail with [`Error::RefusedBy`], naming the first operator whose step one refuses.
    pub(super) fn readable(
        &self,
        text: &str,
        next: &Checked,
        stepped: &Stepped,
        changed: &BTreeSet<Root>,
    ) -> Result<(), Error> {
        if self.readers.is_empty() {
            return Ok(());
        }
        let changes = changes(self.schema(), stepped);
        let operators: Vec<String> = stepped
            .ops()
            .map(|(op, _)| operator_text(text, op))
            .collect();
        let refused_by = |at: usize, why: Vec<String>| Error::RefusedBy {
            operator: operators.get(at).cloned().unwrap_or_default(),
            why,
        };
        let now = &next.schema();
        let mut refused: Vec<(usize, String)> = Vec::new();
        let at = |op: usize| move |why: String| (op, why);
        for (&(rid, cid), &op) in &changes.enabled {
            if let Some((r, c)) = ctor_of(now, rid, cid) {
                refused.extend(self.enabling(now, r, c).into_iter().map(at(op)));
            }
        }
        for (&cid, &op) in &changes.value_enabled {
            if let Some((def, c)) = value_ctor(now, cid) {
                refused.extend(self.enabling_value(now, def, c).into_iter().map(at(op)));
            }
        }
        for (
            &StoppedBy {
                rel: rid,
                ctor: cid,
                verb,
            },
            &op,
        ) in &changes.stopped
        {
            if let Some((r, c)) = ctor_of(now, rid, cid) {
                refused.extend(self.writing(now, r, c, verb).into_iter().map(at(op)));
            }
        }
        refused.extend(self.losing(next, text, stepped, changed)?);
        if let Some(first) = refused.iter().map(|(op, _)| *op).min() {
            return Err(refused_by(
                first,
                refused.into_iter().map(|(_, why)| why).collect(),
            ));
        }
        Ok(())
    }

    /// Returns why the live readers refuse enabling constructor `c` of relation `r` in a
    /// migration whose result is `next`.
    fn enabling(&self, next: &Schema, r: RelId, c: u32) -> Vec<String> {
        let rel = next.relation(r);
        let shown = format!(
            "{}.{}",
            rel.name,
            next.ty(rel.elem_def).ctors()[c as usize].name
        );
        self.readers
            .iter()
            .filter_map(|(bundle, p)| {
                let reads = p.blocks(next, r, c)?;
                Some(blocked(&format!("enable {shown}"), bundle, p, &reads))
            })
            .collect()
    }

    /// Returns why the live readers refuse enabling constructor `c` of type `def` in a migration
    /// whose result is `next`.
    fn enabling_value(&self, next: &Schema, def: TypeId, c: u32) -> Vec<String> {
        let shown = format!(
            "{}.{}",
            next.ty(def).name,
            next.ty(def).ctors()[c as usize].name
        );
        self.readers
            .iter()
            .filter_map(|(bundle, p)| {
                let reads = p.blocks_value(next, def, c)?;
                Some(blocked(&format!("enable {shown}"), bundle, p, &reads))
            })
            .collect()
    }

    /// Returns why the live readers refuse `verb`, a deprecate or disable of constructor `c` of
    /// relation `r` in a migration whose result is `next`: each bundle that can write into the
    /// constructor relation.
    fn writing(&self, next: &Schema, r: RelId, c: u32, verb: &str) -> Vec<String> {
        let rel = next.relation(r);
        let id = (rel_id(next, r), ctor_id(next, r, c));
        let shown = format!(
            "{}.{}",
            rel.name,
            next.ty(rel.elem_def).ctors()[c as usize].name
        );
        self.readers
            .iter()
            .filter(|(_, p)| p.writes.contains(&id))
            .map(|(bundle, p)| {
                format!(
                    "`{verb} {shown}` is refused: bundle {bundle}, pinned at version {}, can write into {shown}",
                    p.version
                )
            })
            .collect()
    }

    /// Returns why the live readers refuse the migration of `text`, whose result is `next` and whose
    /// operators take `stepped`: each bundle that uses a relation of a constraint, check, unique or
    /// key of its version that the migration drops or takes to another meaning, with the position of
    /// the operator that does.
    fn losing(
        &self,
        next: &Checked,
        text: &str,
        stepped: &Stepped,
        changed: &BTreeSet<Root>,
    ) -> Result<Vec<(usize, String)>, Error> {
        let of = self.reaching(next.schema(), changed);
        let changing = changing(&self.compiled, &next.source, &next.compiled, of)?;
        let mut out = Vec::new();
        for (bundle, p) in &self.readers {
            for l in lost(&next.source, &next.compiled, p, Some(&changing))? {
                let taken = l.object.promise().filter(|_| l.changed);
                let at = match taken.and_then(|x| changing.get(&x)) {
                    Some(&op) => op,
                    None => losing_op(self.schema(), stepped, &l.object),
                };
                let ops = stepped.ops().nth(at);
                let op = ops.map_or_else(String::new, |(op, _)| operator_text(text, op));
                let current = objects(&self.source, self.schema())?;
                let current = current.iter().find(|o| o.kind == l.object.kind);
                let current = current.unwrap_or(&l.object);
                let shown = current.shown();
                let way = match (&current.kind, current.promised(self.schema())) {
                    (Kind::Key { .. }, _) => {
                        "keep the key as a unique of its fields over every constructor"
                    }
                    (_, true) => "deprecate it first and ship one that pins a version after that",
                    (_, false) => "ship one that pins a version since its deprecation",
                };
                let how = if l.changed { "changed" } else { "dropped" };
                let reads = format!(
                    "reads or writes {}, which the {how} {shown} ranges over",
                    l.over.join(", ")
                );
                let why = blocked(&op, bundle, p, &reads);
                out.push((
                    at,
                    format!("{why}: retire it, or, when the program ships it, ship a later release of it that pins the version this migration makes, or {way}"),
                ));
            }
        }
        Ok(out)
    }

    /// Returns what the live readers' versions promise that may mean otherwise in `next`: each unique,
    /// and each constraint, check and domain whose body is among `changed`, or every one when the key
    /// of a relation is another.
    fn reaching(&self, next: &Schema, changed: &BTreeSet<Root>) -> BTreeSet<Promise> {
        let ids = next.ids();
        let named = |r: &Root| match *r {
            Root::Constraint(c) => ids.constraint_id(c).map(Promise::Denial),
            Root::Check(c) => ids.check_id(c).map(Promise::Denial),
            Root::Domain(t) => ids.type_id(t).map(Promise::Domain),
            _ => None,
        };
        let touched: BTreeSet<Promise> = changed.iter().filter_map(named).collect();
        let rekeyed = ids.relation_ids().any(|(r, id)| {
            relation(self.schema(), id)
                .is_some_and(|was| self.schema().relation(was).key != next.relation(r).key)
        });
        let held = self.readers.values().flat_map(|p| &p.objects);
        held.filter_map(Object::promise)
            .filter(|p| rekeyed || matches!(p, Promise::Unique(_)) || touched.contains(p))
            .collect()
    }
}

/// Returns the position of the operator of `stepped`, applied to `before`, whose step last takes `o`
/// from the schema.
fn losing_op(before: &Schema, stepped: &Stepped, o: &Object) -> usize {
    let of = std::slice::from_ref(o);
    let (mut held, mut at) = (lacking(of, before).is_empty(), 0);
    for (i, (_, steps)) in stepped.ops().enumerate() {
        for (_, schema) in steps {
            let holds = lacking(of, schema).is_empty();
            if held && !holds {
                at = i;
            }
            held = holds;
        }
    }
    at
}

/// Returns the refusal of `op` for `bundle`, pinned as `p`, which `reads` as stated.
fn blocked(op: &str, bundle: &str, p: &Pinned, reads: &str) -> String {
    format!(
        "`{op}` is refused: bundle {bundle}, pinned at version {}, {reads}; a bundle stops \
         blocking only when it is released",
        p.version
    )
}

/// Why a reader's version is too old to register now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stale {
    /// A constructor it would read, enabled since its version, as `relation.Ctor` or `Type.Ctor`.
    Enabled(String),
    /// A constraint, check, unique, key or domain of its version dropped since or of another meaning
    /// now, a constraint, check or domain after its kind.
    Dropped(String),
}

/// Returns the constructor `reader` would read that `now`, the current schema of `source`'s log,
/// enables and its version lacks, under the rules by which a live reader blocks its enable.
///
/// Fail with [`Error::Refused`] when the reader's version is not one of the log's or an id it
/// reads or writes names nothing at its version.
pub(crate) fn enabled_since(
    source: &Source,
    now: &Schema,
    reader: &Reader,
) -> Result<Option<String>, Error> {
    Ok(enabled(now, &pinned(source, reader)?))
}

fn enabled(now: &Schema, p: &Pinned) -> Option<String> {
    for (r, _) in now.ids().relation_ids() {
        let rel = now.relation(r);
        for (c, ctor) in now.ty(rel.elem_def).ctors().iter().enumerate() {
            let c = u32::try_from(c).expect("a sum has fewer than 2^32 constructors");
            if now.stage(r, c) != Stage::Declared && p.blocks(now, r, c).is_some() {
                return Some(format!("{}.{}", rel.name, ctor.name));
            }
        }
    }
    for (c, _) in now.ids().ctor_ids() {
        let (def, k) = (c.def(), c.index());
        if now.value_stage(def, k) != Stage::Declared && p.blocks_value(now, def, k).is_some() {
            let t = now.ty(def);
            return Some(format!("{}.{}", t.name, t.ctors()[k as usize].name));
        }
    }
    None
}

/// Returns why the version of `reader` is too old: the constructor [`enabled_since`] returns, else a
/// constraint, check, unique, key or domain of it over a relation it uses that `now`, the program
/// of the current version, lacks or has in another meaning, failing as that does.
pub(crate) fn stale(
    source: &Source,
    now: &Compiled<impl AsSchema>,
    reader: &Reader,
) -> Result<Option<Stale>, Error> {
    let p = pinned(source, reader)?;
    if let Some(ctor) = enabled(now.schema(), &p) {
        return Ok(Some(Stale::Enabled(ctor)));
    }
    let lost = lost(source, now, &p, None)?.into_iter().next();
    Ok(lost.map(|l| Stale::Dropped(l.object.shown())))
}

/// Returns the schema of the version `v` of `source`'s log.
pub(super) fn schema_at(source: &Source, v: u64) -> Option<Schema> {
    source_at(source, v)?.schema().ok()
}

/// Returns the source of the version `v` of `source`'s log.
pub(crate) fn source_at(source: &Source, v: u64) -> Option<Source> {
    source.at_version(v)
}

/// Returns `reader` pinned in the schema of its version in `source`'s log.
///
/// Fail with [`Error::Refused`] when the log does not hold that version, or an id the reader reads or
/// writes names no object of it.
fn pinned(source: &Source, reader: &Reader) -> Result<Pinned, Error> {
    let at = source_at(source, reader.version);
    let Some((at, schema)) = at.and_then(|at| at.schema().ok().map(|s| (at, s))) else {
        return Err(Error::Refused(vec![format!(
            "bundle {} is pinned at version {}, which the log does not hold",
            reader.bundle, reader.version
        )]));
    };
    let schema = &schema;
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
        ctors: schema.ids().ctor_ids().map(|(_, id)| id).collect(),
        objects: promised,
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
            Read::Field(f) => {
                known(f)?;
                p.fields.insert(f);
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
        let td = schema.ty(schema.relation(relation_named(schema, qualified)).elem_def);
        let out: Vec<Read> = (schema.ids().type_field_ids(td.id()))
            .filter(|(f, _)| td.field_def(*f).name == name)
            .map(|(_, id)| Read::Field(id))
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

/// Returns the type and constructor index of constructor `cid` of `schema`.
fn value_ctor(schema: &Schema, cid: CatCtorId) -> Option<(TypeId, u32)> {
    schema.ids().ctor_of(cid).map(|c| (c.def(), c.index()))
}

/// Returns the type, in `schema`, of each field `p` reads.
fn read_fields<'s>(schema: &'s Schema, p: &'s Pinned) -> impl Iterator<Item = &'s Ty> {
    p.fields
        .iter()
        .flat_map(|&id| schema.ids().field_of(id))
        .map(|f| &schema.ty(f.def()).field_def(f).ty)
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
