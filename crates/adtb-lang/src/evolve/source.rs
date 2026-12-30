use super::*;
use crate::ids::Space;
use crate::limit;
use crate::span::DiagKind;

/// A source migrated, with what the model gave.
pub(super) struct Migrating {
    pub(super) source: Source,
    pub(super) compiled: Compiled<Schema>,
    pub(super) got: model::Migrated,
}

impl Source {
    /// Returns the source of a schema declared directly, every constructor enabled at version 0.
    pub fn new(decls: Vec<SourceDecl>) -> Result<Source, Vec<FileDiag>> {
        let mut src = Source {
            modules: decls.iter().map(|d| d.module.clone()).collect(),
            decls,
            ..Source::default()
        };
        let (built, files) = (src.built()?, src.files()?);
        src.placed = Placed::first(&built, &files, &mut src.next);
        src.ids = src.placed.keys(&built, &files).map_err(unplaced)?;
        let schema = src.schema()?;
        let enabled = State {
            stage: Stage::Enabled,
            since: 0,
        };
        for (r, rel) in schema.ids().relation_ids() {
            if schema.is_engine(r) {
                continue;
            }
            for c in stated_ctors(schema.ty(schema.relation(r).elem_def)) {
                if let Some(ctor) = schema.ids().ctor_id(c) {
                    src.states.insert((rel, ctor), enabled);
                }
            }
        }
        for t in &schema.types {
            if schema.module(t.module).engine {
                continue;
            }
            for c in stated_ctors(t) {
                if let Some(ctor) = schema.ids().ctor_id(c) {
                    src.value_states.insert(ctor, enabled);
                }
            }
        }
        Ok(src)
    }

    /// Returns the source with declarations `decls` and its other parts, each object of `decls`
    /// taking the next catalog id of its space. The source holds no ids while `decls` do not
    /// build, nor when their objects build but take no ids, and then it holds why.
    pub fn with_decls(&self, decls: Vec<SourceDecl>) -> Source {
        let mut out = Source {
            decls,
            ids: BTreeMap::new(),
            placed: Placed::default(),
            lifted: None,
            ..self.clone()
        };
        if let (Ok(built), Ok(files)) = (out.built(), out.files()) {
            let placed = Placed::first(&built, &files, &mut out.next);
            match placed.keys(&built, &files) {
                Ok(ids) => (out.placed, out.ids) = (placed, ids),
                Err(why) => out.placed = Placed::unbuilt(why),
            }
        }
        out
    }

    /// Returns the module files of the declarations, file `i` holding declaration `i`.
    pub fn files(&self) -> Result<Vec<schema::File>, Vec<FileDiag>> {
        self.parsed.files(&self.decls, self.decls.len())
    }

    /// The text of file `file` of [`Source::files`], module header included.
    pub fn file_text(&self, file: FileId) -> String {
        self.decl(file).file_text()
    }

    /// Build the schema, with the catalog ids and write states the source holds.
    pub fn schema(&self) -> Result<Schema, Vec<FileDiag>> {
        let (built, files) = (self.built()?, self.files()?);
        let ids = self.placed.of(&built, &files).map_err(unplaced)?;
        Ok(built.relabelled(&|_| ids.clone(), &self.write_states()))
    }

    fn write_states(&self) -> schema::States {
        let mut states = schema::States::default();
        for (&(r, c), s) in &self.states {
            states.set_relation(r, c, s.stage);
        }
        for (&c, s) in &self.value_states {
            states.set_value(c, s.stage);
        }
        states
    }

    /// Returns this source, which keeps what a migration of `of`'s log dropped, with the log of `of`,
    /// the ids `of` gives each index and constraint its last migration made, and the counters past
    /// those of both.
    ///
    /// Fail naming the id when `of` gives an index of its own the id of one only this source has.
    pub fn numbered_as(&self, of: &Source) -> Result<Source, String> {
        let shown = |ds: Vec<FileDiag>| ds.into_iter().map(|d| d.diag.message).collect::<String>();
        let mut out = self.clone();
        out.log.clone_from(&of.log);
        let made = |space: &Space, id: u64| {
            (of.log.last()).is_none_or(|l| l.before().next.get(space).is_none_or(|n| id >= *n))
        };
        for (space, n) in &of.next {
            let own = out.next.entry(*space).or_default();
            *own = (*own).max(*n);
        }
        for space in [Space::Index, Space::Constraint] {
            let of_space = |(k, _): &(&ObjectKey, &u64)| k.kind().space() == space;
            let taken: BTreeSet<u64> = of.ids.iter().filter(of_space).map(|(_, id)| *id).collect();
            let mut to = BTreeMap::new();
            for (key, &id) in out.ids.iter().filter(of_space) {
                let new = match of.ids.get(key) {
                    _ if !made(&space, id) => id,
                    Some(new) => *new,
                    None if !taken.contains(&id) => id,
                    None if space == Space::Index => {
                        return Err(format!("another index takes id {id}"));
                    }
                    None => {
                        let next = out.next.entry(space).or_default();
                        *next += 1;
                        *next - 1
                    }
                };
                to.insert(id, new);
            }
            if to.iter().all(|(a, b)| a == b) {
                continue;
            }
            let (built, files) = (out.built().map_err(shown)?, out.files().map_err(shown)?);
            out.placed = out.placed.renumbered(space, &to);
            out.ids = out.placed.keys(&built, &files)?;
            out.lifted = None;
        }
        Ok(out)
    }

    /// Returns the schema [`Source::schema`] builds, committed.
    ///
    /// Fail with `Unbuilt` when the source does not build, and with `Unsettled` when a migration
    /// is being applied to it (`expecting` was called and `settled` was not) or its schema leaves
    /// an object without a catalog id.
    pub fn committed(&self) -> Result<Committed, Uncommitted> {
        let schema = self.schema().map_err(Uncommitted::Unbuilt)?;
        Committed::new(schema).ok_or(Uncommitted::Unsettled)
    }

    /// Returns the inputs of the build of the declarations.
    pub(super) fn inputs(&self) -> memo::BuildInputs {
        memo::BuildInputs::new(
            self.decls.clone(),
            self.modules.clone(),
            self.ahead_inputs(),
        )
    }

    /// Build the schema the declarations state, its ids those of declaration order.
    pub(super) fn built(&self) -> Result<Arc<Schema>, Vec<FileDiag>> {
        Ok(self
            .memo
            .built(self.inputs(), &self.parsed)?
            .schema()
            .clone())
    }

    /// Prepare the source for the operators `ops` of a migration of `module`, applied one at a
    /// time: a `Key r` type may name a relation variable that a later one of them adds.
    ///
    /// Call `settled` after the last of them.
    pub fn expecting(&mut self, module: &str, ops: &[Operator]) {
        self.ahead = expected::adds(module, ops, Adder::Operator);
    }

    /// End the migration `expecting` prepared the source for, keeping the name of each relation
    /// variable a refused operator would have added bound, poisoned.
    pub fn settled(&mut self) {
        self.keep_refused();
    }

    /// Build and type check a schema a database holds, which charges no text.
    pub fn check(&self) -> Result<Compiled<Schema>, Vec<FileDiag>> {
        limit::uncharged(|| self.check_new())
    }

    /// Build and type check the schema new text states or changes, charging the text this thread
    /// compiles.
    pub fn check_new(&self) -> Result<Compiled<Schema>, Vec<FileDiag>> {
        check::check_schema(self.schema()?)
    }

    pub(super) fn parsed(&self, i: usize) -> Option<Decl> {
        let text = self.file_text(FileId::at(i));
        parse_schema(&text, Options { elisions: true })
            .ok()
            .ok()
            .and_then(|f| f.decls.into_iter().next())
    }

    pub(super) fn find(&self, kind: &str, module: &str, name: &str) -> Option<usize> {
        (0..self.decls.len()).find(|&i| {
            self.decls[i].module == module
                && self.parsed(i).is_some_and(|d| {
                    let (k, n) = key_of(&d);
                    k == kind && n == name
                })
        })
    }

    /// The byte range of `span`, of declaration `i`'s file, in its text without the header.
    pub(super) fn local(&self, i: usize, span: Span) -> Range<usize> {
        let h = header(&self.decls[i].module).len();
        span.start as usize - h..span.end as usize - h
    }

    /// Apply a migration, numbered one past the current version, and recheck the result.
    /// Refuse an operator whose steps over the rows fail.
    pub fn migrate(&self, m: &MigrationFile, text: &str) -> Result<Source, Failed> {
        self.migrate_keeping(m, text, &[])
    }

    /// Apply migration text the log does not hold yet as [`Source::migrate`] does, and refuse
    /// what only new text may not state: a `revert` fill no inverse takes, a split carrying a check
    /// that reads a field the split does not hold whole under one name, and an operator giving a
    /// type the name `Principal` past the first migration but a `revert` putting back the first's.
    pub fn accept(&self, m: &MigrationFile, text: &str) -> Result<Source, Failed> {
        self.migrating(m, text, &[], true, false)
            .map(|Migrating { source: s, .. }| s)
    }

    /// Apply a migration as [`Source::migrate`] does, putting back after each operator every
    /// constraint and check of `kept` it removes, as it was before that operator and with its
    /// catalog id, and leaving each unique of `kept` in place of one a `drop unique` drops or an
    /// operator adds again.
    pub fn migrate_keeping(
        &self,
        m: &MigrationFile,
        text: &str,
        kept: &[Kept],
    ) -> Result<Source, Failed> {
        self.migrating(m, text, kept, false, false)
            .map(|Migrating { source: s, .. }| s)
    }

    /// Apply migration `m` as [`Source::migrate_keeping`] does, refusing as [`Source::accept`]
    /// does when `new_text`, naming its text when `naming`. Returns the source it leaves,
    /// checked, and the migration as the model applied it.
    pub(super) fn migrating(
        &self,
        m: &MigrationFile,
        text: &str,
        kept: &[Kept],
        new_text: bool,
        naming: bool,
    ) -> Result<Migrating, Failed> {
        let mut got =
            model::migrated(self, m, text, kept, new_text, naming).map_err(Failed::Broken)?;
        let refusals = got.refusals(m);
        let mut next = got.source();
        next.settled();
        let checked = match got.take_compiled() {
            Some(compiled) => {
                compared!(STEPS, {
                    let own = next.schema().expect("a source whose model checks builds");
                    assert!(
                        own == *compiled.schema(),
                        "a model checks its source's schema"
                    );
                });
                Ok(compiled)
            }
            None => next.check_new(),
        };
        let failing = got.applies().then(|| got.failing_steps(m)).flatten();
        if got.applies()
            && failing.is_none()
            && let Ok(checked) = checked
        {
            let logged = Logged::new(
                next.version,
                m.module.text.clone(),
                text.to_string(),
                m.operators.clone(),
                Arc::new(Source {
                    memo: memo::BuiltMemo::default(),
                    lifted: None,
                    ..self.clone()
                }),
            );
            next.lifted = got.lifted();
            next.log.push(match got.names() {
                Some(Ok(names)) => logged.resolved_as(got.resolved(), names.clone()),
                Some(Err(_)) | None => logged,
            });
            return Ok(Migrating {
                source: next,
                compiled: checked,
                got,
            });
        }
        // A text spent past its allowance is refused once, by the first pass that ran out.
        let spent = refusals.iter().any(|(_, d)| d.kind == DiagKind::Spent);
        let ds: Vec<FileDiag> = checked
            .err()
            .into_iter()
            .flatten()
            .filter(|d| {
                d.diag.kind != DiagKind::Poisoned && (d.diag.kind != DiagKind::Spent || !spent)
            })
            .collect();
        let (mut blame, rechecked) = got.ledger(&refusals, &ds);
        let mut operators: Vec<Diag> = refusals.into_iter().map(|(_, d)| d).collect();
        let mut unstepped = None;
        if let Some((k, why)) = failing {
            unstepped = Some(k);
            operators.push(why);
            blame.push(k);
        }
        let mut recheck = Vec::new();
        for (d, by) in ds.iter().zip(rechecked) {
            if let Some(k) = by {
                recheck.push(d.clone());
                blame.push(k);
            }
        }
        let first = match blame.first() {
            Some(&k) => k,
            None => {
                let Some(last) = m.operators.last() else {
                    return Err(Failed::Broken(Diag::new(
                        Span::default(),
                        "a migration of no operators does not check",
                    )));
                };
                operators.push(got.unchecked(last.span).ok_or_else(|| {
                    Failed::Broken(Diag::new(
                        last.span,
                        "a migration whose declarations check is refused with no reason",
                    ))
                })?);
                blame.push(m.operators.len() - 1);
                m.operators.len() - 1
            }
        };
        let mut refusal = Refusal::new(operators, blame, unstepped.unwrap_or(first));
        refusal.recheck = recheck;
        refusal.result = Some(Box::new(next));
        Err(Failed::Refused(refusal))
    }
}

/// Returns the internal failure `why` of a source's catalog ids.
fn unplaced(why: String) -> Vec<FileDiag> {
    vec![FileDiag {
        file: FileId::EMPTY_MODULE,
        diag: Diag::internal(Span::default(), why),
    }]
}

/// Returns the constructors of `t` that hold write states: none of a newtype.
pub(super) fn stated_ctors(t: &schema::TypeDef) -> Vec<schema::CtorRef> {
    match t.kind {
        TypeDefKind::Newtype { .. } => Vec::new(),
        TypeDefKind::Sum { .. } => t.ctor_refs().collect(),
    }
}
