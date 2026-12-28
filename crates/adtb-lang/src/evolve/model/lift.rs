use std::collections::BTreeMap;

use super::defaults::Defaults;
use super::indexes::{Clauses, Elem, Part};
use super::run::rule_keys;
use super::slots::{Found, implied_key, type_slots};
use super::*;
use crate::ast::{self, Decl as AstDecl, RelationClause};
use crate::canon::Names;
use crate::ids::Slot;
use crate::schema::{CtorRef, Schema, ValueDef};
use crate::span::{FileId, Span};
use crate::types::*;

/// Returns the model of `src`, each object taking the id `src` gives it: the one `src` holds, or
/// every declaration lifted.
pub(super) fn source(src: &Source) -> Result<Model, String> {
    let Some(held) = &src.lifted else {
        return lifted(src);
    };
    let held = Model {
        decls: held.decls.clone(),
        types: held.types.clone(),
        ctors: held.ctors.clone(),
        fields: held.fields.clone(),
        relations: held.relations.clone(),
        sets: held.sets.clone(),
        functions: held.functions.clone(),
        denials: held.denials.clone(),
        stores: held.stores.clone(),
        rules: held.rules.clone(),
        last: held.last.clone(),
        ..outside(src)
    };
    #[cfg(any(test, feature = "testing"))]
    if crate::sampled::LIFTED.due() {
        let shown = |m: &Model| {
            let maps = (&m.types, &m.ctors, &m.fields, &m.relations, &m.sets);
            format!(
                "{:?} {maps:?} {:?}",
                m.decls,
                (&m.functions, &m.denials, &m.stores, &m.rules)
            )
        };
        let whole =
            crate::limit::uncharged(|| lifted(src)).expect("a source that holds its model lifts");
        assert_eq!(
            shown(&whole),
            shown(&held),
            "a source's model is every declaration lifted"
        );
    }
    Ok(held)
}

/// Returns the model of what `src` holds beside its declarations.
fn outside(src: &Source) -> Model {
    Model {
        modules: src.modules.clone(),
        installed: src.installed.clone(),
        states: Arc::new(
            (src.states.iter())
                .map(|(&(r, c), &s)| {
                    let at = CtorOf {
                        relation: r.raw(),
                        ctor: c.raw(),
                    };
                    (at, s)
                })
                .collect(),
        ),
        value_states: Arc::new(
            (src.value_states.iter())
                .map(|(&c, &s)| (c.raw(), s))
                .collect(),
        ),
        grants: src.grants.clone(),
        next: src.next.clone(),
        version: src.version,
        log: Arc::new(src.log.iter().map(LogM::of).collect()),
        logged: Arc::new(src.log.clone()),
        packages: Arc::new(src.packages.clone()),
        parsed: src.parsed.clone(),
        ..Model::default()
    }
}

fn lifted(src: &Source) -> Result<Model, String> {
    let show = |ds: Vec<crate::span::FileDiag>| {
        ds.into_iter()
            .map(|d| d.diag.message)
            .collect::<Vec<_>>()
            .join("; ")
    };
    let schema = src.schema().map_err(show)?;
    let names = src.names().map_err(show)?;
    let files = src.files().map_err(show)?;
    let mut m = outside(src);
    for (file, sf) in &files {
        let text = src.file_text(*file);
        for d in &sf.decls {
            let at = Lifting::new(
                &schema,
                *file,
                &text,
                &names[file.get() as usize],
                &[],
                &sf.module.text,
            );
            at.decl(&mut m, d)?;
        }
    }
    m.rules = Arc::new(
        rule_keys(&schema, &files, &|_| true)
            .ok_or("a constraint the schema generates has no id")?,
    );
    Ok(m)
}

impl Model {
    /// Returns the model [`source`] gives of the source this model is, from `start`, one it gave, by
    /// lifting what changed since. Returns `None` when an object of `start` is gone or was renamed.
    pub(super) fn lifted_after(&self, start: &Model) -> Option<Model> {
        let touched = self.touched(start)?;
        let held = self.decls.iter().zip(&start.decls).all(|(a, b)| a == b);
        let mut again = touched.iter().take_while(|&&i| i < start.decls.len());
        let kept = |&i: &usize| start.printed_at(i) == self.printed_at(i);
        (held && again.all(kept)).then_some(())?;
        let (built, _) = self.built(&[], &[]).ok()?;
        let mut m = Model {
            naming: Arc::default(),
            last: extend::LastBuild::default(),
            ..self.clone()
        };
        for &i in &touched {
            if let Item::Relation(r) = m.decls[i].item {
                m.relations.remove(&r);
            }
            m.relift_at(&built, i, &[]).ok()?;
        }
        let stale = |id: &u64| !built.schema().ids().is_rule(*id);
        if m.rules.values().any(stale) {
            Arc::make_mut(&mut m.rules).retain(|_, id| !stale(id));
        }
        m.last.hold(&m, &[], &built);
        Some(m)
    }
}

/// One declaration being lifted from a built schema whose ids are the model's.
pub(super) struct Lifting<'a> {
    schema: &'a Schema,
    file: FileId,
    /// The file's text, module header included.
    text: &'a str,
    names: &'a Names,
    /// Each name of a relation variable an operator of the migration being applied adds, by the
    /// operator.
    ahead: &'a [(std::ops::Range<usize>, Adder)],
    module: &'a str,
    /// Each range of the text a piece of a term copying the migration's text prints.
    fine: &'a [Fine],
}

fn missing(what: &str) -> String {
    format!("the built schema holds no id for {what}")
}

impl<'a> Lifting<'a> {
    pub(super) fn new(
        schema: &'a Schema,
        file: FileId,
        text: &'a str,
        names: &'a Names,
        ahead: &'a [(std::ops::Range<usize>, Adder)],
        module: &'a str,
    ) -> Lifting<'a> {
        Lifting {
            schema,
            file,
            text,
            names,
            ahead,
            module,
            fine: &[],
        }
    }

    /// Returns the lifting giving each piece the range of the migration's text `fine` gives it.
    pub(super) fn copying(self, fine: &'a [Fine]) -> Lifting<'a> {
        Lifting { fine, ..self }
    }

    /// Returns the name of the migration's text a piece printing `name` copies.
    fn from(&self, name: &ast::Ident) -> Option<std::ops::Range<usize>> {
        term::fine_at(self.fine, &name.span.range(), false)
    }

    fn term(&self, span: Span) -> Term {
        Term::lift(self.text, span.range(), self.names, self.ahead, self.fine)
    }

    /// Returns whether the token before `span` is `(`.
    fn after_paren(&self, span: Span) -> bool {
        let (toks, _) = crate::lex::lex(&self.text[..span.start as usize]);
        toks.iter()
            .rev()
            .find(|t| t.tok != crate::lex::Tok::Eof)
            .is_some_and(|t| t.tok == crate::lex::Tok::LParen)
    }

    fn id(&self, slot: Slot) -> Result<u64, String> {
        let ids = self.schema.ids();
        let id = match &slot {
            Slot::Type(t) => ids.type_id(*t).map(u64::from),
            Slot::Ctor(c) => ids.ctor_id(*c).map(u64::from),
            Slot::Relation(r) => ids.relation_id(*r).map(u64::from),
            Slot::Field(f) => ids.field_id(*f).map(u64::from),
            Slot::Set(r, n) => ids.set_id(*r, n).map(u64::from),
            Slot::Key(r) => ids.key_id(*r).map(u64::from),
            Slot::Index(r, at) => ids.index_id(*r, *at).map(u64::from),
            Slot::Generated(r) => ids.generated_id(*r).map(u64::from),
            Slot::Computed(r, at) => ids.computed_id(*r, *at).map(u64::from),
            Slot::Function(f) => ids.function_id(*f).map(u64::from),
            Slot::Aggregate(a) => ids.aggregate_id(*a).map(u64::from),
            Slot::Constraint(c) => ids.constraint_id(ConstraintIdx::at(*c)).map(u64::from),
            Slot::Check(c) => ids.check_id(CheckIdx::at(*c)).map(u64::from),
            Slot::View(f) => ids.view_id(*f).map(u64::from),
            Slot::ViewKey(f) => ids.view_key_id(*f).map(u64::from),
            Slot::ViewType(f) => ids.view_type_id(*f).map(u64::from),
            Slot::ViewCtor(f) => ids.view_ctor_id(*f).map(u64::from),
            Slot::ViewField(f, n) => ids.view_field_id(*f, n).map(u64::from),
            Slot::Implied(r, f) => ids.implied_id(*r, *f).map(u64::from),
            Slot::Rule(r) => ids.rule_id(*r).map(u64::from),
            Slot::Default(..) | Slot::ViewIndex(..) => None,
        };
        id.ok_or_else(|| missing(&format!("{slot:?}")))
    }

    /// Add declaration `d` to `m`, after its others.
    pub(super) fn decl(&self, m: &mut Model, d: &AstDecl) -> Result<(), String> {
        let mut outside = crate::canon::declared(d);
        match d {
            AstDecl::Set(s) => outside.push(s.relation.span),
            AstDecl::Store(s) => outside.push(s.operand_span()),
            _ => {}
        }
        for s in outside {
            if let Some(from) = term::fine_at(self.fine, &s.range(), true) {
                Arc::make_mut(&mut m.naming).declare(from, self.names, s.range());
            }
        }
        let found = Found::new(self.schema, self.file);
        let item = match d {
            AstDecl::Type(t) => Item::Type(self.ty(m, &found, t)?),
            AstDecl::Relation(r) => Item::Relation(self.relation(m, &found, r)?),
            AstDecl::Set(s) => Item::Set(self.set(m, s)?),
            AstDecl::Fn(f) => {
                let id = self.id(Slot::Function(
                    found.function().ok_or_else(|| missing("a function"))?,
                ))?;
                m.functions.insert(id, self.body(&f.name, f.span));
                Item::Fn(id)
            }
            AstDecl::Aggregate(a) => {
                let id = self.id(Slot::Aggregate(
                    found.aggregate().ok_or_else(|| missing("an aggregate"))?,
                ))?;
                m.functions.insert(id, self.body(&a.name, a.span));
                Item::Aggregate(id)
            }
            AstDecl::Constraint(c) => {
                let id = self.id(Slot::Constraint(
                    found.constraint().ok_or_else(|| missing("a constraint"))?,
                ))?;
                m.denials.insert(id, self.body(&c.name, c.span));
                Item::Constraint(id)
            }
            AstDecl::Check(c) => {
                let id = self.id(Slot::Check(
                    found.check().ok_or_else(|| missing("a check"))?,
                ))?;
                m.denials.insert(id, self.body(&c.name, c.span));
                Item::Check(id)
            }
            AstDecl::Store(s) => Item::Store(self.store(m, s)?),
        };
        m.decls.push(Arc::new(Decl {
            module: self.module.to_string(),
            item,
        }));
        Ok(())
    }

    pub(super) fn body(&self, name: &ast::Ident, span: Span) -> Body {
        Body {
            name: name.text.clone(),
            rest: self.term(Span::new(name.span.end as usize, span.end as usize)),
        }
    }

    fn ty(&self, m: &mut Model, found: &Found, t: &ast::TypeDecl) -> Result<u64, String> {
        let def = found.ty().ok_or_else(|| missing("a type"))?;
        let ids = type_slots(self.schema, def)
            .into_iter()
            .map(|s| self.id(s))
            .collect::<Result<Vec<u64>, String>>()?;
        let ty = ids[0];
        let n_ctors = self.schema.ty(def).ctor_refs().count();
        let ctor_ids = &ids[1..=n_ctors];
        let mut field_ids = ids[1 + n_ctors..].iter().copied();
        let mut fields = |owner: u64, fs: &[ast::FieldType], m: &mut Model| {
            let mut out = Vec::new();
            for f in fs {
                let id = field_ids.next().ok_or_else(|| missing("a field"))?;
                m.fields.insert(
                    id,
                    FieldM {
                        owner,
                        name: f.name.text.clone(),
                        ty: self.term(f.ty.span),
                        action: f.on_delete.as_ref().map(|a| self.term(a.span)),
                    },
                );
                out.push(id);
            }
            Ok::<_, String>(out)
        };
        let header = match &t.header {
            Some(h) => Some(fields(ty, h, m)?),
            None => None,
        };
        let body = match &t.body {
            ast::TypeBody::New(base, domain) => {
                m.ctors.insert(
                    ctor_ids[0],
                    CtorM {
                        ty,
                        name: t.name.text.clone(),
                        fields: None,
                    },
                );
                TypeBody::New {
                    ctor: ctor_ids[0],
                    base: self.term(base.span),
                    domain: domain.as_ref().map(|e| self.term(e.span)),
                }
            }
            ast::TypeBody::Record(fs) => {
                let own = fields(ctor_ids[0], fs, m)?;
                m.ctors.insert(
                    ctor_ids[0],
                    CtorM {
                        ty,
                        name: t.name.text.clone(),
                        fields: Some(own),
                    },
                );
                TypeBody::Record { ctor: ctor_ids[0] }
            }
            ast::TypeBody::Ctors(cs) => {
                for (c, &id) in cs.iter().zip(ctor_ids) {
                    let own = match &c.record {
                        Some(fs) => Some(fields(id, fs, m)?),
                        None => None,
                    };
                    m.ctors.insert(
                        id,
                        CtorM {
                            ty,
                            name: c.name.text.clone(),
                            fields: own,
                        },
                    );
                }
                TypeBody::Ctors(ctor_ids.to_vec())
            }
        };
        m.types.insert(
            ty,
            TypeM {
                name: t.name.text.clone(),
                params: t.params.iter().map(|p| p.text.clone()).collect(),
                ordered: t.ordered,
                header,
                body,
            },
        );
        Ok(ty)
    }

    /// Returns a name of the fields `name` of type `def` reaches: the header's, else that field
    /// of constructor `ctor`, else of each constructor.
    fn field_name(&self, def: TypeId, ctor: Option<CtorRef>, name: &ast::Ident) -> Term {
        let td = self.schema.ty(def);
        let refs: Vec<_> = match td.field(None, &name.text) {
            Some(f) => vec![f],
            None => td
                .ctor_refs()
                .filter(|c| ctor.is_none_or(|k| k == *c))
                .filter_map(|c| td.field(Some(c), &name.text))
                .collect(),
        };
        let ids: Vec<Obj> = refs
            .into_iter()
            .filter_map(|f| self.schema.ids().field_id(f))
            .map(|f| Space::Field.obj(f.raw()))
            .collect();
        Term::names(ids, &name.text).copying(self.from(name))
    }

    /// Returns a name of the constructor or named set `name` of relation `rel`.
    fn scope_name(&self, rel: RelId, name: &ast::Ident) -> Term {
        match self.scope_part(rel, name) {
            Ok(Part::Held { obj, .. }) => Term::name(obj, &name.text).copying(self.from(name)),
            _ => Term::text(&name.text),
        }
    }

    /// Returns the part naming the constructor or named set `name` of relation `rel`.
    fn scope_part(&self, rel: RelId, name: &ast::Ident) -> Result<Part, String> {
        let ids = self.schema.ids();
        if let Some(s) = ids.set_id(rel, &name.text) {
            return Ok(Part::held(Space::Set.obj(s.raw()), &name.text).copying(self.from(name)));
        }
        let td = self.schema.ty(self.schema.relation(rel).elem_def);
        let found = td
            .ctor_refs()
            .find(|&c| td.ctor_def(c).name == name.text)
            .and_then(|c| ids.ctor_id(c))
            .ok_or_else(|| missing("a constructor or named set of a scope"))?;
        Ok(Part::held(Space::Shared.obj(found.raw()), &name.text).copying(self.from(name)))
    }

    fn relation(&self, m: &mut Model, found: &Found, r: &ast::RelationDecl) -> Result<u64, String> {
        let rel = found
            .relation()
            .ok_or_else(|| missing("a relation variable"))?;
        let id = self.id(Slot::Relation(rel))?;
        let def = self.schema.relation(rel).elem_def;
        let mut clauses = Clauses::new();
        let mut fills = Vec::new();
        let (mut ix, mut cx) = (0, 0);
        for c in &r.clauses {
            match c {
                RelationClause::Key(fs, generate) => clauses.push_key(
                    Some(self.id(Slot::Key(rel))?),
                    fs.iter().map(|f| self.field_name(def, None, f)).collect(),
                    self.after_paren(fs[0].span),
                    match generate {
                        Some(g) => Some((g.text.clone(), Some(self.id(Slot::Generated(rel))?))),
                        None => None,
                    },
                ),
                RelationClause::Volatile => clauses.push_volatile(),
                RelationClause::Unique(fields, scope, _)
                | RelationClause::Index { fields, scope, .. } => {
                    let kind = match c {
                        RelationClause::Unique(..) => IndexKind::Unique,
                        RelationClause::Index { interval: true, .. } => IndexKind::Interval,
                        _ => IndexKind::Plain,
                    };
                    let id = self
                        .schema
                        .ids()
                        .index_id(rel, ix)
                        .ok_or_else(|| missing("an index"))?
                        .raw();
                    let parts = match scope {
                        None => None,
                        Some(ast::CtorScope::One(c)) => Some(vec![self.scope_part(rel, c)?]),
                        Some(ast::CtorScope::Many(cs)) => Some(
                            cs.iter()
                                .map(|c| self.scope_part(rel, c))
                                .collect::<Result<_, _>>()?,
                        ),
                    };
                    clauses.lifted(
                        id,
                        kind,
                        fields
                            .iter()
                            .map(|e| Elem::lift(self.term(e.span), e))
                            .collect(),
                        parts,
                    );
                    ix += 1;
                }
                RelationClause::Default { ctor, field, value } => {
                    let td = self.schema.ty(def);
                    let was = m.relations.get(&id).map(|r| &r.defaults);
                    for f in td.default_fields(ctor.as_ref().map(|c| c.text.as_str()), &field.text)
                    {
                        let ids = self.schema.ids();
                        let (Some(fid), Some(did)) = (ids.field_id(f), ids.default_id(rel, f))
                        else {
                            return Err(missing("a default"));
                        };
                        let held = was.and_then(|d| d.held(fid.raw()));
                        let value = match value {
                            ast::DefaultValue::Generate(g) => {
                                Term::text(&format!("generate {}", g.text))
                            }
                            ast::DefaultValue::Expr(e) => {
                                // A held value prints as the text at `e.span`.
                                let own = held.map(|(t, _)| t.fine(m, e.span.start as usize));
                                let fine = own.as_deref().unwrap_or(self.fine);
                                Term::lift(self.text, e.span.range(), self.names, self.ahead, fine)
                            }
                        };
                        let from = match held {
                            Some((_, from)) => from.clone(),
                            None => [ctor.as_ref().and_then(|c| self.from(c)), self.from(field)],
                        };
                        fills.push((fid.raw(), did.raw(), value, from));
                    }
                }
                RelationClause::Computed(n, ty, e) => {
                    clauses.push_computed(
                        Some(self.id(Slot::Computed(rel, cx))?),
                        n.text.clone(),
                        self.term(ty.span),
                        self.term(e.span),
                    );
                    cx += 1;
                }
            }
        }
        let mut implied = BTreeMap::new();
        for i in self.schema.implied_indexes(rel) {
            let f = i.field_ref();
            if let (Some(key), Ok(index)) = (
                implied_key(self.schema, &i, |f| {
                    self.schema.ids().field_id(*f).map(u64::from)
                }),
                self.id(Slot::Implied(rel, f)),
            ) {
                implied.insert(key, index);
            }
        }
        let mut lifted = RelM {
            name: r.name.name.text.clone(),
            ty: self.term(r.ty.span),
            clauses,
            defaults: Defaults::lifted(fills)?,
            implied,
        };
        if let Some(was) = m.relations.get(&id) {
            lifted.keep_gone_scopes(was);
        }
        m.relations.insert(id, lifted);
        Ok(id)
    }

    fn value(&self, name: &str) -> Option<ValueDef> {
        let mid = self.schema.module_named(self.module)?;
        self.schema.module(mid).values.get(name).copied()
    }

    fn set(&self, m: &mut Model, s: &ast::SetDecl) -> Result<u64, String> {
        let Some(ValueDef::Relation(rel)) = self.value(&s.relation.text) else {
            return Err(missing("a named set's relation variable"));
        };
        let id = self.id(Slot::Set(rel, s.name.text.clone()))?;
        let relation = self.id(Slot::Relation(rel))?;
        m.sets.insert(
            id,
            SetM {
                relation,
                name: s.name.text.clone(),
                members: s.members.iter().map(|c| self.scope_name(rel, c)).collect(),
            },
        );
        Ok(id)
    }

    fn store(&self, m: &mut Model, s: &ast::StoreDecl) -> Result<u64, String> {
        let Some(ValueDef::Function(f)) = self.value(&s.function()?.text) else {
            return Err(missing("a stored view's function"));
        };
        let view = self.id(Slot::View(f))?;
        let function = self.id(Slot::Function(f))?;
        let ids = self.schema.ids();
        let mut held = BTreeMap::new();
        if let Some(k) = ids.view_key_id(f) {
            held.insert(ViewSlot::Key, k.raw());
        }
        if let Some(t) = ids.view_type_id(f) {
            held.insert(ViewSlot::Type, t.raw());
        }
        if let Some(c) = ids.view_ctor_id(f) {
            held.insert(ViewSlot::Ctor, c.raw());
        }
        if let Ty::Set(elem) = &self.schema.function(f).result
            && let Ty::Record(fs) = &**elem
        {
            for (name, _) in fs {
                if let Some(x) = ids.view_field_id(f, name) {
                    held.insert(ViewSlot::Field(name.clone()), x.raw());
                }
            }
        }
        let n = s
            .clauses
            .iter()
            .filter(|c| matches!(c, RelationClause::Unique(..) | RelationClause::Index { .. }))
            .count();
        for k in 0..n {
            if let Some(x) = ids.view_index_id(f, k) {
                held.insert(ViewSlot::Index(k), x.raw());
            }
        }
        m.stores.insert(
            view,
            StoreM {
                function,
                written: s.written(),
                rest: self.term(Span::new(
                    s.operand_span().end as usize,
                    s.span.end as usize,
                )),
                ids: held,
            },
        );
        Ok(view)
    }
}
