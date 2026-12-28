use super::build::{Declared, DeclaredAs, DeclaredRelation};
use super::*;

impl Schema {
    /// Returns the schema built from the files this one was, each file of `again` in place of the
    /// one of its id, then `added`, the relation variables `ahead` lists added later, with the ids
    /// and write states of this schema. Returns `None` when only a build of every file says what
    /// they declare: one of them is refused, declares `Principal` or changes an object other
    /// declarations are resolved by.
    ///
    /// Preconditions:
    /// - `added` declare only in modules this schema holds.
    /// - A file of `again` declares what the one of its id did: a type, a function or an aggregate
    ///   written as it was, or a relation variable of the same name, element type and key.
    /// - `again` holds each file naming a relation variable `added` declares and this schema
    ///   takes as added later.
    pub(crate) fn extended(
        &self,
        again: &[File],
        added: &[File],
        ahead: &[Ahead],
    ) -> Option<Schema> {
        let mut b = Builder {
            again,
            ..Builder::over(self.defs.clone(), added, ahead)
        };
        b.schema.ids = self.ids.clone();
        let defs = b.schema.defs_mut();
        defs.ahead.clear();
        defs.late_sels.clear();
        defs.poisoned.clear();
        defs.poisoned_types.clear();
        let d = b.collect();
        if d.principal.is_some() {
            return None;
        }
        b.resolve(d);
        b.diags.is_empty().then_some(b.schema)
    }
}

impl Schema {
    /// Returns the files of the declarations that name a selection of
    /// constructors only the migration's end, or a named set added before it, resolves.
    pub(crate) fn selecting_late(&self) -> Vec<FileId> {
        let late = |t: &Ty| {
            let late = |t: &Ty| {
                matches!(
                    t,
                    Ty::Key {
                        ctors: KeyCtors::Late(_),
                        ..
                    }
                )
            };
            t.mentions(&late)
        };
        let signed =
            |ps: &[(String, Ty)], result: &Ty| ps.iter().any(|(_, t)| late(t)) || late(result);
        let types = self
            .types
            .iter()
            .filter(|t| t.field_refs().any(|(_, f)| late(&f.ty)));
        let functions = self
            .functions
            .iter()
            .filter(|f| signed(&f.params, &f.result));
        let aggregates =
            (self.aggregates.iter()).filter(|a| signed(&a.params, &a.result) || late(&a.state));
        let ranged = |r: &RelationDef| late(&r.elem) || r.computed.iter().any(|c| late(&c.ty));
        let relations = self.relations.iter().filter(|r| ranged(r));
        (types.map(|t| t.file))
            .chain(relations.map(|r| r.file))
            .chain(functions.map(|f| f.file))
            .chain(aggregates.map(|a| a.file))
            .collect()
    }
}

impl<'a> Builder<'a> {
    /// Add to `d` each declaration of the files to build again, under the id it holds.
    pub(super) fn redeclare(&mut self, d: &mut Declared<'a>) {
        for (file, sf) in self.again {
            let (file, module) = (*file, self.schema.module_named(&sf.module.text));
            let module = module.expect("a file built again is of a module the schema holds");
            for decl in &sf.decls {
                self.redeclare_one(file, module, decl, d);
            }
        }
    }

    fn redeclare_one(
        &mut self,
        file: FileId,
        module: ModuleId,
        decl: &'a ast::Decl,
        d: &mut Declared<'a>,
    ) {
        let value =
            |b: &Self, name: &ast::Ident| b.schema.module(module).values.get(&name.text).copied();
        match decl {
            ast::Decl::Type(t) => {
                if let Some(&id) = self.schema.module(module).types.get(&t.name.text) {
                    d.types.push(DeclaredAs {
                        file,
                        module,
                        id,
                        decl: t,
                    });
                }
            }
            ast::Decl::Relation(r) => {
                if let Some(ValueDef::Relation(id)) = value(self, &r.name.name) {
                    let held = &mut self.schema.defs_mut().relations[id.0 as usize];
                    Arc::make_mut(held).span = r.span;
                    d.relations.push(DeclaredRelation {
                        file,
                        module,
                        declared_in: module,
                        id,
                        decl: r,
                    });
                }
            }
            ast::Decl::Fn(f) => {
                if let Some(ValueDef::Function(id)) = value(self, &f.name) {
                    d.fns.push(DeclaredAs {
                        file,
                        module,
                        id,
                        decl: f,
                    });
                }
            }
            ast::Decl::Aggregate(a) => {
                if let Some(ValueDef::Aggregate(i)) = value(self, &a.name) {
                    d.aggregates.push(i as usize);
                }
            }
            ast::Decl::Set(_)
            | ast::Decl::Constraint(_)
            | ast::Decl::Check(_)
            | ast::Decl::Store(_) => {}
        }
    }
}
