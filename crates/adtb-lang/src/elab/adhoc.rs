use super::*;
use crate::ast::{
    AdhocItem, BundleName, CallArgs, CtorScope, CtorSel, ExplainTarget, Grant, PeerStmt, Privilege,
    RelationRef, Revoke, RoleStmt, TempDecl,
};
use crate::ids::{EngineRel, engine_rel, engine_type};
use crate::kernel::alpha_equal;
use crate::limit::{self, Pass};
use crate::privilege::Statement;
use crate::schema::{Committed, FN_QUERY_RESULT, Temp, TempRow};

/// A bundle, by its family and version.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BundleKey {
    family: String,
    version: String,
}

impl BundleKey {
    fn of(family: &str, version: &str) -> BundleKey {
        BundleKey {
            family: family.to_string(),
            version: version.to_string(),
        }
    }
}

/// A registered query, by its bundle and its name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct QueryKey {
    bundle: BundleKey,
    name: String,
}

/// The registered queries of the live bundles, by bundle and query name, with their parameter
/// types; none for a bundle pinned at an earlier version, whose types are of its pin.
#[derive(Clone, Debug, Default)]
pub struct Bundles {
    queries: BTreeMap<BundleKey, Queries>,
    /// The registered queries that write, each by its bundle's family and version and its name.
    writing: BTreeSet<QueryKey>,
}

/// The registered queries of one bundle, by name, with their parameters.
type Queries = BTreeMap<String, Params>;

/// The parameters of a registered query.
#[derive(Clone, Debug)]
enum Params {
    /// Typed at this schema.
    Typed(Vec<Ty>),
    /// Of a bundle pinned at an earlier version, typed at its pin: their number.
    Pinned(usize),
}

/// The bundles of a checker that knows none.
pub(super) static NO_BUNDLES: Bundles = Bundles {
    queries: BTreeMap::new(),
    writing: BTreeSet::new(),
};

impl Bundles {
    /// Record that bundle `family-version` registers query `name` over parameters of types `params`.
    pub fn insert(&mut self, family: &str, version: &str, name: &str, params: Vec<Ty>) {
        self.queries
            .entry(BundleKey::of(family, version))
            .or_default()
            .insert(name.to_string(), Params::Typed(params));
    }

    /// Record that query `name` of bundle `family-version` writes.
    pub fn writes(&mut self, family: &str, version: &str, name: &str) {
        (self.writing).insert(QueryKey {
            bundle: BundleKey::of(family, version),
            name: name.to_string(),
        });
    }

    /// Record that bundle `family-version`, pinned at an earlier version, registers query `name`
    /// over `arity` parameters.
    pub fn insert_pinned(&mut self, family: &str, version: &str, name: &str, arity: usize) {
        self.queries
            .entry(BundleKey::of(family, version))
            .or_default()
            .insert(name.to_string(), Params::Pinned(arity));
    }

    /// Returns the parameters of registered query `query` of `bundle`.
    fn params(&self, bundle: &BundleName, query: &str) -> Result<&Params, String> {
        let name = format!("{}-{}", bundle.family, bundle.version);
        let queries = self
            .queries
            .get(&BundleKey {
                family: bundle.family.clone(),
                version: bundle.version.clone(),
            })
            .ok_or_else(|| format!("bundle `{name}` is not registered"))?;
        queries
            .get(query)
            .ok_or_else(|| format!("bundle `{name}` registers no query `{query}`"))
    }
}

/// A checked command; each of its terms is in the arena of the text it was checked in.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Explain {
        analyze: bool,
        target: Explained,
    },
    /// A key of `catalog::plans`.
    PinPlan(Tm),
    /// A key of `catalog::plans`.
    UnpinPlan(Tm),
    /// A key of `sys::calls`.
    CancelCall(Tm),
    /// A key of `sys::sessions`.
    TerminateSession(Tm),
    Vacuum(RelId),
    Verify(Option<RelId>),
    /// `index` is the position of the one index rebuilt among the relation's indexes, `None` for every index.
    Reindex {
        relation: RelId,
        index: Option<usize>,
        online: bool,
    },
    /// `path` names the new file.
    Compact(String),
    FinalizeUpgrade,
    RetireBundle(BundleName),
    SupersedeBundle(BundleName, BundleName),
    /// `value` is a record of the fields of constructor `setting` of `catalog::Setting`.
    SetSetting {
        setting: u32,
        value: Tm,
    },
    /// `source` is a set.
    Export {
        source: Tm,
        path: String,
        sums_text: bool,
    },
    RegisterBundle(String),
    ApplyMigrations(Vec<String>),
    PrintSchema,
    /// `through` is an `I64`.
    ArchiveAudit {
        through: Tm,
        path: String,
    },
    LedgerDigest,
    RotateKek(String),
    RotateDek,
    DestroyDek(u64),
    Dump {
        path: String,
        encrypt: Option<Tm>,
    },
    Restore {
        from: String,
        to: String,
        decrypt: Option<Tm>,
        point: Option<RestorePoint>,
    },
    Backup {
        path: String,
        incremental: bool,
    },
}

/// What `explain` explains.
#[derive(Clone, Debug, PartialEq)]
pub enum Explained {
    /// A query, a write or a `transact` block, as the term the same text gives as a statement.
    Statement(Tm),
    /// A call of a registered query, each argument at its parameter's type.
    Registered {
        bundle: BundleName,
        query: String,
        args: Vec<Tm>,
        writes: bool,
    },
    /// A call of a registered query of a bundle pinned at an earlier version, its arguments
    /// counted and not typed.
    Pinned { bundle: BundleName, query: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum RestorePoint {
    BeforeVersion(u64),
    /// An `Instant`.
    AtInstant(Tm),
    /// A `Position`.
    AtPosition(Tm),
}

impl Command {
    /// Returns the terms of the command, in field order.
    pub fn terms(&self) -> Vec<Tm> {
        self.clone().terms_mut().into_iter().map(|t| *t).collect()
    }

    /// Returns this command with its terms replaced by `ts`, given in the order of [`Command::terms`].
    pub fn with_terms(&self, ts: &[Tm]) -> Command {
        let mut c = self.clone();
        let slots = c.terms_mut();
        assert_eq!(slots.len(), ts.len(), "one term per term position");
        for (slot, t) in slots.into_iter().zip(ts) {
            *slot = *t;
        }
        c
    }

    fn terms_mut(&mut self) -> Vec<&mut Tm> {
        match self {
            Command::Explain { target, .. } => match target {
                Explained::Statement(t) => vec![t],
                Explained::Registered { args, .. } => args.iter_mut().collect(),
                Explained::Pinned { .. } => Vec::new(),
            },
            Command::PinPlan(t)
            | Command::UnpinPlan(t)
            | Command::CancelCall(t)
            | Command::TerminateSession(t)
            | Command::SetSetting { value: t, .. }
            | Command::Export { source: t, .. }
            | Command::ArchiveAudit { through: t, .. }
            | Command::Dump {
                encrypt: Some(t), ..
            } => vec![t],
            Command::Restore { decrypt, point, .. } => {
                let point = match point {
                    Some(RestorePoint::AtInstant(t) | RestorePoint::AtPosition(t)) => Some(t),
                    Some(RestorePoint::BeforeVersion(_)) | None => None,
                };
                decrypt.iter_mut().chain(point).collect()
            }
            Command::Vacuum(_)
            | Command::Verify(_)
            | Command::Reindex { .. }
            | Command::Compact(_)
            | Command::FinalizeUpgrade
            | Command::RetireBundle(_)
            | Command::SupersedeBundle(..)
            | Command::RegisterBundle(_)
            | Command::ApplyMigrations(_)
            | Command::PrintSchema
            | Command::LedgerDigest
            | Command::RotateKek(_)
            | Command::RotateDek
            | Command::DestroyDek(_)
            | Command::Dump { encrypt: None, .. }
            | Command::Backup { .. } => Vec::new(),
        }
    }
}

/// A checked command of ad hoc text and its place among the text's statements.
#[derive(Clone, Debug, PartialEq)]
pub struct AdhocCommand {
    /// The number of terms of [`Adhoc::items`] the text holds before the command.
    pub at: usize,
    pub command: Command,
    pub span: Span,
}

/// A checked ad hoc item.
pub(super) enum Checked {
    Statement(Tm),
    Command(Command, Span),
    Nothing,
}

impl Checker<'_> {
    /// Check one ad hoc item. Returns its term when it is a query, a write or a `transact` block,
    /// and its checked form when it is a command.
    pub(super) fn adhoc_item(&mut self, item: &AdhocItem) -> R<Checked> {
        if self.builds_sums(item) {
            self.sums = self.inferred(item)?;
        }
        let checked = self.adhoc_item_open(item);
        self.sums = sums::Sums::default();
        match (checked, limit::charge(Pass::Check, 0)) {
            (Err(d), _) if d.kind == DiagKind::Spent => Err(d),
            // What was checked past the allowance, or failed there, is not judged.
            (_, Err(s)) => Err(s.at(Span::default())),
            (checked, Ok(())) => checked,
        }
    }

    pub(super) fn adhoc_item_open(&mut self, item: &AdhocItem) -> R<Checked> {
        match item {
            AdhocItem::Expr(e) => {
                let o = self.statement(e)?;
                if o.ty.mentions_fn() {
                    return Err(diag(e.span, FN_QUERY_RESULT));
                }
                Ok(Checked::Statement(o.tm))
            }
            AdhocItem::Write(w) => self.write(w).map(Checked::Statement),
            AdhocItem::Transact(b) => self.transact(b, None).map(|o| Checked::Statement(o.tm)),
            AdhocItem::Command(c, span) => {
                self.command(c, *span).map(|c| Checked::Command(c, *span))
            }
            AdhocItem::Grant(Grant { privileges, .. }) => {
                for p in privileges {
                    self.deployment_privilege(p, Statement::Grant)?;
                }
                Ok(Checked::Nothing)
            }
            AdhocItem::Revoke(Revoke { privileges, .. }) => {
                for p in privileges {
                    self.deployment_privilege(p, Statement::Revoke)?;
                }
                Ok(Checked::Nothing)
            }
            AdhocItem::Role(r, _) => self.role_stmt(r).map(|()| Checked::Nothing),
            AdhocItem::Peer(PeerStmt::Map { .. } | PeerStmt::Unmap { .. }, _)
            | AdhocItem::Temp(_) => Ok(Checked::Nothing),
        }
    }

    fn deployment_privilege(&mut self, p: &Privilege, statement: Statement) -> R<()> {
        let operator = |span: Span, what: &str| {
            diag(
                span,
                format!(
                    "a {} of `{what}` on a relation variable of the schema is a schema operator; write it in a migration",
                    statement.word()
                ),
            )
        };
        let schema_relation = |c: &Self, r: &RelationRef, what: &str| -> R<()> {
            let span = c.relation_ref(r)?;
            let rel = c.relation_named(&r.relation)?;
            if c.schema.is_engine(rel) {
                Ok(())
            } else {
                Err(operator(span, what))
            }
        };
        match p {
            Privilege::Read(r, _) => schema_relation(self, r, "read"),
            Privilege::Insert(r) => schema_relation(self, r, "insert"),
            Privilege::Update(r, _) => schema_relation(self, r, "update"),
            Privilege::Delete(r) => schema_relation(self, r, "delete"),
            Privilege::Retag(from, to, _) => {
                schema_relation(self, from, "retag")?;
                schema_relation(self, to, "retag")
            }
            Privilege::CallFn(f) => match self.lookup_value(f) {
                Ok(ValueDef::Function(_)) => {
                    Err(diag(f.span(), statement.call_fn_outside_migration()))
                }
                Ok(_) => Err(diag(
                    f.span(),
                    format!("`{}` is not a function", f.name.text),
                )),
                Err(e) => Err(e.at(f.span())),
            },
            Privilege::Call(..) | Privilege::CallAt(_) | Privilege::Capability(..) => Ok(()),
        }
    }

    /// Resolve a relation and its constructor selection. Returns the span of the reference.
    fn relation_ref(&self, r: &RelationRef) -> R<Span> {
        let rel = self.relation_named(&r.relation)?;
        if let Some(sel) = &r.sel {
            self.relation_sel(rel, sel).map_err(|e| diag(r.span, e))?;
        }
        Ok(r.span)
    }

    fn relation_named(&self, q: &ast::QName) -> R<RelId> {
        match self.lookup_value(q) {
            Ok(ValueDef::Relation(rel)) => Ok(rel),
            Ok(_) => Err(diag(
                q.span(),
                format!("`{}` is not a relation", q.name.text),
            )),
            Err(e) => Err(e.at(q.span())),
        }
    }

    /// Returns the stored relation `q` names for the command `command`, refusing a temp relation.
    fn stored_relation_named(&self, q: &ast::QName, command: &str) -> R<RelId> {
        let rel = self.relation_named(q)?;
        if self.schema.temp_id(rel).is_some() {
            return Err(diag(
                q.span(),
                format!(
                    "`{command}` takes a stored relation; `{}` is a temp relation",
                    q.name.text
                ),
            ));
        }
        Ok(rel)
    }

    fn passphrase(&mut self, e: &ast::Expr) -> R<Tm> {
        let named = matches!(&e.kind, ast::ExprKind::Name(q) if q.module.is_none());
        let param = named
            && self
                .synth(e)
                .is_ok_and(|o| matches!(self.terms.kind(o.tm), Kind::Var(_)));
        if !param {
            return Err(diag(
                e.span,
                "the passphrase is a parameter of the text, never written in it",
            ));
        }
        Ok(self.check(e, &Ty::Base(Base::Text))?.tm)
    }

    fn role_stmt(&mut self, r: &RoleStmt) -> R<()> {
        match r {
            RoleStmt::Create(_) | RoleStmt::Drop(_) => Ok(()),
            RoleStmt::AlterPassword(_, e) => {
                if !matches!(&e.kind, ast::ExprKind::Name(q) if q.module.is_none()) {
                    return Err(diag(
                        e.span,
                        "the password is a parameter of the text, never written in it",
                    ));
                }
                self.check(e, &Ty::Base(Base::Text)).map(|_| ())
            }
        }
    }

    /// Returns a module the text reads that declares `name` as a relation, function, other value,
    /// type or constructor.
    fn declaring_module(&self, name: &str) -> Option<ModuleId> {
        self.vis.modules.iter().copied().find(|&m| {
            self.vis.value_in(self.schema, m, name).is_some()
                || self.vis.type_in(self.schema, m, name).is_some()
                || self
                    .vis
                    .types_of(self.schema, m)
                    .any(|(_, t)| self.schema.ty(t).ctor_index(name).is_some())
        })
    }

    /// Returns the row and key fields of a temp relation, `taken` holding the names of the temp
    /// relations declared before it.
    fn temp_decl(&self, t: &TempDecl, taken: &[String]) -> R<(TempRow, Vec<String>)> {
        if taken.contains(&t.name.text) {
            return Err(diag(
                t.name.span,
                format!("temp relation `{}` is declared twice", t.name.text),
            ));
        }
        if let Some(m) = self.declaring_module(&t.name.text) {
            return Err(diag(
                t.name.span,
                format!(
                    "module `{}` declares `{}`; a temp relation takes a name no module the text reads declares",
                    self.schema.module(m).name,
                    t.name.text
                ),
            ));
        }
        let ty = self.resolve_type(&t.ty, FnTypes::Refused(FN_RELATION))?;
        let (row, candidates): (TempRow, Vec<String>) = match &ty {
            Ty::Record(fs) => {
                let mut fields = fs.to_vec();
                if let ast::TypeKind::Record(written) = &t.ty.kind {
                    fields
                        .sort_by_key(|(name, _)| written.iter().position(|f| f.name.text == *name));
                }
                let names = fs.iter().map(|(n, _)| n.clone()).collect();
                (TempRow::Record(fields), names)
            }
            Ty::Data { def, args, .. }
                if matches!(self.schema.ty(*def).kind, TypeDefKind::Sum { .. }) =>
            {
                let d = self.schema.ty(*def);
                let own = match d.ctors() {
                    [only] => only.fields.as_slice(),
                    _ => &[],
                };
                let names = d
                    .header()
                    .iter()
                    .chain(own)
                    .map(|f| f.name.clone())
                    .collect();
                let row = TempRow::Declared {
                    def: *def,
                    args: args.clone(),
                };
                (row, names)
            }
            _ => {
                return Err(diag(
                    t.ty.span,
                    format!(
                        "a temp relation holds a declared sum or an anonymous record, found {}",
                        self.show(&ty)
                    ),
                ));
            }
        };
        let Some((fields, generate)) = &t.key else {
            if let Ty::Data { def, .. } = &ty
                && self.schema.ty(*def).ctors().len() > 1
            {
                return Err(diag(
                    t.span,
                    "a temp relation of a sum of several constructors declares its key",
                ));
            }
            return Ok((row, candidates));
        };
        let mut seen: Vec<&str> = Vec::new();
        for f in fields {
            if !candidates.contains(&f.text) {
                return Err(diag(
                    f.span,
                    format!(
                        "key field `{}` is not a field of {}, or not one every constructor has",
                        f.text,
                        self.show(&ty)
                    ),
                ));
            }
            if seen.contains(&f.text.as_str()) {
                return Err(diag(
                    f.span,
                    format!("key field `{}` is named twice", f.text),
                ));
            }
            seen.push(&f.text);
        }
        if let Some(g) = generate {
            if !matches!(g.text.as_str(), "sequence" | "uuidv7") {
                return Err(diag(
                    g.span,
                    format!(
                        "`{}` is not a key generator; use `sequence` or `uuidv7`",
                        g.text
                    ),
                ));
            }
            return Err(diag(
                g.span,
                "a generated key is one field of type `Key` of its own relation, and no type names a temp relation",
            ));
        }
        Ok((row, fields.iter().map(|f| f.text.clone()).collect()))
    }

    /// Returns the type of a key of the engine's relation with fixed id `id`.
    fn engine_key(&self, rel: EngineRel) -> Ty {
        let id = rel.id();
        let rel = self
            .schema
            .ids()
            .relation_of(id)
            .unwrap_or_else(|| panic!("the schema declares engine relation {id}"));
        Ty::Key {
            rel: RelRef::Declared(rel),
            ctors: KeyCtors::All,
        }
    }

    fn set_setting(&mut self, name: &ast::Ident, value: &ast::Expr) -> R<Command> {
        let def = self
            .schema
            .ids()
            .type_of(engine_type::SETTING)
            .expect("the schema declares `catalog::Setting`");
        let setting = self.schema.ty(def);
        let c = setting.ctor_index(&name.text).ok_or_else(|| {
            diag(
                name.span,
                format!("`{}` is not a constructor of `catalog::Setting`", name.text),
            )
        })?;
        let fields: Fields = setting.ctors()[c as usize]
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.ty.clone()))
            .collect();
        let value = self.check(value, &Ty::Record(fields))?.tm;
        Ok(Command::SetSetting { setting: c, value })
    }

    fn explained(&mut self, target: &ExplainTarget) -> R<Explained> {
        let statement = match target {
            ExplainTarget::Registered {
                bundle,
                query,
                args,
            } => return self.registered_call(bundle, query, args),
            ExplainTarget::Expr(e) => self.statement(e)?.tm,
            ExplainTarget::Write(w) => self.write(w)?,
            ExplainTarget::Transact(b) => self.transact(b, None)?.tm,
        };
        Ok(Explained::Statement(statement))
    }

    fn registered_call(
        &mut self,
        bundle: &BundleName,
        query: &ast::Ident,
        args: &CallArgs,
    ) -> R<Explained> {
        let params = self
            .bundles
            .params(bundle, &query.text)
            .map_err(|e| diag(bundle.span.to(query.span), e))?;
        let CallArgs::List(es) = args else {
            return Err(diag(
                query.span,
                "a registered query takes its arguments as a list",
            ));
        };
        let arity = match params {
            Params::Typed(ts) => ts.len(),
            Params::Pinned(n) => *n,
        };
        if es.len() != arity {
            return Err(diag(
                query.span,
                format!(
                    "`{}-{}::{}` takes {} argument{}, given {}",
                    bundle.family,
                    bundle.version,
                    query.text,
                    arity,
                    if arity == 1 { "" } else { "s" },
                    es.len()
                ),
            ));
        }
        let Params::Typed(params) = params else {
            return Ok(Explained::Pinned {
                bundle: bundle.clone(),
                query: query.text.clone(),
            });
        };
        let args = es
            .iter()
            .zip(params)
            .map(|(e, ty)| self.check(e, ty).map(|o| o.tm))
            .collect::<R<Vec<Tm>>>()?;
        let writes = (self.bundles.writing).contains(&QueryKey {
            bundle: BundleKey::of(&bundle.family, &bundle.version),
            name: query.text.clone(),
        });
        Ok(Explained::Registered {
            bundle: bundle.clone(),
            query: query.text.clone(),
            args,
            writes,
        })
    }

    /// Returns the position among `rel`'s indexes of the one whose fields are `fields` over `scope`.
    fn reindexed(
        &mut self,
        rel: RelId,
        fields: &[ast::Expr],
        scope: &CtorScope,
        span: Span,
    ) -> R<usize> {
        let sel = match scope {
            CtorScope::One(c) => CtorSel::One(c.clone()),
            CtorScope::Many(cs) => CtorSel::Many(cs.clone()),
        };
        let schema = self.schema;
        let r = schema.relation(rel);
        let none = || {
            diag(
                span,
                format!(
                    "`{}` declares no index or unique with these fields in this constructor set",
                    r.name
                ),
            )
        };
        let set = self.relation_sel(rel, &sel).map_err(|_| none())?;
        let normal = |s: Option<CtorSet>| s.and_then(|s| schema.normalize_ctors(r.elem_def, s));
        let want = normal(Some(set.clone()));
        let ctx = std::mem::replace(&mut self.ctx, Context::Schema);
        let found = self.declared_position(rel, Some(set), fields, |ix| {
            ix.fields.len() == fields.len() && normal(ix.scope.clone()) == want
        });
        self.ctx = ctx;
        found.ok().flatten().ok_or_else(none)
    }

    /// Returns the position among `rel`'s indexes of the one index whose fields are `fields`.
    fn reindexed_by_fields(&mut self, rel: RelId, fields: &[ast::Expr], span: Span) -> R<usize> {
        let schema = self.schema;
        let r = schema.relation(rel);
        let ctx = std::mem::replace(&mut self.ctx, Context::Schema);
        let mut found = Vec::new();
        for (i, ix) in r.indexes.iter().enumerate() {
            if ix.fields.len() != fields.len() {
                continue;
            }
            if let Ok(ours) = self.index_terms(rel, ix.scope.clone(), fields)
                && self.declared_index(rel, i, &ours)
            {
                found.push(i);
            }
        }
        self.ctx = ctx;
        match found.as_slice() {
            [i] => Ok(*i),
            [] => Err(diag(
                span,
                format!("`{}` declares no index or unique with these fields", r.name),
            )),
            _ => Err(diag(
                span,
                format!(
                    "`{}` declares several indexes with these fields; `in` names the constructor set of one",
                    r.name
                ),
            )),
        }
    }

    /// Check `fields` at `scope`. Returns the position of the first index of `rel` that `candidate`
    /// admits and whose fields check to the same terms as `fields`.
    fn declared_position(
        &mut self,
        rel: RelId,
        scope: Option<CtorSet>,
        fields: &[ast::Expr],
        candidate: impl Fn(&schema::IndexDef) -> bool,
    ) -> R<Option<usize>> {
        self.index_terms(rel, scope, fields)?;
        for (i, ix) in self.schema.relation(rel).indexes.iter().enumerate() {
            if candidate(ix) {
                let ours = self.index_terms(rel, ix.scope.clone(), fields)?;
                if self.declared_index(rel, i, &ours) {
                    return Ok(Some(i));
                }
            }
        }
        Ok(None)
    }

    fn index_terms(
        &mut self,
        rel: RelId,
        scope: Option<CtorSet>,
        fields: &[ast::Expr],
    ) -> R<Vec<IndexField>> {
        fields
            .iter()
            .map(|e| {
                let row = &self.schema.relation(rel).elem;
                Ok(self.index_field(row, Some(rel), scope.clone(), e)?.0)
            })
            .collect()
    }

    /// Returns whether `fields`, checked in this text, are the fields of `rel`'s `i`-th index.
    fn declared_index(&self, rel: RelId, i: usize, fields: &[IndexField]) -> bool {
        let program = self
            .program
            .expect("ad hoc text is checked against the program of its schema");
        fields.iter().enumerate().all(|(k, f)| {
            program
                .index_fields
                .get(&IndexFieldAt {
                    of: rel,
                    index: i,
                    field: k,
                })
                .is_some_and(|d| {
                    d.path == f.path && alpha_equal(&self.terms, f.value, &program.terms, d.value)
                })
        })
    }

    fn command(&mut self, c: &ast::Command, span: Span) -> R<Command> {
        let key = |c: &mut Self, e: &ast::Expr, id: EngineRel| -> R<Tm> {
            let ty = c.engine_key(id);
            c.check(e, &ty).map(|o| o.tm)
        };
        Ok(match c {
            ast::Command::Explain { analyze, target } => Command::Explain {
                analyze: *analyze,
                target: self.explained(target)?,
            },
            ast::Command::PinPlan(e) => Command::PinPlan(key(self, e, engine_rel::PLANS)?),
            ast::Command::UnpinPlan(e) => Command::UnpinPlan(key(self, e, engine_rel::PLANS)?),
            ast::Command::CancelCall(e) => Command::CancelCall(key(self, e, engine_rel::CALLS)?),
            ast::Command::TerminateSession(e) => {
                Command::TerminateSession(key(self, e, engine_rel::SESSIONS)?)
            }
            ast::Command::SetSetting(name, value) => self.set_setting(name, value)?,
            ast::Command::Vacuum(r) => Command::Vacuum(self.stored_relation_named(r, "vacuum")?),
            ast::Command::Verify(r) => Command::Verify(match r {
                Some(r) => Some(self.relation_named(r)?),
                None => None,
            }),
            ast::Command::Reindex {
                relation,
                index,
                online,
            } => {
                let rel = self.stored_relation_named(relation, "reindex")?;
                let index = match index {
                    Some((fields, Some(scope))) => Some(self.reindexed(rel, fields, scope, span)?),
                    Some((fields, None)) => Some(self.reindexed_by_fields(rel, fields, span)?),
                    None => None,
                };
                Command::Reindex {
                    relation: rel,
                    index,
                    online: online.unwrap_or(true),
                }
            }
            ast::Command::Export {
                source,
                path,
                sums_text,
            } => {
                let o = self.synth(source)?;
                if self.elem_ty(&o.ty).is_none() {
                    return Err(diag(
                        source.span,
                        format!("`export` takes a set, found {}", self.show(&o.ty)),
                    ));
                }
                Command::Export {
                    source: o.tm,
                    path: path.clone(),
                    sums_text: *sums_text,
                }
            }
            ast::Command::ArchiveAudit { through, path } => Command::ArchiveAudit {
                through: self.check(through, &Ty::Base(Base::I64))?.tm,
                path: path.clone(),
            },
            ast::Command::Dump { path, encrypt } => Command::Dump {
                path: path.clone(),
                encrypt: match encrypt {
                    Some(k) => Some(self.passphrase(k)?),
                    None => None,
                },
            },
            ast::Command::Restore {
                from,
                to,
                decrypt,
                point,
            } => Command::Restore {
                from: from.clone(),
                to: to.clone(),
                decrypt: match decrypt {
                    Some(k) => Some(self.passphrase(k)?),
                    None => None,
                },
                point: match point {
                    Some(p) => Some(self.restore_point(p)?),
                    None => None,
                },
            },
            ast::Command::Compact(path) => Command::Compact(path.clone()),
            ast::Command::FinalizeUpgrade => Command::FinalizeUpgrade,
            ast::Command::RetireBundle(b) => Command::RetireBundle(b.clone()),
            ast::Command::SupersedeBundle(b, by) => Command::SupersedeBundle(b.clone(), by.clone()),
            ast::Command::RegisterBundle(f) => Command::RegisterBundle(f.clone()),
            ast::Command::ApplyMigrations(fs) => Command::ApplyMigrations(fs.clone()),
            ast::Command::PrintSchema => Command::PrintSchema,
            ast::Command::LedgerDigest => Command::LedgerDigest,
            ast::Command::RotateKek(uri) => Command::RotateKek(uri.clone()),
            ast::Command::RotateDek => Command::RotateDek,
            ast::Command::DestroyDek(n) => Command::DestroyDek(*n),
            ast::Command::Backup { path, incremental } => Command::Backup {
                path: path.clone(),
                incremental: *incremental,
            },
        })
    }

    fn restore_point(&mut self, p: &ast::RestorePoint) -> R<RestorePoint> {
        Ok(match p {
            ast::RestorePoint::BeforeVersion(v) => RestorePoint::BeforeVersion(*v),
            ast::RestorePoint::AtInstant(e) => {
                RestorePoint::AtInstant(self.check(e, &Ty::Base(Base::Instant))?.tm)
            }
            ast::RestorePoint::AtPosition(e) => {
                let position = Ty::Data {
                    def: self.schema.prelude().position(),
                    args: Vec::new(),
                    ctors: None,
                };
                RestorePoint::AtPosition(self.check(e, &position)?.tm)
            }
        })
    }
}

/// Returns `schema` with the temp relations of `items` added, and the relation each temp
/// declaration declares, in order, or `None` when the text declares none. A declaration that is
/// refused adds its diagnostic to `diags` and declares nothing.
pub(super) fn temp_relations(
    schema: &Committed,
    vis: &Visible,
    items: &[AdhocItem],
    diags: &mut Vec<Diag>,
) -> Option<(Committed, Vec<Option<RelId>>)> {
    let decls: Vec<&TempDecl> = items
        .iter()
        .filter_map(|i| match i {
            AdhocItem::Temp(t) => Some(t),
            _ => None,
        })
        .collect();
    if decls.is_empty() {
        return None;
    }
    let mut taken: Vec<String> = schema
        .relations
        .iter()
        .enumerate()
        .filter(|&(r, _)| schema.temp_id(RelId(r as u32)).is_some())
        .map(|(_, d)| d.name.clone())
        .collect();
    let mut temps = Vec::new();
    let mut checked = Vec::new();
    for t in decls {
        let c = Checker::of_adhoc(schema, vis.clone());
        let (row, key) = match c.temp_decl(t, &taken) {
            Ok(x) => x,
            Err(d) => {
                diags.push(d);
                checked.push(false);
                continue;
            }
        };
        temps.push(Temp::new(t, row, key));
        taken.push(t.name.text.clone());
        checked.push(true);
    }
    let (out, rels) = schema.with_temps(&temps);
    let mut rels = rels.into_iter();
    let declared = checked
        .into_iter()
        .map(|ok| if ok { rels.next() } else { None })
        .collect();
    Some((out, declared))
}

/// Type checks ad hoc text, its free names typed by `params`, against `c`, its `explain` of a
/// registered call against `bundles`, its names finding only what `scope` holds when given,
/// `pasts` typing its `at` blocks pinned at an earlier version. With `record`, appends the schema
/// objects the text names, as [`schema_refs`] reports them, those of items before a refused one
/// included.
pub(crate) fn adhoc_in(
    c: &Compiled<impl AsCommitted>,
    scope: Option<&schema::Scope>,
    pasts: &dyn Pasts,
    items: &[AdhocItem],
    params: &BTreeMap<String, Ty>,
    bundles: &Bundles,
    record: Option<&mut Vec<(Span, Ref)>>,
) -> Result<Adhoc, Vec<Diag>> {
    let schema = c.committed();
    let mut diags = Vec::new();
    let vis = Visible::all(schema).scoped(scope.cloned());
    let temps = temp_relations(schema, &vis, items, &mut diags);
    let (checked, declared) = match &temps {
        Some((s, d)) => (c.sharing(s), d.clone()),
        None => (c.sharing(schema), Vec::new()),
    };
    let text = Text {
        scope,
        items,
        params,
        bundles,
        late_writer: None,
        kind: RootKind::Adhoc,
        pasts,
    };
    let mut adhoc = checked_items(&checked, &text, declared, diags, record)?;
    adhoc.temps = temps.map(|(s, _)| s);
    Ok(adhoc)
}

/// Type checks the write of a migration's `script` against `c`, the schema the operators before
/// it produce, as [`adhoc_in`] does.
pub(crate) fn script(
    c: &Compiled<impl AsSchema>,
    write: &ast::Write,
    record: Option<&mut Vec<(Span, Ref)>>,
) -> Result<Adhoc, Vec<Diag>> {
    let text = Text {
        scope: None,
        items: &[AdhocItem::Write(Box::new(write.clone()))],
        params: &BTreeMap::new(),
        bundles: &NO_BUNDLES,
        late_writer: Some("script"),
        kind: RootKind::Script,
        pasts: &NotYet::SCRIPT,
    };
    checked_items(c, &text, Vec::new(), Vec::new(), record)
}

/// Ad hoc text and what it is checked with.
struct Text<'a> {
    scope: Option<&'a schema::Scope>,
    items: &'a [AdhocItem],
    params: &'a BTreeMap<String, Ty>,
    bundles: &'a Bundles,
    late_writer: Option<&'static str>,
    kind: RootKind,
    pasts: &'a dyn Pasts,
}

/// Returns `text` checked against `c`, each relation of `declared` hidden until its declaration,
/// failing with `diags` and every diagnostic of its items.
fn checked_items(
    c: &Compiled<impl AsSchema>,
    text: &Text<'_>,
    declared: Vec<Option<RelId>>,
    mut diags: Vec<Diag>,
    record: Option<&mut Vec<(Span, Ref)>>,
) -> Result<Adhoc, Vec<Diag>> {
    let Text {
        scope,
        items,
        params,
        bundles,
        late_writer,
        kind,
        pasts,
    } = *text;
    let vis = Visible::all(c.schema()).scoped(scope.cloned());
    let hidden = declared.iter().flatten().copied().collect();
    let mut c = Checker::of_program(c, vis, Context::Adhoc, bundles, late_writer, hidden);
    c.pasts = pasts;
    for (name, ty) in params {
        let v = c.terms.var(name, ty.clone());
        c.params.insert(name.clone(), (v, ty.clone()));
    }
    let mut declared = declared.into_iter();
    let mut out = Vec::new();
    let mut commands = Vec::new();
    for item in items {
        if let AdhocItem::Temp(_) = item {
            if let Some(Some(r)) = declared.next() {
                c.hidden.remove(&r);
            }
            continue;
        }
        match c.adhoc_item(item) {
            Ok(Checked::Statement(tm)) => out.push(tm),
            Ok(Checked::Command(command, span)) => commands.push(AdhocCommand {
                at: out.len(),
                command,
                span,
            }),
            Ok(Checked::Nothing) => {}
            Err(d) => {
                let spent = d.kind == DiagKind::Spent;
                diags.push(d);
                if spent {
                    break;
                }
            }
        }
    }
    if let Some(out) = record {
        out.extend(c.refs.take_checked());
    }
    if !diags.is_empty() {
        return Err(diags);
    }
    Ok(Adhoc {
        params: c.params.iter().map(|(n, (v, _))| (n.clone(), *v)).collect(),
        terms: c.terms,
        items: out,
        commands,
        temps: None,
        kind,
    })
}
