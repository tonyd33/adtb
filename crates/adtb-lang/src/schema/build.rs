use super::*;

/// Returns the declarations of `files`, the prelude and the engine's modules, and the prelude's
/// type former `Tag` after them, as every schema holds them, with the fixed ids of the engine's
/// objects.
///
/// # Panics
///
/// When a built-in type or relation names `Principal`, which a schema may declare anew.
pub(super) fn built_in_defs(files: &[File]) -> Result<Arc<SchemaDefs>, Vec<FileDiag>> {
    let none = SchemaDefs {
        modules: Vec::new(),
        types: Vec::new(),
        relations: Vec::new(),
        functions: Vec::new(),
        constraints: Vec::new(),
        checks: Vec::new(),
        aggregates: Vec::new(),
        principal: TypeId(0),
        ahead: Vec::new(),
        late_sels: Vec::new(),
        poisoned: BTreeSet::new(),
        poisoned_types: BTreeSet::new(),
        prelude: None,
        engine_ctors: None,
        engine_ids: None,
    };
    let mut b = Builder::over(Arc::new(none), files, &[]);
    let d = b.collect();
    b.declare_tag_former();
    let prelude = Prelude::of(&b.schema);
    b.schema.defs_mut().prelude = Some(prelude);
    b.schema.defs_mut().principal = prelude.principal();
    b.resolve(d);
    if !b.diags.is_empty() {
        return Err(b.diags);
    }
    let ids = engine(&b.schema);
    b.schema.defs_mut().engine_ids = Some(Arc::new(ids));
    let defs = b.schema.defs;
    let mut named = Vec::new();
    for t in &defs.types {
        match &t.kind {
            TypeDefKind::Sum { header, ctors, .. } => (header.iter())
                .chain(ctors.iter().flat_map(|c| &c.fields))
                .for_each(|f| collect_defs(&f.ty, &mut named)),
            TypeDefKind::Newtype { base, .. } => collect_defs(base, &mut named),
        }
    }
    for r in &defs.relations {
        collect_defs(&r.elem, &mut named);
    }
    assert!(
        !named.contains(&defs.principal),
        "no built-in declaration names `Principal`"
    );
    Ok(defs)
}

impl<'a> Builder<'a> {
    /// Returns the builder of `files` after `defs`, whose declarations are checked.
    pub(super) fn over(
        defs: Arc<SchemaDefs>,
        files: &'a [File],
        ahead: &'a [Ahead],
    ) -> Builder<'a> {
        Builder {
            before: Before {
                types: defs.types.len(),
                relations: defs.relations.len(),
                aggregates: defs.aggregates.len(),
            },
            schema: Schema {
                defs,
                ids: Arc::default(),
                stages: BTreeMap::new(),
                value_stages: BTreeMap::new(),
                deprecated: BTreeSet::new(),
                temps: BTreeMap::new(),
            },
            diags: Vec::new(),
            files,
            again: &[],
            ahead,
            ordered_args: Vec::new(),
        }
    }
}

/// Returns why no schema declares a type `name`, `None` when one may.
pub(crate) fn type_name_taken(name: &str) -> Option<String> {
    if RESERVED_TYPE_NAMES.contains(&name) {
        Some(format!("`{name}` is a reserved type name"))
    } else if name != PRINCIPAL && is_prelude_type(name) {
        Some(format!("`{name}` is a prelude type"))
    } else {
        None
    }
}

impl<'a> Builder<'a> {
    pub(super) fn err(&mut self, file: FileId, span: Span, msg: impl Into<String>) {
        self.diags.push(FileDiag {
            file,
            diag: Diag::new(span, msg),
        });
    }

    /// Returns the module `name`, declaring it, an engine module when `engine`, if it is new.
    fn module_id(&mut self, name: &str, engine: bool) -> ModuleId {
        if let Some(m) = self.schema.module_named(name) {
            return m;
        }
        self.schema.defs_mut().modules.push(Arc::new(ModuleDef {
            name: name.to_string(),
            engine,
            types: BTreeMap::new(),
            values: BTreeMap::new(),
        }));
        ModuleId(self.schema.modules.len() as u32 - 1)
    }

    pub(super) fn run(&mut self) {
        let d = self.collect();
        self.resolve(d);
    }

    pub(super) fn resolve(&mut self, mut d: Declared<'a>) {
        self.declare_ahead();
        if let Some(PrincipalAt { def: id, .. }) = d.principal {
            self.schema.defs_mut().principal = id;
        }
        if !self.relation_heads(&d) {
            return;
        }
        self.redeclare(&mut d);
        for &DeclaredIn {
            file,
            module,
            decl: s,
        } in &d.sets
        {
            self.named_set(file, module, s);
        }
        if !d.sets.is_empty() {
            self.check_set_consistency();
        }
        for &DeclaredAs {
            file,
            module,
            id,
            decl: t,
        } in &d.types
        {
            self.type_body(file, module, id, t);
        }
        if let Some(PrincipalAt { file, span, .. }) = d.principal {
            self.check_principal(file, span);
        }
        for &DeclaredRelation {
            file,
            module,
            id,
            decl: r,
            ..
        } in &d.relations
        {
            self.relation_body(file, module, id, r);
        }
        for &DeclaredAs {
            file,
            module,
            id,
            decl: f,
        } in &d.fns
        {
            self.fn_signature(file, module, id, f);
        }
        let added = self.before.aggregates..self.schema.aggregates.len();
        for i in added.chain(d.aggregates) {
            self.aggregate_signature(i);
        }
        for DeclaredIn {
            file,
            module,
            decl: s,
        } in d.stores
        {
            self.store(file, module, s);
        }
        self.checks(&d.checks);
        self.check_recursion();
        self.check_key_cycles();
        self.check_references();
        self.check_ordered();
    }

    fn declare_ahead(&mut self) {
        let waits = |a: &&Ahead| a.typed || a.state != AheadState::Declared;
        for a in self.ahead.iter().filter(waits) {
            let Some(module) = self.schema.module_named(&a.module) else {
                continue;
            };
            let defs = self.schema.defs_mut();
            match a.kind {
                AheadKind::Relation => {}
                AheadKind::Type => {
                    defs.poisoned_types.insert((module, a.relation.to_string()));
                    continue;
                }
                AheadKind::Function => {
                    defs.poisoned.insert((module, a.relation.to_string()));
                    continue;
                }
            }
            let value = self.schema.module(module).values.get(&*a.relation);
            let named = value.is_some();
            let declared = match value {
                Some(&ValueDef::Relation(rel)) => Some(RelRef::Declared(rel)),
                _ => None,
            };
            let rel = match a.state {
                AheadState::Declared => declared,
                AheadState::Pending | AheadState::Refused if named => None,
                AheadState::UnlessDeclared if named => declared,
                AheadState::Pending | AheadState::UnlessDeclared | AheadState::Refused => {
                    let defs = self.schema.defs_mut();
                    if a.state == AheadState::Refused {
                        defs.poisoned.insert((module, a.relation.to_string()));
                    }
                    defs.ahead.push(AheadRelation {
                        module,
                        name: a.relation.clone(),
                        by: a.by,
                    });
                    Some(RelRef::Ahead(a.by))
                }
            };
            if let (true, Some(rel)) = (a.typed, rel) {
                self.schema.defs_mut().late_sels.push(rel);
            }
        }
    }

    fn check_type_name(&mut self, file: FileId, name: &ast::Ident, principal_seen: bool) {
        if let Some(why) = type_name_taken(&name.text) {
            self.err(file, name.span, why);
        } else if name.text == PRINCIPAL && principal_seen {
            self.err(file, name.span, "the schema declares `Principal` once");
        }
    }

    /// Refuse a declared `Principal` other than a sum of `EndUser`, `Service { name: Text }` and
    /// `Anonymous`, with no header fields.
    fn check_principal(&mut self, file: FileId, span: Span) {
        let def = self.schema.ty(self.schema.principal);
        let shaped = |name: &str, fields: Option<&[(&str, Ty)]>| {
            def.ctors().iter().any(|c| {
                c.name == name
                    && fields.is_none_or(|want| {
                        c.fields.len() == want.len()
                            && c.fields
                                .iter()
                                .zip(want)
                                .all(|(f, (n, t))| f.name == *n && f.ty == *t)
                    })
            })
        };
        let ok = matches!(def.kind, TypeDefKind::Sum { .. })
            && def.header().is_empty()
            && def.ctors().len() == 3
            && shaped("EndUser", None)
            && shaped("Service", Some(&[("name", Ty::Base(Base::Text))]))
            && shaped("Anonymous", Some(&[]));
        if !ok {
            self.err(
                file,
                span,
                "`Principal` has exactly the constructors `EndUser`, `Service { name: Text }` and \
                 `Anonymous`",
            );
        }
    }

    /// Declare function or aggregate `name` as `v`, refusing the name of a prelude function.
    fn declare_fn(&mut self, file: FileId, module: ModuleId, name: &ast::Ident, v: ValueDef) {
        if PRELUDE_FUNCTIONS.contains(&name.text.as_str()) {
            self.err(
                file,
                name.span,
                format!("`{}` is a prelude function", name.text),
            );
        }
        self.declare_value(file, module, name, v);
    }

    fn declare_value(&mut self, file: FileId, module: ModuleId, name: &ast::Ident, v: ValueDef) {
        let m = Arc::make_mut(&mut self.schema.defs_mut().modules[module.0 as usize]);
        if m.values.insert(name.text.as_str().into(), v).is_some() {
            let msg = format!("`{}` is declared twice in module `{}`", name.text, m.name);
            self.err(file, name.span, msg);
        }
    }

    fn aggregate_signature(&mut self, i: usize) {
        let (file, module, a) = {
            let d = &self.schema.aggregates[i];
            (d.file, d.module, d.decl.clone())
        };
        let scope = TypeScope {
            module,
            params: &[],
            mode: TypeMode::Signature,
            names: None,
        };
        let params = self.resolve_named(
            file,
            &scope,
            FnTypes::Refused(FN_AGGREGATE),
            "parameter",
            a.params.iter().map(|p| (&p.name, &p.ty)),
        );
        let result = self
            .resolve_type(file, &scope, &a.result, FnTypes::Refused(FN_AGGREGATE))
            .unwrap_or(Ty::Unit);
        let fields = self.resolve_named(
            file,
            &scope,
            FnTypes::Refused(FN_FIELD),
            "state field",
            a.state.iter().map(|f| (&f.name, &f.ty)),
        );
        let def = Arc::make_mut(&mut self.schema.defs_mut().aggregates[i]);
        def.params = params;
        def.result = result;
        def.state = Ty::Record(Fields::new(fields));
    }

    /// Returns the name and resolved type of each of `named`, `Unit` for a type that does not
    /// resolve, reporting a name given twice as a duplicate `what`.
    fn resolve_named<'n>(
        &mut self,
        file: FileId,
        scope: &TypeScope<'_>,
        fns: FnTypes,
        what: &str,
        named: impl Iterator<Item = (&'n ast::Ident, &'n ast::Type)>,
    ) -> Vec<(String, Ty)> {
        let mut out = Vec::new();
        for (name, ty) in named {
            if out.iter().any(|p: &(String, Ty)| p.0 == name.text) {
                self.err(
                    file,
                    name.span,
                    format!("{what} `{}` is declared twice", name.text),
                );
            }
            let ty = self.resolve_type(file, scope, ty, fns);
            out.push((name.text.clone(), ty.unwrap_or(Ty::Unit)));
        }
        out
    }

    fn fn_signature(&mut self, file: FileId, module: ModuleId, id: FnId, f: &ast::FnDecl) {
        let mut tparams = Vec::new();
        let mut names = Vec::new();
        for tp in &f.type_params {
            if names.contains(&tp.name.text) {
                self.err(
                    file,
                    tp.name.span,
                    format!("type parameter `{}` is declared twice", tp.name.text),
                );
            }
            let mut bounds = Vec::new();
            for b in &tp.bounds {
                match Bound::from_name(&b.text) {
                    Some(k) => bounds.push(k),
                    None => self.err(
                        file,
                        b.span,
                        format!(
                            "`{}` is not a bound; use `Eq`, `Ord`, `Hash` or `Num`",
                            b.text
                        ),
                    ),
                }
            }
            names.push(tp.name.text.clone());
            tparams.push((tp.name.text.clone(), bounds));
        }
        let scope = TypeScope {
            module,
            params: &names,
            mode: TypeMode::Signature,
            names: None,
        };
        let params = self.resolve_named(
            file,
            &scope,
            FnTypes::Allowed,
            "parameter",
            f.params.iter().map(|p| (&p.name, &p.ty)),
        );
        let result = self
            .resolve_type(file, &scope, &f.result, FnTypes::Allowed)
            .unwrap_or(Ty::Unit);
        let def = Arc::make_mut(&mut self.schema.defs_mut().functions[id.0 as usize]);
        def.type_params = tparams;
        def.params = params;
        def.result = result;
    }

    fn store(&mut self, file: FileId, module: ModuleId, s: &ast::StoreDecl) {
        let at = s.operand_span();
        match self.schema.stored_view(module, s) {
            Ok(ValueDef::Function(f)) => {
                let def = &self.schema.functions[f.0 as usize];
                if !def.params.is_empty() || !def.type_params.is_empty() {
                    return self.err(file, at, "a stored view is a function with no parameters");
                }
                let Ty::Set(row) = &def.result else {
                    return self.err(
                        file,
                        at,
                        format!("a stored view returns a `Set`; `{}` does not", s.written()),
                    );
                };
                if def.stored.is_some() {
                    return self.err(file, at, "this view is stored twice");
                }
                let row = (**row).clone();
                self.view_clauses(file, s, &row);
                let indexes = self.view_indexes(file, s, &row);
                let def = Arc::make_mut(&mut self.schema.defs_mut().functions[f.0 as usize]);
                def.stored = Some((file, s.clone()));
                def.indexes = indexes;
            }
            Ok(_) => self.err(file, at, format!("`{}` is not a function", s.written())),
            Err(e) => self.err(file, at, e),
        }
    }

    /// Push the definition of each relation, in declaration order, once every relation's element
    /// type resolves; returns whether every one did.
    fn relation_heads(&mut self, d: &Declared<'_>) -> bool {
        let heads: Vec<Option<TypeId>> = d
            .relations
            .iter()
            .map(
                |&DeclaredRelation {
                     file,
                     module,
                     decl: r,
                     ..
                 }| self.relation_head(file, module, r),
            )
            .collect();
        let Some(heads) = heads.into_iter().collect::<Option<Vec<_>>>() else {
            return false;
        };
        for (
            &DeclaredRelation {
                file,
                declared_in: home,
                decl: r,
                ..
            },
            elem_def,
        ) in d.relations.iter().zip(heads)
        {
            self.schema.defs_mut().relations.push(Arc::new(RelationDef {
                name: r.name.name.text.clone(),
                module: home,
                elem: Ty::Unit,
                elem_def,
                key: Vec::new(),
                generate: None,
                indexes: Vec::new(),
                defaults: Vec::new(),
                computed: Vec::new(),
                sets: Vec::new(),
                volatile: false,
                file,
                span: r.span,
            }));
        }
        true
    }

    fn checks(&mut self, checks: &[DeclaredIn<'_, ast::CheckDecl>]) {
        for &DeclaredIn {
            file,
            module,
            decl: c,
        } in checks
        {
            let resolved = self
                .schema
                .lookup_relation(module, &c.on.relation)
                .and_then(|rel| {
                    let scope = match &c.on.sel {
                        None => CheckScope::Type,
                        Some(sel) => CheckScope::Named(self.schema.relation_sel(rel, sel)?),
                    };
                    Ok((rel, scope))
                });
            match resolved {
                Ok((relation, scope)) => self.schema.defs_mut().checks.push(Arc::new(CheckDef {
                    name: c.name.text.clone(),
                    module,
                    relation,
                    scope,
                    predicate: c.predicate.clone(),
                    file,
                })),
                Err(e) => self.err(file, c.on.span, e),
            }
        }
    }

    fn check_recursion(&mut self) {
        let n = self.schema.types.len();
        let mut state = vec![0u8; n];
        state[..self.before.types].fill(2);
        let mut errs = Vec::new();
        fn reached(ty: &Ty, out: &mut Vec<TypeId>) {
            match ty {
                Ty::Data { def, args, .. } => {
                    out.push(*def);
                    for a in args {
                        reached(a, out);
                    }
                }
                Ty::Set(t) | Ty::NonEmpty(t) => reached(t, out),
                _ => {}
            }
        }
        fn visit(s: &Schema, t: usize, state: &mut [u8], errs: &mut Vec<usize>) {
            if state[t] == 2 {
                return;
            }
            if state[t] == 1 {
                errs.push(t);
                return;
            }
            state[t] = 1;
            let def = &s.types[t];
            let mut next = Vec::new();
            match &def.kind {
                TypeDefKind::Sum { header, ctors, .. } => {
                    for f in header
                        .iter()
                        .chain(ctors.iter().flat_map(|c| c.fields.iter()))
                    {
                        reached(&f.ty, &mut next);
                    }
                }
                TypeDefKind::Newtype { base, .. } => reached(base, &mut next),
            }
            for d in next {
                visit(s, d.0 as usize, state, errs);
            }
            state[t] = 2;
        }
        for t in self.before.types..n {
            visit(&self.schema, t, &mut state, &mut errs);
        }
        errs.sort_unstable();
        errs.dedup();
        for t in errs {
            let def = &self.schema.types[t];
            let (file, span, name) = (def.file, def.span, def.name.clone());
            self.err(
                file,
                span,
                format!("type `{name}` reaches itself through its fields; recursion goes through references"),
            );
        }
    }

    /// Refuse each relation whose key value would hold a value of its own `Key`: through a key
    /// field holding `Key r`, directly or through the keys of other relations, other than a key of
    /// one field typed `Key r` of its own relation.
    fn check_key_cycles(&mut self) {
        let s = &self.schema;
        let held = |i: usize| {
            let r = &s.relations[i];
            let mut out = Vec::new();
            for k in &r.key {
                if let Some(f) = s.ty(r.elem_def).field_named(0, k)
                    && (r.key.len() > 1 || !s.self_key(RelId(i as u32), k))
                {
                    key_targets(&f.ty.subst(r.elem_args()), k, &mut out);
                }
            }
            out
        };
        let mut errs = Vec::new();
        for (i, r) in s.relations.iter().enumerate().skip(self.before.relations) {
            let mut path = Vec::new();
            if cycle(&held, i, i, &mut BTreeSet::new(), &mut path) {
                let steps: Vec<String> = path
                    .iter()
                    .map(|&(j, k, t)| {
                        let name = |n: usize| &s.relations[n].name;
                        format!("`{}.{k}` holds `Key {}`", name(j), name(t))
                    })
                    .collect();
                errs.push((
                    r.file,
                    r.span,
                    format!(
                        "the key of `{}` holds a value of its own `Key`: {}",
                        r.name,
                        steps.join(", ")
                    ),
                ));
            }
        }
        for (f, sp, m) in errs {
            self.err(f, sp, m);
        }
    }

    /// References are direct fields, `Key r.S` or `Option (Key r.S)`, of types used only as relation element types.
    fn check_references(&mut self) {
        let mut errs = Vec::new();
        let has_refs = |def: TypeId| match &self.schema.ty(def).kind {
            TypeDefKind::Sum { header, ctors, .. } => header
                .iter()
                .chain(ctors.iter().flat_map(|c| c.fields.iter()))
                .any(|f| mentions_key(&f.ty)),
            TypeDefKind::Newtype { .. } => false,
        };
        let field_errs = |ty: &Ty,
                          file: FileId,
                          span: Span,
                          errs: &mut Vec<(FileId, Span, String)>| {
            let direct = matches!(ty, Ty::Key { .. }) || self.is_option_key(ty);
            if !direct && mentions_key(ty) {
                errs.push((
                    file,
                    span,
                    "a reference is a direct field of type `Key r.S` or `Option (Key r.S)`"
                        .to_string(),
                ));
            }
            let mut inner = Vec::new();
            collect_defs(ty, &mut inner);
            for d in inner {
                if has_refs(d) {
                    errs.push((
                        file,
                        span,
                        format!(
                            "type `{}` holds references, so it is a relation's element type, never a field's type",
                            self.schema.ty(d).name
                        ),
                    ));
                }
            }
        };
        for t in &self.schema.types[self.before.types..] {
            let TypeDefKind::Sum { header, ctors, .. } = &t.kind else {
                continue;
            };
            for f in header
                .iter()
                .chain(ctors.iter().flat_map(|c| c.fields.iter()))
            {
                field_errs(&f.ty, t.file, f.span, &mut errs);
            }
        }
        for r in &self.schema.relations[self.before.relations..] {
            let Ty::Data { args, .. } = &r.elem else {
                continue;
            };
            if args.is_empty() {
                continue;
            }
            let TypeDefKind::Sum { header, ctors, .. } = &self.schema.ty(r.elem_def).kind else {
                continue;
            };
            for f in header
                .iter()
                .chain(ctors.iter().flat_map(|c| c.fields.iter()))
            {
                let mut found = Vec::new();
                field_errs(&f.ty.subst(args), r.file, r.span, &mut found);
                for e in found {
                    if !errs.contains(&e) {
                        errs.push(e);
                    }
                }
            }
        }
        self.check_self_keyed(&mut errs);
        for (f, s, m) in errs {
            self.err(f, s, m);
        }
    }

    /// Refuse each relation over the element type of another whose key is its own `Key`.
    fn check_self_keyed(&self, errs: &mut Vec<(FileId, Span, String)>) {
        let new = &self.schema.relations[self.before.relations..];
        let over: BTreeSet<TypeId> = new.iter().map(|r| r.elem_def).collect();
        let mut owner: HashMap<TypeId, RelId> = HashMap::new();
        for (i, r) in self.schema.relations.iter().enumerate() {
            let id = RelId(i as u32);
            if over.contains(&r.elem_def)
                && let [k] = r.key.as_slice()
                && self.schema.self_key(id, k)
            {
                owner.insert(r.elem_def, id);
            }
        }
        for (i, r) in self.schema.relations.iter().enumerate() {
            if let Some(&o) = owner.get(&r.elem_def)
                && o.0 as usize != i
            {
                errs.push((
                    r.file,
                    r.span,
                    format!(
                        "type `{}` is keyed by `Key {}`, so it is the element type of `{}` only",
                        self.schema.ty(r.elem_def).name,
                        self.schema.relation(o).name,
                        self.schema.relation(o).name
                    ),
                ));
            }
        }
    }

    fn check_ordered(&mut self) {
        let mut errs = Vec::new();
        for t in &self.schema.types[self.before.types..] {
            if !t.ordered {
                continue;
            }
            for f in t
                .header()
                .iter()
                .chain(t.ctors().iter().flat_map(|c| c.fields.iter()))
            {
                match self.schema.is_ordered(&f.ty) {
                    Ok(true) => {}
                    Ok(false) => errs.push((
                        t.file,
                        f.span,
                        format!(
                            "`{}` is declared ordered but field `{}` has an unordered type",
                            t.name, f.name
                        ),
                    )),
                    Err(e) => errs.push((t.file, f.span, e)),
                }
            }
        }
        for OrderedArg { ty, file, span } in std::mem::take(&mut self.ordered_args) {
            match self.schema.is_ordered(&ty) {
                Ok(true) => {}
                Ok(false) => errs.push((file, span, "`Span a` needs an ordered `a`".to_string())),
                Err(e) => errs.push((file, span, e)),
            }
        }
        for (f, s, m) in errs {
            self.err(f, s, m);
        }
    }
}

/// A declaration, by its file and the module of its file.
#[derive(Clone, Copy)]
struct DeclaredIn<'a, D> {
    file: FileId,
    module: ModuleId,
    decl: &'a D,
}

/// A declaration of an object, by its file, the module of its file and its id.
#[derive(Clone, Copy)]
pub(super) struct DeclaredAs<'a, I, D> {
    pub(super) file: FileId,
    pub(super) module: ModuleId,
    pub(super) id: I,
    pub(super) decl: &'a D,
}

/// A relation declaration, by its file, the module of its file and the one it is declared in.
#[derive(Clone, Copy)]
pub(super) struct DeclaredRelation<'a> {
    pub(super) file: FileId,
    pub(super) module: ModuleId,
    pub(super) declared_in: ModuleId,
    pub(super) id: RelId,
    pub(super) decl: &'a ast::RelationDecl,
}

/// A type declared as `Principal`, and where.
#[derive(Clone, Copy)]
pub(super) struct PrincipalAt {
    def: TypeId,
    file: FileId,
    span: Span,
}

/// The declarations of the files, by kind, collected before the passes that resolve them.
#[derive(Default)]
pub(super) struct Declared<'a> {
    pub(super) types: Vec<DeclaredAs<'a, TypeId, ast::TypeDecl>>,
    /// Each relation with the module of its file and the module it is declared in.
    pub(super) relations: Vec<DeclaredRelation<'a>>,
    checks: Vec<DeclaredIn<'a, ast::CheckDecl>>,
    sets: Vec<DeclaredIn<'a, ast::SetDecl>>,
    /// The aggregates resolved again, by position.
    pub(super) aggregates: Vec<usize>,
    pub(super) fns: Vec<DeclaredAs<'a, FnId, ast::FnDecl>>,
    stores: Vec<DeclaredIn<'a, ast::StoreDecl>>,
    /// The user's `Principal` type and where it is declared.
    pub(super) principal: Option<PrincipalAt>,
}

impl<'a> Builder<'a> {
    /// Declare every name of the files, so later passes may refer forward.
    pub(super) fn collect(&mut self) -> Declared<'a> {
        let mut d = Declared::default();
        for (file, sf) in self.files {
            let file = *file;
            let engine = file.is_engine();
            let module = self.module_id(&sf.module.text, engine);
            if !engine && (self.schema.module(module).engine || reserved_module(&sf.module.text)) {
                let msg = format!("no module may be named `{}`", sf.module.text);
                self.err(file, sf.module.span, msg);
            }
            for decl in &sf.decls {
                self.declare(file, module, decl, &mut d);
            }
        }
        d
    }

    /// Declare the prelude's type former `Tag`, with no constructors of its own. No module
    /// scope holds it: the name `Tag` resolves to the former, never to this declaration.
    fn declare_tag_former(&mut self) {
        let id = TypeId(self.schema.types.len() as u32);
        self.schema.defs_mut().types.push(Arc::new(TypeDef {
            id,
            name: "Tag".to_string(),
            module: PRELUDE,
            params: vec!["a".to_string()],
            ordered: false,
            kind: TypeDefKind::Sum {
                header: Vec::new(),
                ctors: Vec::new(),
                record: false,
            },
            file: FileId::PRELUDE,
            span: Span::default(),
        }));
    }

    fn declare(
        &mut self,
        file: FileId,
        module: ModuleId,
        decl: &'a ast::Decl,
        d: &mut Declared<'a>,
    ) {
        match decl {
            ast::Decl::Type(t) => self.declare_type(file, module, t, d),
            ast::Decl::Relation(r) => self.declare_relation(file, module, r, d),
            ast::Decl::Set(s) => d.sets.push(DeclaredIn {
                file,
                module,
                decl: s,
            }),
            ast::Decl::Fn(f) => {
                let id = FnId(self.schema.functions.len() as u32);
                self.declare_fn(file, module, &f.name, ValueDef::Function(id));
                self.schema.defs_mut().functions.push(Arc::new(FunctionDef {
                    name: f.name.text.clone(),
                    module,
                    type_params: Vec::new(),
                    params: Vec::new(),
                    written: f.params.iter().map(|p| p.ty.clone()).collect(),
                    result: Ty::Unit,
                    body: f.body.clone(),
                    stored: None,
                    indexes: Vec::new(),
                    file,
                    span: f.span,
                }));
                d.fns.push(DeclaredAs {
                    file,
                    module,
                    id,
                    decl: f,
                });
            }
            ast::Decl::Constraint(c) => {
                let id = self.schema.constraints.len() as u32;
                self.declare_value(file, module, &c.name, ValueDef::Constraint(id));
                self.schema
                    .defs_mut()
                    .constraints
                    .push(Arc::new(ConstraintDef {
                        name: c.name.text.clone(),
                        module,
                        query: c.query.clone(),
                        file,
                    }));
            }
            ast::Decl::Check(c) => {
                let id = (self.schema.checks.len() + d.checks.len()) as u32;
                self.declare_value(file, module, &c.name, ValueDef::Check(id));
                d.checks.push(DeclaredIn {
                    file,
                    module,
                    decl: c,
                });
            }
            ast::Decl::Aggregate(a) => {
                let id = self.schema.aggregates.len() as u32;
                self.declare_fn(file, module, &a.name, ValueDef::Aggregate(id));
                self.schema
                    .defs_mut()
                    .aggregates
                    .push(Arc::new(AggregateDef {
                        name: a.name.text.clone(),
                        module,
                        decl: (**a).clone(),
                        params: Vec::new(),
                        result: Ty::Unit,
                        state: Ty::Unit,
                        file,
                    }));
            }
            ast::Decl::Store(s) => d.stores.push(DeclaredIn {
                file,
                module,
                decl: s,
            }),
        }
    }

    fn declare_type(
        &mut self,
        file: FileId,
        module: ModuleId,
        t: &'a ast::TypeDecl,
        d: &mut Declared<'a>,
    ) {
        let prelude = file == FileId::PRELUDE;
        let id = TypeId(self.schema.types.len() as u32);
        if !prelude {
            self.check_type_name(file, &t.name, d.principal.is_some());
        }
        if !prelude && t.name.text == PRINCIPAL {
            d.principal = Some(PrincipalAt {
                def: id,
                file,
                span: t.name.span,
            });
        } else if Arc::make_mut(&mut self.schema.defs_mut().modules[module.0 as usize])
            .types
            .insert(t.name.text.as_str().into(), id)
            .is_some()
        {
            self.err(
                file,
                t.name.span,
                format!("type `{}` is declared twice", t.name.text),
            );
        }
        let skeleton = self.type_skeleton(id, module, file, t);
        self.schema.defs_mut().types.push(Arc::new(skeleton));
        d.types.push(DeclaredAs {
            file,
            module,
            id,
            decl: t,
        });
    }

    fn declare_relation(
        &mut self,
        file: FileId,
        module: ModuleId,
        r: &'a ast::RelationDecl,
        d: &mut Declared<'a>,
    ) {
        let engine = file.is_engine();
        let id = RelId((self.schema.relations.len() + d.relations.len()) as u32);
        let home = match &r.name.module {
            Some(m) if engine => self.module_id(&m.text, true),
            Some(_) => {
                self.err(
                    file,
                    r.name.span(),
                    "a relation name is qualified only in the engine's own declarations",
                );
                module
            }
            None => module,
        };
        self.declare_value(file, home, &r.name.name, ValueDef::Relation(id));
        d.relations.push(DeclaredRelation {
            file,
            module,
            declared_in: home,
            id,
            decl: r,
        });
    }
}

fn key_targets<'a>(ty: &Ty, k: &'a str, out: &mut Vec<(usize, &'a str)>) {
    if let Ty::Key {
        rel: RelRef::Declared(r),
        ..
    } = ty
    {
        out.push((r.0 as usize, k));
    }
    for c in ty.children() {
        key_targets(c, k, out);
    }
}

/// Returns whether a path of key fields, `held` giving those of a relation, leads from relation
/// `at` to `to`, left in `path` as each relation, its key field and the relation that field
/// references.
fn cycle<'a>(
    held: &dyn Fn(usize) -> Vec<(usize, &'a str)>,
    to: usize,
    at: usize,
    seen: &mut BTreeSet<usize>,
    path: &mut Vec<(usize, &'a str, usize)>,
) -> bool {
    for (t, k) in held(at) {
        path.push((at, k, t));
        if t == to || seen.insert(t) && cycle(held, to, t, seen, path) {
            return true;
        }
        path.pop();
    }
    false
}
