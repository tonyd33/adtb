use super::*;
use crate::ast::ExceptedPair;
use crate::check::Checker;
use crate::privilege::Statement;
use crate::schema::KeyKind;

const USER_IDS: &str = "every object of a user module has a catalog id";

/// A privilege a log `grant` gives a role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogGrant {
    pub role: String,
    pub privilege: Granted,
    pub grant_option: bool,
    /// The id of the `catalog::grants` row of this grant, once the catalog gives it one. An
    /// operator that keeps the grant keeps its id; a grant an operator adds has none.
    pub row: Option<i64>,
    /// Whether the grant allows nothing because its role did not exist when the catalog wrote
    /// its row. A grant operator naming the grant's privilege clears it.
    pub dormant: bool,
}

/// A retag from one constructor to another, by id.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CtorPair {
    pub from: u64,
    pub to: u64,
}

/// `(FROM, TO)`, as a failure naming a log grant prints it.
impl std::fmt::Debug for CtorPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (self.from, self.to).fmt(f)
    }
}

/// A privilege on schema objects, each named by its catalog id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Granted {
    Read(GrantTarget, GrantFields),
    Insert(GrantTarget),
    Update(GrantTarget, GrantFields),
    Delete(GrantTarget),
    /// A retag between the two targets, except between each pair of constructor ids of the
    /// third.
    Retag(GrantTarget, GrantTarget, Ascending<CtorPair>),
    CallFn(u64),
}

/// A relation variable, or the constructors of it a grant selects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantTarget {
    pub relation: u64,
    pub sel: GrantSel,
}

impl GrantTarget {
    /// Returns the ids of the constructors of the target relation that this target covers in
    /// `schema`. A constructor id `schema` lacks, or one of another type, covers nothing.
    pub fn ctors(&self, schema: &Schema) -> BTreeSet<u64> {
        let Some(rel) = schema.ids().relation_of(CatRelId::from_raw(self.relation)) else {
            return BTreeSet::new();
        };
        let r = schema.relation(rel);
        schema
            .ids()
            .type_ctor_ids(r.elem_def)
            .filter(|(c, id)| match &self.sel {
                GrantSel::Whole => true,
                GrantSel::Ctors(ids) => ids.contains(&id.raw()),
                GrantSel::Set(s) => r.sets.iter().any(|set| {
                    schema.ids().set_id(rel, &set.name) == Some(CatSetId::from_raw(*s))
                        && set.ctors.contains(&c.index())
                }),
            })
            .map(|(_, id)| id.raw())
            .collect()
    }
}

/// The constructors a grant selects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantSel {
    Whole,
    Ctors(Ascending<u64>),
    Set(u64),
}

/// Ids in ascending order, each once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ascending<T>(Vec<T>);

impl<T> Default for Ascending<T> {
    fn default() -> Ascending<T> {
        Ascending(Vec::new())
    }
}

impl<T: Ord> FromIterator<T> for Ascending<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        let mut items: Vec<T> = items.into_iter().collect();
        items.sort_unstable();
        items.dedup();
        Ascending(items)
    }
}

impl<T> Ascending<T> {
    /// Keep only the items `keep` holds for.
    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.0.retain(keep);
    }
}

impl<T: Ord> Extend<T> for Ascending<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        self.0.extend(items);
        self.0.sort_unstable();
        self.0.dedup();
    }
}

impl<'a, T> IntoIterator for &'a Ascending<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T> std::ops::Deref for Ascending<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.0
    }
}

/// The fields a `read` or `update` grant covers, by catalog id. `listed` is
/// false when the grant states no field list: `ids` then holds the fields its constructors had
/// when it was applied, and for a grant on the whole relation variable also every field of each
/// constructor added since.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantFields {
    pub ids: Ascending<u64>,
    pub listed: bool,
}

/// The kind of object a catalog id of a grant names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IdKind {
    Relation,
    Ctor,
    Set,
    Field,
    Function,
}

impl IdKind {
    /// Returns the kind of the keys of objects of this kind in [`Source::ids`].
    pub(super) fn key_kind(self) -> KeyKind {
        match self {
            IdKind::Relation => KeyKind::Relation,
            IdKind::Ctor => KeyKind::Ctor,
            IdKind::Set => KeyKind::Set,
            IdKind::Field => KeyKind::Field,
            IdKind::Function => KeyKind::Function,
        }
    }
}

impl GrantTarget {
    fn mapped(&self, f: &mut dyn FnMut(IdKind, u64) -> Option<u64>) -> Option<GrantTarget> {
        let sel = match &self.sel {
            GrantSel::Whole => GrantSel::Whole,
            GrantSel::Set(s) => GrantSel::Set(f(IdKind::Set, *s)?),
            GrantSel::Ctors(cs) => {
                let cs: Ascending<u64> = cs.iter().filter_map(|&c| f(IdKind::Ctor, c)).collect();
                if cs.is_empty() {
                    return None;
                }
                GrantSel::Ctors(cs)
            }
        };
        Some(GrantTarget {
            relation: f(IdKind::Relation, self.relation)?,
            sel,
        })
    }
}

impl GrantFields {
    /// Returns the fields with each id `f` maps, without each it maps to `None`; `None` when
    /// that leaves no field of a grant that covered some.
    fn mapped(&self, f: &mut dyn FnMut(IdKind, u64) -> Option<u64>) -> Option<GrantFields> {
        let ids: Ascending<u64> = self
            .ids
            .iter()
            .filter_map(|&x| f(IdKind::Field, x))
            .collect();
        if ids.is_empty() && !self.ids.is_empty() {
            return None;
        }
        Some(GrantFields {
            ids,
            listed: self.listed,
        })
    }
}

impl Granted {
    /// Returns the privilege with each id `f` maps, without each constructor or field it maps
    /// to `None`; `None` when it maps the relation, set or function to `None`, or leaves a
    /// constructor list empty, or a `read` or `update` that covered a field covering none.
    pub(super) fn mapped(&self, f: &mut dyn FnMut(IdKind, u64) -> Option<u64>) -> Option<Granted> {
        Some(match self {
            Granted::Read(t, fs) => Granted::Read(t.mapped(f)?, fs.mapped(f)?),
            Granted::Update(t, fs) => Granted::Update(t.mapped(f)?, fs.mapped(f)?),
            Granted::Insert(t) => Granted::Insert(t.mapped(f)?),
            Granted::Delete(t) => Granted::Delete(t.mapped(f)?),
            Granted::Retag(a, b, except) => {
                let pairs = except
                    .iter()
                    .filter_map(|&CtorPair { from: x, to: y }| {
                        Some(CtorPair {
                            from: f(IdKind::Ctor, x)?,
                            to: f(IdKind::Ctor, y)?,
                        })
                    })
                    .collect();
                Granted::Retag(a.mapped(f)?, b.mapped(f)?, pairs)
            }
            Granted::CallFn(x) => Granted::CallFn(f(IdKind::Function, *x)?),
        })
    }

    /// Returns each object the privilege's text names, by kind and id, each target's relation
    /// variable before its selection, a field list's fields only when it is written.
    pub(super) fn named(&self) -> Vec<(IdKind, u64)> {
        let mut out = Vec::new();
        let mut target = |t: &GrantTarget| {
            out.push((IdKind::Relation, t.relation));
            match &t.sel {
                GrantSel::Whole => {}
                GrantSel::Set(s) => out.push((IdKind::Set, *s)),
                GrantSel::Ctors(cs) => out.extend(cs.iter().map(|&c| (IdKind::Ctor, c))),
            }
        };
        let fields = match self {
            Granted::Read(t, fs) | Granted::Update(t, fs) => {
                target(t);
                fs.listed.then_some(&fs.ids)
            }
            Granted::Insert(t) | Granted::Delete(t) => {
                target(t);
                None
            }
            Granted::Retag(a, b, _) => {
                target(a);
                target(b);
                None
            }
            Granted::CallFn(x) => {
                out.push((IdKind::Function, *x));
                None
            }
        };
        out.extend(fields.into_iter().flatten().map(|&f| (IdKind::Field, f)));
        out
    }
}

/// A grant held.
#[derive(Clone, Copy, Debug)]
pub(super) struct HeldAs {
    /// Its place among the grants.
    pub(super) place: usize,
    pub(super) grant_option: bool,
    pub(super) dormant: bool,
}

/// What a role holds of a privilege: its place among the grants, its grant option and its
/// dormancy, `None` when it holds nothing.
#[derive(Clone, Debug)]
pub(super) struct HeldGrant {
    pub(super) role: String,
    pub(super) privilege: Granted,
    pub(super) held: Option<HeldAs>,
}

/// Set what each role of `back` holds of its privilege in `grants` to what it states, putting a
/// grant it lacks back at its place.
pub(super) fn hold(grants: &mut Vec<LogGrant>, back: Vec<HeldGrant>) {
    let (gone, mut kept): (Vec<HeldGrant>, Vec<HeldGrant>) =
        back.into_iter().partition(|h| h.held.is_none());
    kept.sort_by_key(|h| h.held.map(|h| h.place));
    for h in gone.into_iter().chain(kept) {
        let privilege = h.privilege;
        let at = grants
            .iter()
            .position(|x| x.role == h.role && x.privilege == privilege);
        match (at, h.held) {
            (
                Some(i),
                Some(HeldAs {
                    grant_option,
                    dormant,
                    ..
                }),
            ) => {
                grants[i].grant_option = grant_option;
                grants[i].dormant = dormant;
            }
            (Some(i), None) => {
                grants.remove(i);
            }
            (
                None,
                Some(HeldAs {
                    place: i,
                    grant_option,
                    dormant,
                }),
            ) => grants.insert(
                i.min(grants.len()),
                LogGrant {
                    role: h.role,
                    privilege,
                    grant_option,
                    row: None,
                    dormant,
                },
            ),
            (None, None) => {}
        }
    }
}

/// The privileges a grant or revoke states, and the names its targets resolve.
pub(super) type StatedRefs = (Vec<Stated>, Vec<(Span, Ref)>);

/// Resolve the privileges of a log grant or revoke of a migration of `module`, written at `span`,
/// to the catalog ids `schema` gives what they name. Returns them and every name they write.
pub(super) fn log_privileges(
    schema: &Schema,
    module: &str,
    privileges: &[ast::Privilege],
    statement: Statement,
    span: Span,
) -> R<StatedRefs> {
    let vis =
        crate::resolve::Visible::module(schema.module_named(module).unwrap_or(schema::PRELUDE));
    let mut r = Resolving {
        schema,
        names: Checker::of_adhoc(schema, vis),
        statement,
        system: false,
        span,
    };
    let out = privileges
        .iter()
        .map(|p| r.privilege(p))
        .collect::<R<Vec<_>>>()?;
    Ok((out, r.names.resolved()))
}

/// A privilege of a statement, resolved to catalog ids.
#[derive(Clone, Debug)]
pub struct Stated {
    privilege: Granted,
    /// The ids of the constructors its targets cover.
    covered: BTreeSet<u64>,
    /// Whether it is a `read` or `update` that writes no field list.
    unlisted: bool,
}

impl Stated {
    /// Returns the privilege it states and the ids of the constructors its targets cover.
    pub(super) fn into_covered(self) -> (Granted, BTreeSet<u64>) {
        (self.privilege, self.covered)
    }

    pub fn privilege(&self) -> Privilege {
        self.privilege.privilege()
    }

    /// Returns the privilege it states, by catalog ids.
    pub fn granted(&self) -> &Granted {
        &self.privilege
    }

    /// Returns whether the privilege names the relation of catalog id `relation`.
    pub fn names(&self, relation: u64) -> bool {
        match &self.privilege {
            Granted::Read(t, _)
            | Granted::Insert(t)
            | Granted::Update(t, _)
            | Granted::Delete(t) => t.relation == relation,
            Granted::Retag(a, b, _) => a.relation == relation || b.relation == relation,
            Granted::CallFn(_) => false,
        }
    }

    /// Returns what the privilege is granted on, as `catalog::grants` writes it; `None` when it
    /// names an object `schema` lacks.
    pub fn target_text(&self, schema: &Schema) -> Option<String> {
        self.privilege.target_text(schema)
    }

    /// Returns whether a revoke of this privilege matches `held`: the same privilege on the same
    /// catalog ids, except that a revoke writing no field list matches every frozen field set on
    /// its target and a retag revoke writing no `except` matches whatever pairs are excepted.
    pub fn revokes(&self, held: &Granted) -> bool {
        match (&self.privilege, held) {
            (Granted::Read(a, _), Granted::Read(b, fs))
            | (Granted::Update(a, _), Granted::Update(b, fs))
                if self.unlisted =>
            {
                a == b && !fs.listed
            }
            (Granted::Retag(a, b, written), Granted::Retag(x, y, _)) if written.is_empty() => {
                a == x && b == y
            }
            (written, _) => written == held,
        }
    }
}

struct Resolving<'a> {
    schema: &'a Schema,
    /// The checker whose resolvers resolve and record every name the statement writes.
    names: Checker<'a>,
    statement: Statement,
    /// Whether the statement is a deployment statement on system relations.
    system: bool,
    span: Span,
}

/// What a grant's relation reference names.
struct Targeted {
    rel: RelId,
    target: GrantTarget,
    /// The constructors it covers.
    ctors: CtorSet,
}

impl Resolving<'_> {
    fn target(&mut self, r: &ast::RelationRef) -> R<Targeted> {
        let schema = self.schema;
        let rel = self
            .names
            .lookup_relation(&r.relation)
            .map_err(|e| vec![e.at(r.span)])?;
        let rd = schema.relation(rel);
        if schema.module(rd.module).engine != self.system {
            let w = self.statement.word();
            let why = if self.system {
                format!(
                    "a {w} on a relation variable of the schema is a schema operator; write it in a migration"
                )
            } else {
                format!(
                    "a {w} on a `catalog::` or `sys::` relation is deployment state, an ad hoc statement, never an operator in a migration"
                )
            };
            return Err(vec![Diag::new(r.span, why)]);
        }
        let def = rd.elem_def;
        let ids = &schema.ids();
        let (sel, ctors) = match &r.sel {
            None => (
                GrantSel::Whole,
                (0..schema.ty(def).ctors().len() as u32).collect(),
            ),
            Some(sel) => {
                let ctors = self
                    .names
                    .relation_sel(rel, sel)
                    .map_err(|e| vec![Diag::new(r.span, e)])?;
                let sel = match sel {
                    CtorSel::One(x) if schema.ty(def).ctor_index(&x.text).is_none() => {
                        GrantSel::Set(ids.set_id(rel, &x.text).expect(USER_IDS).raw())
                    }
                    _ => {
                        let out = sel
                            .idents()
                            .iter()
                            .map(|x| self.ctor_id(rel, x))
                            .collect::<R<Vec<u64>>>()?;
                        GrantSel::Ctors(out.into_iter().collect())
                    }
                };
                (sel, ctors)
            }
        };
        let relation = ids.relation_id(rel).expect(USER_IDS).raw();
        Ok(Targeted {
            rel,
            target: GrantTarget { relation, sel },
            ctors,
        })
    }

    /// Returns the fields of a `read` or `update`: without a list, those its constructors have
    /// now; a `frozen` list states those fields itself.
    fn fields(
        &mut self,
        rel: RelId,
        ctors: &CtorSet,
        list: Option<&ast::GrantFieldList>,
    ) -> R<GrantFields> {
        let schema = self.schema;
        let def = schema.relation(rel).elem_def;
        let ids = &schema.ids();
        let Some(list) = list else {
            return Ok(GrantFields {
                ids: ids
                    .type_field_ids(def)
                    .filter(|(f, _)| f.ctor().is_none_or(|c| ctors.contains(&c)))
                    .map(|(_, id)| id.raw())
                    .collect(),
                listed: false,
            });
        };
        let rd = schema.relation(rel);
        let td = schema.ty(def);
        let own = |c: u32, name: &str| {
            td.field(td.ctor_at(c), name)
                .filter(|f| f.ctor() == Some(c))
                .and_then(|f| ids.field_id(f))
        };
        let mut out = Vec::new();
        for f in &list.fields {
            let refuse = |msg: String| Err(vec![Diag::new(f.name.span, msg)]);
            let name = &f.name.text;
            if let Some(c) = &f.ctor {
                let k = self.ctor(rel, c)?;
                if self.statement == Statement::Grant && !ctors.contains(&k) {
                    return refuse(format!(
                        "`{}` is not a constructor this grant covers",
                        c.text
                    ));
                }
                let Some(id) = own(k, name) else {
                    return refuse(format!(
                        "`{}.{}` is no field of `{}`",
                        c.text, name, rd.name
                    ));
                };
                self.names
                    .field_named(f.name.span, def, Some(&[k]), name, false);
                out.push(id.raw());
            } else if let Some(id) = td.field(None, name).and_then(|f| ids.field_id(f)) {
                self.names.field_named(f.name.span, def, None, name, false);
                out.push(id.raw());
            } else {
                let mut found = Vec::new();
                for &c in ctors {
                    if let Some(id) = own(c, name) {
                        found.push(id.raw());
                    }
                }
                self.names
                    .field_named(f.name.span, def, Some(ctors), name, false);
                if found.is_empty() {
                    return refuse(format!("`{}` has no field `{name}`", rd.name));
                }
                if found.len() < ctors.len() {
                    return refuse(format!(
                        "`{name}` is not a field every constructor of the set declares; write it as `C.{name}`"
                    ));
                }
                out.extend(found);
            }
        }
        Ok(GrantFields {
            ids: out.into_iter().collect(),
            listed: !list.frozen,
        })
    }

    fn excepted(
        &mut self,
        from: RelId,
        to: RelId,
        e: Option<&ast::Excepted>,
    ) -> R<Ascending<CtorPair>> {
        let mut pairs = Vec::new();
        for ExceptedPair { from: x, to: y } in e.iter().flat_map(|e| &e.pairs) {
            pairs.push(CtorPair {
                from: self.ctor_id(from, x)?,
                to: self.ctor_id(to, y)?,
            });
        }
        Ok(pairs.into_iter().collect())
    }

    /// Record the name `c` and return the index of the constructor it names in the type of `rel`.
    fn ctor(&mut self, rel: RelId, c: &ast::Ident) -> R<u32> {
        let rd = self.schema.relation(rel);
        self.names
            .declared_ctor(c.span, rd.elem_def, &c.text)
            .ok_or_else(|| {
                vec![Diag::new(
                    c.span,
                    format!("`{}` has no constructor `{}`", rd.name, c.text),
                )]
            })
    }

    /// Record the name `c` and return the catalog id of the constructor it names in the type of
    /// `rel`.
    fn ctor_id(&mut self, rel: RelId, c: &ast::Ident) -> R<u64> {
        let k = self.ctor(rel, c)?;
        let def = self.schema.relation(rel).elem_def;
        let ctor = self.schema.ty(def).ctor_at(k).expect(USER_IDS);
        Ok(self.schema.ids().ctor_id(ctor).expect(USER_IDS).raw())
    }

    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    fn privilege(&mut self, p: &ast::Privilege) -> R<Stated> {
        let schema = self.schema;
        let ids = &schema.ids();
        let covering = |rel: RelId, ctors: &CtorSet, out: &mut BTreeSet<u64>| {
            let def = schema.relation(rel).elem_def;
            out.extend(ctors.iter().map(|&c| {
                let c = schema.ty(def).ctor_at(c).expect(USER_IDS);
                ids.ctor_id(c).expect(USER_IDS).raw()
            }));
        };
        let mut covered = BTreeSet::new();
        let mut unlisted = false;
        let privilege = match p {
            ast::Privilege::Read(r, fs) | ast::Privilege::Update(r, fs) => {
                let Targeted {
                    rel,
                    target: t,
                    ctors,
                } = self.target(r)?;
                covering(rel, &ctors, &mut covered);
                unlisted = fs.is_none();
                let fields = self.fields(rel, &ctors, fs.as_ref())?;
                if matches!(p, ast::Privilege::Read(..)) {
                    Granted::Read(t, fields)
                } else {
                    Granted::Update(t, fields)
                }
            }
            ast::Privilege::Insert(r) | ast::Privilege::Delete(r) => {
                let Targeted {
                    rel,
                    target: t,
                    ctors,
                } = self.target(r)?;
                covering(rel, &ctors, &mut covered);
                if matches!(p, ast::Privilege::Insert(_)) {
                    Granted::Insert(t)
                } else {
                    Granted::Delete(t)
                }
            }
            ast::Privilege::Retag(a, b, except) => {
                let Targeted {
                    rel: from,
                    target: x,
                    ctors,
                } = self.target(a)?;
                let mut sources = BTreeSet::new();
                covering(from, &ctors, &mut sources);
                let Targeted {
                    rel: to,
                    target: y,
                    ctors,
                } = self.target(b)?;
                let mut products = BTreeSet::new();
                covering(to, &ctors, &mut products);
                let excepted = self.excepted(from, to, except.as_ref())?;
                let listed = |t: &GrantTarget| matches!(t.sel, GrantSel::Ctors(_));
                let moves = !listed(&x)
                    || !listed(&y)
                    || sources.iter().any(|&s| {
                        products
                            .iter()
                            .any(|&p| p != s && !excepted.contains(&CtorPair { from: s, to: p }))
                    });
                let privilege = Granted::Retag(x, y, excepted);
                if self.statement == Statement::Grant && !self.system && !moves {
                    let text = privilege.target_text(schema).expect(USER_IDS);
                    return Err(vec![Diag::new(
                        a.span,
                        format!(
                            "`retag {text}` lets no row change its constructor, so it grants nothing; name two constructors a row may move between"
                        ),
                    )]);
                }
                covered.extend(sources);
                covered.extend(products);
                privilege
            }
            ast::Privilege::CallFn(f) => match self.names.lookup_value(f) {
                Ok(ValueDef::Function(g)) => {
                    let Some(id) = ids.function_id(g).map(CatFunctionId::raw) else {
                        return Err(vec![Diag::new(
                            f.span(),
                            format!("`{}` is not a schema function", f.name.text),
                        )]);
                    };
                    Granted::CallFn(id)
                }
                Ok(_) => {
                    return Err(vec![Diag::new(
                        f.span(),
                        format!("`{}` is not a function", f.name.text),
                    )]);
                }
                Err(e) => return Err(vec![e.at(f.span())]),
            },
            ast::Privilege::Call(..) | ast::Privilege::CallAt(_) => {
                return Err(vec![Diag::new(
                    self.span,
                    "a bundle call grant is deployment state, an ad hoc statement, never an operator in a migration",
                )]);
            }
            ast::Privilege::Capability(c, span) => {
                return Err(vec![Diag::new(
                    *span,
                    format!(
                        "the capability grant `{}` is deployment state, an ad hoc statement, never an operator in a migration",
                        c.name()
                    ),
                )]);
            }
        };
        Ok(Stated {
            privilege,
            covered,
            unlisted,
        })
    }
}

/// The signatures call targets stand for, which `catalog::grants` does not hold.
pub trait CallSignatures {
    /// Returns the identity of the family call target `target`, read at its own log version.
    fn family(&self, target: &str) -> Option<Ids>;
    /// Returns the identity of `query` as bundle `bundle` declares it.
    fn query(&self, bundle: &str, query: &str) -> Option<Ids>;
    /// Returns whether bundle `bundle` declares the callable `query`.
    fn declares(&self, bundle: &str, query: &str) -> Option<bool>;
}

/// Returns `None` for every call target.
#[derive(Clone, Copy, Debug)]
pub struct NoCalls;

impl CallSignatures for NoCalls {
    fn family(&self, _: &str) -> Option<Ids> {
        None
    }

    fn query(&self, _: &str, _: &str) -> Option<Ids> {
        None
    }

    fn declares(&self, _: &str, _: &str) -> Option<bool> {
        None
    }
}

/// What a deployment grant gives.
#[derive(Clone, Debug)]
pub enum DeploymentGrant {
    Capability(Capability),
    /// A call grant on a bundle, by its name.
    Bundle(String),
    /// A call grant on a query of a bundle, by its bundle and query names.
    Query(String, String),
    /// A call grant on a family's query, with the target it writes, if it writes a signature.
    Family {
        family: String,
        query: String,
        written: Option<String>,
    },
    /// A grant on a system relation.
    Relation(Stated),
}

/// Returns what privilege `p` of the deployment grant `text` gives.
///
/// Fail when `p` is an operator privilege or names a family and no query.
pub fn deployment_grant(schema: &Schema, text: &str, p: &ast::Privilege) -> R<DeploymentGrant> {
    Ok(match p {
        ast::Privilege::Capability(c, _) => DeploymentGrant::Capability(*c),
        ast::Privilege::Call(ast::CallTarget::Bundle(b), query) => {
            let bundle = format!("{}-{}", b.family, b.version);
            match query {
                Some(q) => DeploymentGrant::Query(bundle, q.text.clone()),
                None => DeploymentGrant::Bundle(bundle),
            }
        }
        ast::Privilege::Call(ast::CallTarget::Family(f, span), None) => {
            return Err(vec![Diag::new(
                *span,
                format!("`grant call {f}` names a family and no query; grant a bundle by name"),
            )]);
        }
        ast::Privilege::Call(ast::CallTarget::Family(f, _), Some(q)) => DeploymentGrant::Family {
            family: f.clone(),
            query: q.text.clone(),
            written: None,
        },
        ast::Privilege::CallAt(s) => DeploymentGrant::Family {
            family: s.family.clone(),
            query: s.query.text.clone(),
            written: Some(text[s.span.range()].to_owned()),
        },
        ast::Privilege::CallFn(f) => {
            return Err(vec![Diag::new(
                f.span(),
                Statement::Grant.call_fn_outside_migration(),
            )]);
        }
        _ => DeploymentGrant::Relation(system_privilege(schema, text, Statement::Grant, p)?),
    })
}

fn system_privilege(
    schema: &Schema,
    text: &str,
    statement: Statement,
    p: &ast::Privilege,
) -> R<Stated> {
    let vis = crate::resolve::Visible::all(schema);
    let mut r = Resolving {
        schema,
        names: Checker::of_adhoc(schema, vis),
        statement,
        system: true,
        span: Span::new(0, text.len()),
    };
    r.privilege(p)
}

/// What a deployment revoke matches among rows of `catalog::grants`.
#[derive(Clone, Debug)]
pub enum DeploymentRevoke {
    Capability(Capability),
    /// A call grant on a bundle or one of its queries, by its target text.
    Call(String),
    /// A family call grant written without a signature, by `FAMILY::q`.
    Family(String),
    /// A family call grant written with a signature: `FAMILY::q` and the whole target.
    FamilyAt(String, String),
    /// A grant on a system relation.
    Relation(Stated),
}

fn lexed(text: &str) -> Vec<String> {
    tokens(text)
        .into_iter()
        .map(|(_, r)| text[r].to_string())
        .collect()
}

/// Returns what privilege `p` of the deployment revoke `text` matches.
///
/// Fail when `p` is an operator privilege.
pub fn deployment_revoke(schema: &Schema, text: &str, p: &ast::Privilege) -> R<DeploymentRevoke> {
    Ok(match p {
        ast::Privilege::Capability(c, _) => DeploymentRevoke::Capability(*c),
        ast::Privilege::Call(ast::CallTarget::Bundle(b), query) => {
            let bundle = format!("{}-{}", b.family, b.version);
            DeploymentRevoke::Call(
                query
                    .as_ref()
                    .map_or(bundle.clone(), |q| format!("{bundle}::{}", q.text)),
            )
        }
        ast::Privilege::Call(ast::CallTarget::Family(f, _), query) => DeploymentRevoke::Family(
            query
                .as_ref()
                .map_or(f.clone(), |q| format!("{f}::{}", q.text)),
        ),
        ast::Privilege::CallAt(s) => DeploymentRevoke::FamilyAt(
            format!("{}::{}", s.family, s.query.text),
            text[s.span.range()].to_owned(),
        ),
        ast::Privilege::CallFn(f) => {
            return Err(vec![Diag::new(
                f.span(),
                Statement::Revoke.call_fn_outside_migration(),
            )]);
        }
        _ => DeploymentRevoke::Relation(system_privilege(schema, text, Statement::Revoke, p)?),
    })
}

impl DeploymentRevoke {
    pub fn privilege(&self) -> Privilege {
        match self {
            DeploymentRevoke::Capability(c) => Privilege::Capability(*c),
            DeploymentRevoke::Call(_)
            | DeploymentRevoke::Family(_)
            | DeploymentRevoke::FamilyAt(..) => Privilege::Call,
            DeploymentRevoke::Relation(s) => s.privilege.privilege(),
        }
    }

    /// Returns whether this revoke matches a row with privilege `privilege` and target `target`:
    /// a relation target by its ids, widened as [`Stated::revokes`] states, a bundle target by its
    /// bundle name, and a target with a signature by its ids at its own version, or by its tokens
    /// when `calls` cannot read one of the two.
    pub fn matches(
        &self,
        calls: &dyn CallSignatures,
        privilege: Privilege,
        target: Option<&RowTarget>,
    ) -> bool {
        if privilege != self.privilege() {
            return false;
        }
        match (self, target) {
            (DeploymentRevoke::Capability(_), None) => true,
            (DeploymentRevoke::Call(t), Some(RowTarget::Bundle(row))) => t == row,
            (DeploymentRevoke::Family(t), Some(RowTarget::Family(row))) => {
                family_query(row) == Some(t.as_str())
            }
            (DeploymentRevoke::FamilyAt(q, t), Some(RowTarget::Family(row))) => {
                family_query(row) == Some(q.as_str())
                    && (lexed(t) == lexed(row)
                        || calls
                            .family(t)
                            .is_some_and(|ids| calls.family(row) == Some(ids)))
            }
            (DeploymentRevoke::Relation(s), Some(RowTarget::Granted(held))) => s.revokes(held),
            _ => false,
        }
    }
}

/// Returns the `FAMILY::q` of a family call target with a signature.
pub fn family_query(target: &str) -> Option<&str> {
    target.split_once(" at ").map(|(q, _)| q)
}

/// Returns whether family target `by` covers call target `row`: a family row of its query or a
/// bundle's query of its family, with equal ids. `None` when `calls` cannot read either.
fn family_covers(calls: &dyn CallSignatures, by: &str, row: &RowTarget) -> Option<bool> {
    let query = family_query(by)?;
    let ids = |other: Option<Ids>| Some(calls.family(by)? == other?);
    match row {
        RowTarget::Family(row) if family_query(row) == Some(query) => ids(calls.family(row)),
        RowTarget::Bundle(row) => {
            let Some((bundle, q)) = row.split_once("::") else {
                return Some(false);
            };
            let Some((family, _)) = bundle.rsplit_once('-') else {
                return Some(false);
            };
            if format!("{family}::{q}") == query {
                return ids(calls.query(bundle, q));
            }
            Some(false)
        }
        _ => Some(false),
    }
}

/// Returns whether whole bundle `bundle` declares the query of family target `family` with its
/// ids. A bundle or target of the family `calls` cannot read counts as declaring it.
fn bundle_declares(calls: &dyn CallSignatures, family: &str, bundle: &str) -> bool {
    let Some((name, query)) = family_query(family).and_then(|t| t.split_once("::")) else {
        return false;
    };
    !bundle.contains("::")
        && bundle.rsplit_once('-').is_some_and(|(f, _)| f == name)
        && calls.declares(bundle, query).unwrap_or(true)
        && calls
            .query(bundle, query)
            .zip(calls.family(family))
            .is_none_or(|(of_bundle, of_family)| of_bundle == of_family)
}

/// Returns whether a row of `privilege` on target `row` is one a row on target `by` covers: the
/// same target, a query of the bundle `by` names, the family query or a bundle's query of equal
/// ids, or on a relation the same or fewer constructors and fields. A call target whose signature
/// `calls` cannot read is not covered.
pub fn target_covers(
    schema: &Schema,
    calls: &dyn CallSignatures,
    privilege: Privilege,
    by: Option<&RowTarget>,
    row: Option<&RowTarget>,
) -> bool {
    covering(schema, calls, privilege, by, row).unwrap_or(false)
}

fn covering(
    schema: &Schema,
    calls: &dyn CallSignatures,
    privilege: Privilege,
    by: Option<&RowTarget>,
    row: Option<&RowTarget>,
) -> Option<bool> {
    let (Some(by), Some(row)) = (by, row) else {
        return Some(by == row);
    };
    let (by, row) = match (by, row) {
        (RowTarget::Bundle(b), RowTarget::Bundle(r)) => {
            return Some(
                b == r
                    || r.strip_prefix(b.as_str())
                        .is_some_and(|q| q.starts_with("::")),
            );
        }
        (RowTarget::Family(f), row) if privilege == Privilege::Call => {
            return family_covers(calls, f, row);
        }
        (RowTarget::Granted(by), RowTarget::Granted(row)) => (by, row),
        _ => return Some(false),
    };
    let within = |a: &GrantTarget, b: &GrantTarget| {
        a.relation == b.relation && b.ctors(schema).is_subset(&a.ctors(schema))
    };
    let fewer = |a: &GrantFields, b: &GrantFields| b.ids.iter().all(|x| a.ids.contains(x));
    Some(match (by, row) {
        (Granted::Read(a, x), Granted::Read(b, y))
        | (Granted::Update(a, x), Granted::Update(b, y)) => within(a, b) && fewer(x, y),
        (Granted::Insert(a), Granted::Insert(b)) | (Granted::Delete(a), Granted::Delete(b)) => {
            within(a, b)
        }
        (Granted::Retag(a, b, _), Granted::Retag(x, y, _)) => within(a, x) && within(b, y),
        _ => by == row,
    })
}

/// What a row of `catalog::grants` is granted on. With its grantee, privilege and grantor it is
/// the row's identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowTarget {
    /// A relation grant or a `call fn`, by the catalog ids it names.
    Granted(Granted),
    /// A call grant on a bundle, `B`, or on one of its queries, `B::q`.
    Bundle(String),
    /// A call grant on a family's query with the signature it records, `FAMILY::q at v (...)`.
    Family(String),
}

impl RowTarget {
    /// Returns the target of a stored `Deployment` row of `privilege` whose target text is `text`:
    /// a call target by its text, a relation target by the ids its text names in `schema`, read
    /// as a deployment grant of `privilege` on `text`. `None` for a capability, which takes no
    /// target, or a relation target that does not read as a grant on an engine relation of
    /// `schema` or that [`Granted::target_text`] does not print back as `text` exactly.
    pub fn deployed(schema: &Schema, privilege: Privilege, text: &str) -> Option<RowTarget> {
        match privilege {
            Privilege::Call if family_query(text).is_some() => {
                Some(RowTarget::Family(text.to_owned()))
            }
            Privilege::Call => Some(RowTarget::Bundle(text.to_owned())),
            Privilege::Capability(_) => None,
            _ => {
                let statement = format!("{privilege} {text}");
                let p = crate::parse::parse_privilege(&statement).ok().ok()?;
                let read = system_privilege(schema, &statement, Statement::Grant, &p).ok()?;
                let printed = read.target_text(schema)?;
                (printed == text).then_some(RowTarget::Granted(read.privilege))
            }
        }
    }

    /// Returns the target as `catalog::grants` prints it, a relation target in the current names
    /// of `schema`; `None` when it names an object `schema` lacks.
    pub fn text(&self, schema: &Schema) -> Option<String> {
        match self {
            RowTarget::Granted(g) => g.target_text(schema),
            RowTarget::Bundle(t) | RowTarget::Family(t) => Some(t.clone()),
        }
    }
}

/// The role of the schema owner, the grantor of every operator grant.
pub const OWNER_ROLE: &str = "owner";

/// The fields of a row of `catalog::grants` that decide which rows its grant option supports.
#[derive(Clone, Copy, Debug)]
pub struct GrantRow<'a> {
    pub grantor: &'a str,
    pub grantee: &'a str,
    pub privilege: Privilege,
    pub target: Option<&'a RowTarget>,
    pub grant_option: bool,
    pub dormant: bool,
}

/// A `Deployment` row of `catalog::grants`, as far as it gives its grantee a right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployedGrant {
    pub grantee: String,
    pub privilege: Privilege,
    pub target: Option<RowTarget>,
    pub grant_option: bool,
    pub dormant: bool,
}

impl GrantRow<'_> {
    fn gives(&self, row: &GrantRow<'_>) -> bool {
        self.grant_option && self.grantee == row.grantor && self.privilege == row.privilege
    }

    /// Returns whether deleting this row's option takes the support of `row`: its grantee, not the
    /// schema owner, gave `row` under the option. A call target `calls` cannot read counts as
    /// supported.
    pub fn supports(
        &self,
        schema: &Schema,
        calls: &dyn CallSignatures,
        row: &GrantRow<'_>,
    ) -> bool {
        self.grantee != OWNER_ROLE
            && self.gives(row)
            && covering(schema, calls, row.privilege, self.target, row.target).unwrap_or(true)
    }

    /// Returns whether this row still supports `row` when another option of its grantee is lost:
    /// it covers `row`, is not dormant, and its grantor is another role.
    pub fn keeps(&self, schema: &Schema, calls: &dyn CallSignatures, row: &GrantRow<'_>) -> bool {
        !self.dormant
            && self.grantor != self.grantee
            && self.gives(row)
            && target_covers(schema, calls, row.privilege, self.target, row.target)
    }
}

/// Returns whether a grant with grant option of `new` would close a cycle among the options of
/// `rows`, dormant ones included: its grantee is its grantor, or a role its grantor's option
/// descends from. A family target overlaps a whole bundle of its family declaring its query. A
/// call target `calls` cannot read counts as overlapping.
pub fn closes_option_cycle(
    schema: &Schema,
    calls: &dyn CallSignatures,
    rows: &[GrantRow<'_>],
    new: GrantRow<'_>,
) -> bool {
    let overlaps = |e: &GrantRow<'_>| {
        let either = |by, row| covering(schema, calls, new.privilege, by, row).unwrap_or(true);
        let whole = |family: Option<&RowTarget>, bundle: Option<&RowTarget>| match (family, bundle)
        {
            (Some(RowTarget::Family(f)), Some(RowTarget::Bundle(b))) => {
                new.privilege == Privilege::Call && bundle_declares(calls, f, b)
            }
            _ => false,
        };
        e.grant_option
            && e.privilege == new.privilege
            && (either(new.target, e.target)
                || either(e.target, new.target)
                || whole(new.target, e.target)
                || whole(e.target, new.target))
    };
    let mut seen = BTreeSet::new();
    let mut frontier = vec![new.grantee];
    while let Some(role) = frontier.pop() {
        if role == new.grantor {
            return true;
        }
        if seen.insert(role) {
            frontier.extend(
                rows.iter()
                    .filter(|e| e.grantor == role && overlaps(e))
                    .map(|e| e.grantee),
            );
        }
    }
    false
}
