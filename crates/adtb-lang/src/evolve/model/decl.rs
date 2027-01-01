use super::lift::Lifting;
use super::op::{
    Fail, Kind, Res, StateKey, broken, refuse, refuse_at, refuse_diag, refuse_each, unchecked,
};
use super::run::{Built, Late, Run, unbuilt};
use super::slots::Found;
use super::*;
use crate::ast;
use crate::check;
use crate::elab::FileRef;
use crate::evolve::{
    Clause, Resolved, ResolvedBody, ResolvedCtor, ResolvedField, SourceDecl, Target, mentions_def,
    mentions_rel,
};
use crate::ids::{CatCtorId, CatFieldId, CatRelId, CatTypeId};
use crate::norm;
use crate::schema::{self, CtorRef, PRELUDE, Stage, named_ids};
use crate::span::{FileDiag, FileId, Span};

impl Model {
    /// Refuse a module named `m` added: a built-in module's name, or one taken.
    pub(super) fn reserved(&self, m: &ast::Ident) -> Res<()> {
        let Ok(schema) = schema::build(&[]) else {
            return broken("the built-in modules do not build");
        };
        let built_in = schema
            .modules
            .iter()
            .enumerate()
            .any(|(i, d)| (i == PRELUDE.0 as usize || d.engine) && d.name == m.text);
        if built_in {
            return refuse_at(m.span, format!("no module may be named `{}`", m.text));
        }
        if self.modules.contains(&m.text) {
            return refuse_at(m.span, format!("module `{}` already exists", m.text));
        }
        Ok(())
    }

    pub(super) fn add_module(&mut self, m: &ast::Ident) -> Res<(Resolved, Vec<Clause>)> {
        self.reserved(m)?;
        self.modules.insert(m.text.clone());
        Ok((
            Resolved::AddModule {
                module: m.text.clone(),
            },
            Vec::new(),
        ))
    }

    pub(super) fn drop_module(&mut self, m: &ast::Ident) -> Res<(Resolved, Vec<Clause>)> {
        let (span, m) = (m.span, m.text.clone());
        if !self.modules.contains(&m) {
            return refuse_at(span, format!("no module `{m}`"));
        }
        if let Some(i) = self.decls.iter().position(|d| d.module == m) {
            return refuse_at(
                span,
                format!(
                    "`drop module {m}` is refused while the module holds {}",
                    self.shown_decl(i)
                ),
            );
        }
        self.modules.remove(&m);
        self.installed.remove(&m);
        Ok((Resolved::DropModule { module: m }, Vec::new()))
    }

    pub(super) fn add(
        &mut self,
        run: &mut Run,
        kind: Kind,
        name: &str,
        span: Span,
        decl: &Term,
    ) -> Res<(Resolved, Vec<Clause>)> {
        if !self.modules.contains(run.module()) {
            return refuse(format!(
                "no module `{0}`; a migration of a new module starts with `add module {0}`",
                run.module()
            ));
        }
        if self.find(run.module(), kind, name).is_some() {
            return refuse_at(
                span,
                format!(
                    "module `{}` already declares {} `{name}`",
                    run.module(),
                    kind.word()
                ),
            );
        }
        let at = FileId::at(self.decls.len());
        let h = format!("module {}\n", run.module()).len();
        let (from, fine) = (decl.origin(), decl.fine(self, h));
        let decl = SourceDecl {
            module: run.module().to_string(),
            text: decl.print(self),
        };
        let built = match self.build_adopting(std::slice::from_ref(&decl), &run.ahead(self)) {
            Ok(b) => b,
            Err(ds) => {
                let own: Vec<FileDiag> = ds.iter().filter(|d| d.file == at).cloned().collect();
                if !own.is_empty() {
                    return refuse_each(&own);
                }
                if kind == Kind::Relation {
                    return unbuilt(&ds);
                }
                let (resolved, clauses) = self.hold(run, kind, name, decl.text);
                let held = self.decls.last().expect("the held declaration").item;
                Arc::make_mut(&mut self.naming).hold(Holder::Decl(held), from);
                return Ok((resolved, clauses));
            }
        };
        if let Some(e) = built.errors_in(at).first() {
            return refuse_diag(e);
        }
        let Some(d) = built.decl(at) else {
            return broken("an added declaration that does not parse alone");
        };
        let names = built.names(at);
        let ahead = built.ahead_ranges(at);
        Lifting::new(
            built.schema(),
            at,
            built.text(at),
            &names,
            &ahead,
            run.module(),
        )
        .copying(&fine)
        .decl(self, d)
        .map_err(Fail::Broken)?;
        let item = self.decls.last().expect("the added declaration").item;
        Arc::make_mut(&mut self.naming).hold(Holder::Decl(item), from);
        let decl = match built.canonical(at)? {
            Ok(decl) => decl,
            Err(_) => run.late(Late::Decl(item)),
        };
        self.enable(item, &built, at);
        // Hold the build of the declarations with this one, which the next operator extends.
        self.built(&[], &run.ahead(self)).ok();
        Ok(self.added(item, decl))
    }

    /// Hold declaration `text` of kind `kind` named `name`, added while the declarations do not
    /// build, until they build. Returns the operator resolved as the migration's end resolves it.
    fn hold(
        &mut self,
        run: &mut Run,
        kind: Kind,
        name: &str,
        text: String,
    ) -> (Resolved, Vec<Clause>) {
        let key = self.hold_text(run.module(), kind, name, text, true);
        let decl = run.late(Late::Held(key));
        (Resolved::AddModule { module: decl }, Vec::new())
    }

    /// Hold declaration `text` of kind `kind` named `name` in module `module` after the others
    /// until the declarations build, giving it its first write states then when `enabling`.
    /// Returns its key in [`Model::held`].
    pub(super) fn hold_text(
        &mut self,
        module: &str,
        kind: Kind,
        name: &str,
        text: String,
        enabling: bool,
    ) -> u64 {
        let key = self
            .held
            .keys()
            .chain(self.lifted.keys())
            .max()
            .map_or(0, |k| k + 1);
        self.held.insert(
            key,
            HeldM {
                name: name.to_string(),
                text,
                enabling,
            },
        );
        self.decls.push(Arc::new(Decl {
            module: module.to_string(),
            item: Item::Held(kind, key),
        }));
        if let Ok(files) = self.files(&[]) {
            let known = self.named_keys();
            let given = named_ids(&files, &known, &mut self.next, &mut BTreeSet::new());
            self.held_ids
                .extend(given.into_iter().filter(|(k, _)| !known.contains_key(k)));
        }
        key
    }

    /// Give each constructor declaration `item`, of file `at` of `built`, declares its first write
    /// states: a type's its value-level ones, a relation variable's those of its row type's.
    pub(super) fn enable(&mut self, item: Item, built: &Built, at: FileId) {
        let since = self.version;
        match item {
            Item::Type(t) if !matches!(self.types[&t].body, TypeBody::New { .. }) => {
                for c in self.ctors_of(t) {
                    Arc::make_mut(&mut self.value_states).insert(
                        c,
                        State {
                            stage: Stage::Enabled,
                            since,
                        },
                    );
                }
            }
            Item::Relation(r) => {
                let schema = built.schema();
                let Some(rel) = Found::new(schema, at).relation() else {
                    return;
                };
                let td = schema.ty(schema.relation(rel).elem_def);
                if !matches!(td.kind, schema::TypeDefKind::Sum { .. }) {
                    return;
                }
                for c in td.ctor_refs() {
                    let Some(ctor) = schema.ids().ctor_id(c) else {
                        continue;
                    };
                    let stage = self
                        .value_states
                        .get(&ctor.raw())
                        .map_or(Stage::Enabled, |s| s.stage);
                    Arc::make_mut(&mut self.states).insert(
                        CtorOf {
                            relation: r,
                            ctor: ctor.raw(),
                        },
                        State { stage, since },
                    );
                }
            }
            _ => {}
        }
    }

    /// Returns the operator that added declaration `item`, whose canonical form is `decl`,
    /// resolved.
    pub(super) fn added(&self, item: Item, decl: String) -> (Resolved, Vec<Clause>) {
        let mut clauses = Vec::new();
        let resolved = match item {
            Item::Type(t) => Resolved::AddType { sum: t, decl },
            Item::Relation(r) => Resolved::AddRelation { relation: r, decl },
            Item::Set(s) => {
                let set = &self.sets[&s];
                for m in &set.members {
                    if let Some(Obj {
                        space: Space::Shared,
                        id: c,
                    }) = m.objects().next()
                    {
                        clauses.push(Clause::Member { ctor: c });
                    }
                }
                Resolved::AddSet {
                    set: s,
                    relation: set.relation,
                    name: set.name.clone(),
                }
            }
            Item::Fn(f) => Resolved::Body(ResolvedBody::DefineFn { function: f, decl }),
            Item::Aggregate(f) => {
                Resolved::Body(ResolvedBody::DefineAggregate { function: f, decl })
            }
            Item::Constraint(c) => Resolved::Body(ResolvedBody::AddConstraint {
                constraint: c,
                body: decl,
            }),
            Item::Check(c) => Resolved::Body(ResolvedBody::AddCheck {
                constraint: c,
                body: decl,
            }),
            Item::Store(v) => Resolved::Body(ResolvedBody::Store {
                view: v,
                function: (self.stores[&v].function())
                    .expect("a stored view an operator adds is of a declared function"),
                decl,
            }),
            Item::Held(..) => Resolved::AddModule { module: decl },
        };
        (resolved, clauses)
    }

    pub(super) fn redefine_fn(
        &mut self,
        run: &mut Run,
        function: u64,
        rest: Term,
    ) -> Res<(Resolved, Vec<Clause>)> {
        let at = self
            .decl_at(Item::Fn(function))
            .expect("a function the operator resolved");
        self.functions
            .get_mut(&function)
            .expect("the function")
            .rest = rest;
        let built = match self.build_adopting(&[], &run.ahead(self)) {
            Ok(b) => b,
            Err(ds) => {
                if let Some(d) = ds.iter().find(|d| d.file.get() as usize == at) {
                    return refuse_diag(&d.diag);
                }
                let item = Item::Fn(function);
                self.unlifted.push(item);
                let decl = run.late(Late::Decl(item));
                return Ok((
                    Resolved::Body(ResolvedBody::RedefineFn { function, decl }),
                    Vec::new(),
                ));
            }
        };
        let file = FileId::at(at);
        if let Some(e) = built.errors_in(file).first() {
            return refuse_diag(e);
        }
        let Some(ast::Decl::Fn(d)) = built.decl(file) else {
            return broken("a redefined function that does not parse alone");
        };
        let names = built.names(file);
        let ahead = built.ahead_ranges(file);
        let fine = self.origins_at(at);
        let lifting = Lifting::new(
            built.schema(),
            file,
            built.text(file),
            &names,
            &ahead,
            run.module(),
        )
        .copying(&fine);
        let body = lifting.body(&d.name, d.span);
        self.functions.insert(function, body);
        Ok((
            Resolved::Body(ResolvedBody::RedefineFn {
                function,
                decl: match built.canonical(file)? {
                    Ok(decl) => decl,
                    Err(_) => run.late(Late::Decl(Item::Fn(function))),
                },
            }),
            Vec::new(),
        ))
    }

    pub(super) fn drop(&mut self, run: &mut Run, item: Item) -> Res<(Resolved, Vec<Clause>)> {
        let resolved = match item {
            Item::Type(t) => {
                self.drop_type_allowed(run, t)?;
                Resolved::DropType { sum: t }
            }
            Item::Relation(r) => {
                self.drop_relation_allowed(run, r)?;
                Resolved::DropRelation { relation: r }
            }
            Item::Set(s) => Resolved::DropSet { set: s },
            Item::Fn(f) => Resolved::Body(ResolvedBody::DropFn { function: f }),
            Item::Aggregate(f) => Resolved::Body(ResolvedBody::DropAggregate { function: f }),
            Item::Constraint(c) => Resolved::Body(ResolvedBody::DropConstraint { constraint: c }),
            Item::Check(c) => Resolved::Body(ResolvedBody::DropCheck { constraint: c }),
            Item::Store(v) => Resolved::Body(ResolvedBody::Unstore { view: v }),
            Item::Held(..) => {
                return match self.built(&[], &self.ahead_inputs()) {
                    Err(ds) => unchecked(&ds),
                    Ok(_) => broken("a held declaration in declarations that build"),
                };
            }
        };
        let mut gone = vec![item];
        if let Item::Relation(r) = item {
            gone.extend(self.sets_of(r).into_iter().map(Item::Set));
        }
        for g in gone {
            self.remove(g);
        }
        Ok((resolved, Vec::new()))
    }

    /// Remove declaration `item` and every object it declares.
    pub(super) fn remove(&mut self, item: Item) {
        self.decls.retain(|d| d.item != item);
        match item {
            Item::Type(t) => {
                for f in self.fields_of(t) {
                    self.fields.remove(&f);
                }
                for c in self.ctors_of(t) {
                    self.ctors.remove(&c);
                }
                self.types.remove(&t);
            }
            Item::Relation(r) => {
                self.relations.remove(&r);
            }
            Item::Set(s) => {
                self.sets.remove(&s);
            }
            Item::Fn(f) | Item::Aggregate(f) => {
                self.functions.remove(&f);
            }
            Item::Constraint(c) | Item::Check(c) => {
                self.denials.remove(&c);
            }
            Item::Store(v) => {
                self.stores.remove(&v);
            }
            Item::Held(_, k) => {
                self.held.remove(&k);
            }
        }
    }

    /// Refuse dropping type `t` while a declaration uses it. While the declarations do not
    /// build, allow it only when they build without it.
    fn drop_type_allowed(&self, run: &mut Run, t: u64) -> Res<()> {
        let built = match self.schema_now(run) {
            Ok(b) => b,
            Err(e) => {
                let mut without = self.clone();
                without.remove(Item::Type(t));
                return match without.built(&[], &run.ahead(&without)) {
                    Ok(_) => Ok(()),
                    Err(_) => Err(e),
                };
            }
        };
        let schema = built.schema();
        let Some(def) = schema.ids().type_of(cat_type(t)) else {
            return broken("a dropped type the schema does not hold");
        };
        let name = &self.types[&t].name;
        let refused = |what: String| {
            refuse(format!(
                "`drop type {name}` is refused while {what} uses it"
            ))
        };
        for r in &schema.relations {
            if r.elem_def == def {
                return refused(format!("relation `{}`", r.name));
            }
        }
        for (j, td) in schema.types.iter().enumerate() {
            if j == def.0 as usize || schema.module(td.module).engine {
                continue;
            }
            for f in td
                .header()
                .iter()
                .chain(td.ctors().iter().flat_map(|c| c.fields.iter()))
            {
                if mentions_def(&f.ty, def) {
                    return refused(format!("field `{}.{}`", td.name, f.name));
                }
            }
        }
        for f in &schema.functions {
            if f.params.iter().any(|(_, x)| mentions_def(x, def)) || mentions_def(&f.result, def) {
                return refused(format!("function `{}`", f.name));
            }
        }
        let own = FileId::at(self.decl_at(Item::Type(t)).expect("a declared type"));
        for FileRef { file, to: r, .. } in check::schema_refs(schema) {
            if file != own
                && matches!(r, check::Ref::Ctor(d, _) | check::Ref::Field { def: d, .. } if d == def)
            {
                return refused(self.shown_decl(file.get() as usize));
            }
        }
        Ok(())
    }

    fn drop_relation_allowed(&self, run: &mut Run, r: u64) -> Res<()> {
        let built = match self.schema_now(run) {
            Ok(b) => b,
            Err(e) => return self.drop_relation_allowed_unbuilt(r, e),
        };
        let schema = built.schema();
        let Some(rel) = schema.ids().relation_of(cat_rel(r)) else {
            return broken("a dropped relation variable the schema does not hold");
        };
        let name = &self.relations[&r].name;
        let own = schema.relation(rel).elem_def;
        for (j, td) in schema.types.iter().enumerate() {
            if j == own.0 as usize {
                continue;
            }
            for f in td
                .header()
                .iter()
                .chain(td.ctors().iter().flat_map(|c| c.fields.iter()))
            {
                if mentions_rel(&f.ty, rel) {
                    return refuse(format!(
                        "`drop relation {name}` is refused while field `{}.{}` references it",
                        td.name, f.name
                    ));
                }
            }
        }
        let file = FileId::at(
            self.decl_at(Item::Relation(r))
                .expect("a declared relation"),
        );
        for FileRef { file: f, to: x, .. } in check::schema_refs(schema) {
            if f != file && matches!(x, check::Ref::Relation(y) if y == rel) {
                return refuse(format!(
                    "`drop relation {name}` is refused while {} names it",
                    self.shown_decl(f.get() as usize)
                ));
            }
        }
        Ok(())
    }

    /// Refuse `drop relation` of `r` while a declaration other than `r`, its named sets and the
    /// type of its rows names `r`, as the model holds the declarations; refuse with `unbuilt`
    /// while a declaration is held as written.
    fn drop_relation_allowed_unbuilt(&self, r: u64, unbuilt: Fail) -> Res<()> {
        let rel = &self.relations[&r];
        let own: Vec<Obj> = rel.ty.objects().collect();
        let sets = self.sets_of(r);
        let names = |t: &Term| t.objects().any(|o| o == Space::Shared.obj(r));
        for (i, d) in self.decls.iter().enumerate() {
            match d.item {
                Item::Held(..) => return Err(unbuilt),
                Item::Relation(x) if x == r => {}
                Item::Set(s) if sets.contains(&s) => {}
                Item::Type(t) if own.contains(&Space::Shared.obj(t)) => {}
                item => {
                    if let Item::Type(t) = item {
                        for f in self.fields_of(t) {
                            let field = &self.fields[&f];
                            if std::iter::once(&field.ty).chain(&field.action).any(names) {
                                return refuse(format!(
                                    "`drop relation {}` is refused while field `{}.{}` references it",
                                    rel.name, self.types[&t].name, field.name
                                ));
                            }
                        }
                    }
                    if self.item_objects(item).contains(&Space::Shared.obj(r)) {
                        return refuse(format!(
                            "`drop relation {}` is refused while {} names it",
                            rel.name,
                            self.shown_decl(i)
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Rename object `obj` to `to`, refusing a name taken and, as the operator reads
    /// them, declarations that do not build.
    pub(super) fn rename(
        &mut self,
        run: &mut Run,
        obj: Obj,
        to: &ast::Ident,
    ) -> Res<(Resolved, Vec<Clause>)> {
        let Obj { space, id } = obj;
        let (at, to) = (to.span, to.text.clone());
        let resolved = match space {
            Space::Shared if self.types.contains_key(&id) => {
                let module = self
                    .module_of(Obj { space, id })
                    .expect("a declared type")
                    .to_string();
                if self.type_named(&module, &to).is_some() {
                    return refuse_at(
                        at,
                        format!("module `{module}` already declares type `{to}`"),
                    );
                }
                if let Some(why) = schema::type_name_taken(&to) {
                    return refuse_at(at, why);
                }
                self.schema_now(run)?;
                let ty = self.types.get_mut(&id).expect("the type");
                ty.name = to.clone();
                if let TypeBody::Record { ctor } | TypeBody::New { ctor, .. } = ty.body {
                    self.ctors.get_mut(&ctor).expect("the constructor").name = to.clone();
                }
                Resolved::RenameType { sum: id, name: to }
            }
            Space::Shared if self.relations.contains_key(&id) => {
                let module = self
                    .module_of(Obj { space, id })
                    .expect("a declared relation")
                    .to_string();
                self.schema_now(run)?;
                let taken = self.decls.iter().any(|d| {
                    d.module == module
                        && match d.item {
                            Item::Relation(r) => self.relations[&r].name == to,
                            Item::Fn(f) | Item::Aggregate(f) => self.functions[&f].name == to,
                            Item::Constraint(c) | Item::Check(c) => self.denials[&c].name == to,
                            _ => false,
                        }
                });
                if taken {
                    return refuse_at(at, format!("module `{module}` already declares `{to}`"));
                }
                self.relations.get_mut(&id).expect("the relation").name = to.clone();
                Resolved::RenameRelation {
                    relation: id,
                    name: to,
                }
            }
            Space::Shared => {
                let ty = self.ctors[&id].ty;
                if self.ctor_named(ty, &to).is_some() {
                    return refuse_at(
                        at,
                        format!(
                            "`{to}` is already a constructor of `{}`",
                            self.types[&ty].name
                        ),
                    );
                }
                for r in self.relations_of(ty) {
                    if self
                        .sets_of(r)
                        .into_iter()
                        .any(|s| self.sets[&s].name == to)
                    {
                        return refuse_at(
                            at,
                            format!(
                                "`{to}` is already a named set of `{}`",
                                self.relations[&r].name
                            ),
                        );
                    }
                }
                self.ctors.get_mut(&id).expect("the constructor").name = to.clone();
                Resolved::Ctor(ResolvedCtor::Rename { ctor: id, name: to })
            }
            Space::Set => {
                self.schema_now(run)?;
                let r = self.sets[&id].relation;
                let clash = self
                    .sets_of(r)
                    .into_iter()
                    .any(|s| self.sets[&s].name == to)
                    || self
                        .relation_type(r)
                        .is_some_and(|t| self.ctor_named(t, &to).is_some());
                if clash {
                    return refuse_at(
                        at,
                        format!(
                            "`{}` already has a constructor or named set `{to}`",
                            self.relations[&r].name
                        ),
                    );
                }
                self.sets.get_mut(&id).expect("the set").name = to.clone();
                Resolved::RenameSet { set: id, name: to }
            }
            Space::Field => {
                let owner = self.fields[&id].owner;
                let t = self.field_type(id).expect("a field's type");
                let header = self.types.contains_key(&owner);
                let clash = self.fields_of(t).into_iter().any(|f| {
                    let x = &self.fields[&f];
                    x.name == to
                        && (header || self.types.contains_key(&x.owner) || x.owner == owner)
                });
                if clash {
                    let ctor = (!header).then_some(owner);
                    return refuse_at(
                        at,
                        format!("`{}` already has a field `{to}`", self.shown_part(t, ctor)),
                    );
                }
                self.schema_now(run)?;
                self.one_field_per_element(id)?;
                self.fields.get_mut(&id).expect("the field").name = to.clone();
                Resolved::Field(ResolvedField::Rename {
                    field: id,
                    name: to,
                })
            }
            _ => return broken("a rename of this kind of object"),
        };
        Ok((resolved, Vec::new()))
    }

    /// Refuse renaming field `f` when a key names it together with a field of another
    /// constructor as one element: the rename would split that element in two.
    fn one_field_per_element(&self, f: u64) -> Res<()> {
        let owner = self.fields[&f].owner;
        let others = |held: &mut dyn Iterator<Item = u64>| -> Vec<u64> {
            let fs: Vec<u64> = held.collect();
            if !fs.contains(&f) {
                return Vec::new();
            }
            fs.into_iter()
                .filter_map(|x| Some(self.fields.get(&x)?.owner))
                .filter(|&o| o != owner && self.ctors.contains_key(&o))
                .collect()
        };
        for rel in self.relations.values() {
            for c in &rel.clauses {
                let ts: Vec<&Term> = match c {
                    ClauseM::Key { fields, .. } => fields.iter().collect(),
                    ClauseM::Index(_) | ClauseM::Computed { .. } | ClauseM::Volatile => Vec::new(),
                };
                let elems: Vec<Vec<u64>> = ts
                    .into_iter()
                    .flat_map(Term::held_names)
                    .map(|n| {
                        n.iter()
                            .filter(|o| o.space == Space::Field)
                            .map(|o| o.id)
                            .collect()
                    })
                    .collect();
                for e in elems {
                    let shared = others(&mut e.into_iter());
                    if let Some(o) = shared.first() {
                        return refuse(format!(
                            "`{}` of `{}` names `{}` of `{}` and of `{}` as one element",
                            self.clause_text(rel, c),
                            rel.name,
                            self.fields[&f].name,
                            self.ctors[&owner].name,
                            self.ctors[o].name
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn stage(
        &mut self,
        run: &mut Run,
        key: StateKey,
        to: Stage,
        verb: &str,
        shown: &str,
    ) -> Res<(Resolved, Vec<Clause>)> {
        let held = match key {
            StateKey::Relation(r, c) => self.states.get(&CtorOf {
                relation: r,
                ctor: c,
            }),
            StateKey::Value(c) => self.value_states.get(&c),
        };
        let current = held.map_or(Stage::Enabled, |s| s.stage);
        match (verb, current) {
            ("enable", Stage::Enabled) => return refuse(format!("`{shown}` is already enabled")),
            ("enable", _) | ("disable" | "deprecate", Stage::Enabled) => {}
            ("disable", s) => {
                return refuse(format!(
                    "`disable` moves an enabled constructor back to declared; `{shown}` is {}",
                    s.name()
                ));
            }
            (_, s) => {
                return refuse(format!(
                    "`{verb}` applies only to an enabled constructor; `{shown}` is {}",
                    s.name()
                ));
            }
        }
        if to != Stage::Enabled
            && let StateKey::Relation(r, c) = key
        {
            let built = self.schema_now(run)?;
            let schema = built.schema();
            let rel = schema
                .ids()
                .relation_of(cat_rel(r))
                .expect("a relation variable the model holds");
            let def = schema.relation(rel).elem_def;
            let k = schema
                .ids()
                .ctor_of(cat_ctor(c))
                .expect("a constructor the model holds")
                .index();
            if let Some(f) = crate::evolve::retag_into(schema, def, k) {
                return refuse(format!(
                    "`{verb} {shown}` is refused: the delete action of field `{f}` retags into it"
                ));
            }
        }
        if to != Stage::Enabled
            && let StateKey::Value(c) = key
            && let compiled = self.checked(run)?
            && !compiled.program().retags().is_empty()
        {
            let schema = compiled.schema();
            let normal = norm::program(&compiled).or_else(|e| refuse(e.to_string()))?;
            let (terms, closed) = (normal.terms(), schema.ids().ctor_of(cat_ctor(c)));
            for (&r, &(x, row)) in normal.retags() {
                let rel = schema.relation(r);
                let shut = |c: CtorRef, _| Some(c) == closed && c.def() != rel.elem_def;
                let old = |t| terms.kind(t).as_var() == Some(x);
                if terms.stores(schema, row, &old, &shut).is_some() {
                    return refuse(format!(
                        "`{verb} {shown}` is refused: a delete action of `{}` stores it",
                        rel.name
                    ));
                }
            }
        }
        let state = State {
            stage: to,
            since: self.version,
        };
        let target = match key {
            StateKey::Relation(r, c) => {
                Arc::make_mut(&mut self.states).insert(
                    CtorOf {
                        relation: r,
                        ctor: c,
                    },
                    state,
                );
                Target::InRelation {
                    relation: r,
                    ctor: c,
                }
            }
            StateKey::Value(c) => {
                Arc::make_mut(&mut self.value_states).insert(c, state);
                Target::OfType { ctor: c }
            }
        };
        let resolved = match verb {
            "enable" => Resolved::Ctor(ResolvedCtor::Enable { target }),
            "disable" => Resolved::Ctor(ResolvedCtor::Disable { target }),
            _ => Resolved::Ctor(ResolvedCtor::Deprecate { target }),
        };
        Ok((resolved, Vec::new()))
    }
}

/// Returns the catalog id of the type the model holds as `raw`.
pub(super) fn cat_type(raw: u64) -> CatTypeId {
    CatTypeId::from_raw(raw)
}

/// Returns the catalog id of the constructor the model holds as `raw`.
pub(super) fn cat_ctor(raw: u64) -> CatCtorId {
    CatCtorId::from_raw(raw)
}

/// Returns the catalog id of the relation variable the model holds as `raw`.
pub(super) fn cat_rel(raw: u64) -> CatRelId {
    CatRelId::from_raw(raw)
}

/// Returns the catalog id of the field the model holds as `raw`.
pub(super) fn cat_field(raw: u64) -> CatFieldId {
    CatFieldId::from_raw(raw)
}
