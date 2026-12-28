use std::ops::Range;
use std::sync::Arc;

use super::lift::Lifting;
use super::op::{Res, broken, refuse_first};
use super::slots::{Found, implied_key};
use super::*;
use crate::ast::{self, MigrationFile};
use crate::canon::{self, Names, Unnamed, canonical_term};
use crate::check;
use crate::elab::FileRef;
use crate::evolve::memo::BuildInputs;
use crate::evolve::{ELEMENT_REFS, Placed, SourceDecl, each_type, walk_type};
use crate::ids::CatalogIds;
use crate::ids::Slot;
use crate::lex::{Tok, lex};
use crate::resolve::{Visible, lookup_type, lookup_value};
use crate::schema::{
    Adder, Ahead, AheadKind, AheadRelation, AheadState, File, Object, PRELUDE, Schema, keyed,
    objects, placing,
};
use crate::span::Diag;
use crate::span::{FileDiag, FileId, Span};
use crate::types::ModuleId;

impl Placed {
    fn new(objs: &[Object], ids: impl IntoIterator<Item = Option<u64>>) -> Placed {
        Placed(Ok(objs.iter().map(|o| o.slot().clone()).zip(ids).collect()))
    }

    /// Returns the ids of a schema declared directly, built from `files`: each object of its user
    /// modules the next id of its space `next` gives, in creation order.
    pub(in crate::evolve) fn first(
        schema: &Schema,
        files: &[File],
        next: &mut BTreeMap<Space, u64>,
    ) -> Placed {
        let objs = objects(schema, files, None, &|_| true);
        let ids = placing(&objs, &|_| None, &|_| None, &BTreeMap::new(), next);
        Placed::new(&objs, ids.into_iter().map(Some))
    }

    /// Returns the ids of `schema`, its own but for the objects of its user modules, which take
    /// the ids of `placed`.
    fn ids(schema: &Schema, placed: &[(Slot, Option<u64>)]) -> CatalogIds {
        schema.ids().placed(placed)
    }

    /// Returns the ids for `schema`, built from `files`.
    ///
    /// Fail naming the first object where the objects of `schema` differ from those of the
    /// build that gave the ids, or with why that build failed.
    pub(in crate::evolve) fn of(
        &self,
        schema: &Schema,
        files: &[File],
    ) -> Result<CatalogIds, String> {
        let placed = self
            .0
            .as_ref()
            .map_err(|why| format!("the model's build of the declarations failed: {why}"))?;
        let now: Vec<Slot> = objects(schema, files, None, &|_| true)
            .iter()
            .map(|o| o.slot().clone())
            .collect();
        let held = placed.iter().map(|(s, _)| Some(s));
        let built = now.iter().map(Some);
        let at = held
            .chain(std::iter::repeat(None))
            .zip(built.chain(std::iter::repeat(None)))
            .take(now.len().max(placed.len()))
            .find(|(a, b)| a != b);
        match at {
            None => Ok(Placed::ids(schema, placed)),
            Some((held, built)) => Err(format!(
                "the source holds catalog ids for object {held:?} where its build declares {built:?}"
            )),
        }
    }

    /// Returns the key and the id of each object of `schema`, built from `files` with these ids.
    pub(in crate::evolve) fn keys(
        &self,
        schema: &Schema,
        files: &[File],
    ) -> Result<BTreeMap<ObjectKey, u64>, String> {
        let ids = self.of(schema, files)?;
        let objs = objects(schema, files, Some(ELEMENT_REFS), &|_| true);
        let keys = keyed(&objs, &|s| ids.slot_id(s));
        Ok(keys
            .ok_or("an object of the declarations has no catalog id")?
            .into_iter()
            .collect())
    }

    /// Returns the ids of a build of the model that failed with `why`.
    pub(in crate::evolve) fn unbuilt(why: String) -> Placed {
        Placed(Err(why))
    }
}

/// The migration being applied.
pub(super) struct Run<'a> {
    module: &'a str,
    text: &'a str,
    /// The operator being applied, and its span.
    at: usize,
    span: Span,
    /// What the operator being applied wrote beside the model.
    wrote: Wrote,
    /// Each declaration or field an applied operator wrote naming what only the migration's end
    /// resolves, by the operator.
    late: Vec<(usize, Late)>,
    /// Whether the log does not yet hold the migration.
    new_text: bool,
    /// Whether the run applies the migration's own operators, whose copies of its text are
    /// named; false for the operators of an inverse.
    copying: bool,
    /// The names the fills, routings, grants and scripts of its applied operators resolve, by
    /// span of the text.
    noted: Names,
}

/// What one operator wrote beside the model it applies to.
#[derive(Default)]
struct Wrote {
    late: Vec<Late>,
    noted: Names,
    /// The ranges of the text it copied into the declarations.
    copied: Vec<Range<usize>>,
    /// The steps of the operator, a `revert`.
    reverted: Option<revert::Steps>,
}

/// What an operator wrote naming what only the migration's end resolves.
#[derive(Clone, Copy, Debug)]
pub(super) enum Late {
    /// A declaration it added.
    Decl(Item),
    /// A field it added, or whose delete action it altered when `action_only`.
    Field { field: u64, action_only: bool },
    /// A constructor it added or made, from its name through its record when `record`.
    Ctor { ctor: u64, record: bool },
    /// A default it added, by its relation variable and id.
    Default { relation: u64, default: u64 },
    /// A computed field it added, by its relation variable and id.
    Computed { relation: u64, computed: u64 },
    /// A clause it added or changed, whose resolved form the model does not give late.
    Unresolved,
    /// A declaration it added while the declarations did not build, by its key in
    /// [`Model::held`].
    Held(u64),
    /// An arm it wrote while the declarations did not build, by its key in [`Model::arms`], the
    /// `nth` arm clause of the operator.
    Arm { key: u64, nth: usize },
    /// The constructors it made while the declarations did not build, from the name of `first`
    /// through the record of `last` when `record`.
    Ctors { first: u64, last: u64, record: bool },
    /// A unique or index it added while the declarations did not build, by its relation
    /// variable and id.
    Index { relation: u64, index: u64 },
}

/// What the first build after it gave a unique, index or default an operator added while the
/// declarations did not build: the canonical form of its fields or value, and the constructors
/// and named sets it ranges over.
#[derive(Clone, Debug)]
pub(super) struct Gave {
    canonical: Option<String>,
    clauses: Vec<crate::evolve::Clause>,
}

impl Gave {
    pub(super) fn new(canonical: Option<String>, clauses: Vec<crate::evolve::Clause>) -> Gave {
        Gave { canonical, clauses }
    }

    pub(super) fn canonical(&self) -> Option<&String> {
        self.canonical.as_ref()
    }

    pub(super) fn into_parts(self) -> (Option<String>, Vec<crate::evolve::Clause>) {
        (self.canonical, self.clauses)
    }
}

impl<'a> Run<'a> {
    /// Returns the run of migration `m`, whose text is `text`, before its first operator.
    pub(super) fn new(m: &'a MigrationFile, text: &'a str) -> Run<'a> {
        Run {
            module: m.module.text.as_str(),
            text,
            at: 0,
            span: Span { start: 0, end: 0 },
            wrote: Wrote::default(),
            late: Vec::new(),
            new_text: false,
            copying: true,
            noted: Names::default(),
        }
    }

    /// Returns the run of the operators of an inverse, whose copies of its text are not named.
    pub(super) fn nested(self) -> Run<'a> {
        Run {
            copying: false,
            ..self
        }
    }

    /// Returns whether the run names the copies of its text.
    pub(super) fn is_copying(&self) -> bool {
        self.copying
    }

    /// Record the names `refs` resolve in the text, `schema` holding what they name.
    pub(super) fn note(&mut self, schema: &Schema, refs: &[(Span, check::Ref)]) {
        for (span, r) in refs {
            self.wrote.noted.note(schema, *span, r);
        }
    }

    /// Record `names`, of the text.
    pub(super) fn note_names(&mut self, names: Names) {
        self.wrote.noted.extend(names);
    }

    /// Returns the names the run recorded.
    pub(super) fn take_noted(&mut self) -> Names {
        std::mem::take(&mut self.noted)
    }

    /// Returns the run, applying text the log does not yet hold when `new_text`.
    pub(super) fn new_text(self, new_text: bool) -> Run<'a> {
        Run { new_text, ..self }
    }

    /// Returns whether the run applies text the log does not yet hold, and so whether a refusal
    /// for new text applies. False under a replay of the log and for the operators of a logged
    /// migration an inverse applies again.
    pub(super) fn is_new_text(&self) -> bool {
        self.new_text
    }

    /// Note that the operator being applied wrote `late`. Returns the empty text its canonical
    /// form holds until the migration's end gives it.
    pub(super) fn late(&mut self, late: Late) -> String {
        self.wrote.late.push(late);
        String::new()
    }

    /// Start applying operator `at`, whose span is `span`.
    pub(super) fn begin(&mut self, at: usize, span: Span) {
        self.at = at;
        self.span = span;
        self.wrote = Wrote::default();
    }

    /// Keep what the operator being applied wrote, it having applied. Returns its steps when it
    /// is a `revert`.
    pub(super) fn keep(&mut self) -> Option<revert::Steps> {
        let wrote = std::mem::take(&mut self.wrote);
        let at = self.at;
        self.late.extend(wrote.late.into_iter().map(|l| (at, l)));
        self.noted.extend(wrote.noted);
        wrote.reverted
    }

    /// Returns `from`, noting that the operator being applied copied that range of the text
    /// into the declarations, when the run names its copies.
    pub(super) fn copied(&mut self, from: Range<usize>) -> Option<Range<usize>> {
        self.copying.then(|| self.wrote.copied.push(from.clone()))?;
        Some(from)
    }

    /// Returns the ranges of the text the operator being applied copied into the declarations.
    pub(super) fn copies(&self) -> &[Range<usize>] {
        &self.wrote.copied
    }

    /// Forget what the operator being applied wrote, it being refused.
    pub(super) fn discard(&mut self) {
        self.wrote = Wrote::default();
    }

    /// Returns what the operators wrote naming what only the migration's end resolves.
    pub(super) fn take_late(&mut self) -> Vec<(usize, Late)> {
        std::mem::take(&mut self.late)
    }

    /// Hold `steps`, those of the `revert` just applied.
    pub(super) fn reverted(&mut self, steps: revert::Steps) {
        self.wrote.reverted = Some(steps);
    }

    /// Returns the module of the migration.
    pub(super) fn module(&self) -> &'a str {
        self.module
    }

    /// Returns the text of the migration.
    pub(super) fn text(&self) -> &'a str {
        self.text
    }

    /// Returns the span of the operator being applied.
    pub(super) fn span(&self) -> Span {
        self.span
    }

    /// Returns the relation variables the builder takes as ones a later operator adds, from
    /// `m`'s.
    pub(super) fn ahead(&self, m: &Model) -> Vec<Ahead> {
        m.ahead_inputs()
    }
}

/// Parsed declarations of a model: the declaration of each file and its text.
pub(super) trait Decls {
    fn decl(&self, file: FileId) -> Option<&ast::Decl>;

    /// Returns the text of file `file`, its module header included.
    fn text(&self, file: FileId) -> &str;
}

/// A model's declarations parsed, whether or not they build.
pub(super) struct Parsed {
    files: Vec<File>,
    texts: Vec<String>,
}

impl Decls for Parsed {
    fn decl(&self, file: FileId) -> Option<&ast::Decl> {
        self.files
            .iter()
            .find(|(f, _)| *f == file)
            .and_then(|(_, sf)| sf.decls.first())
    }

    fn text(&self, file: FileId) -> &str {
        &self.texts[file.get() as usize]
    }
}

impl Model {
    /// Returns the declarations parsed, those that do not parse left out.
    pub(super) fn parsed(&self) -> Parsed {
        let texts: Vec<String> = (0..self.decls.len())
            .map(|i| format!("module {}\n{}", self.decls[i].module, self.print(i)))
            .collect();
        let files = texts
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let f = crate::parse::parse_schema(t, crate::parse::Options { elisions: true })
                    .ok()
                    .ok()?;
                Some((FileId::at(i), Arc::new(f)))
            })
            .collect();
        Parsed { files, texts }
    }
}

impl Decls for Built {
    fn decl(&self, file: FileId) -> Option<&ast::Decl> {
        Built::decl(self, file)
    }

    fn text(&self, file: FileId) -> &str {
        Built::text(self, file)
    }
}

/// A schema built from a model's declarations and the files and texts it was built from.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Built {
    pub(super) schema: Schema,
    pub(super) files: Arc<Vec<File>>,
    pub(super) texts: Arc<Vec<Arc<str>>>,
    /// The files whose objects the build gives their ids, `None` for every one.
    pub(super) given: Option<BTreeSet<FileId>>,
}

/// A `Key` type naming a relation variable a later operator adds: the span of the name, the
/// relation variable's module and what adds it.
struct AheadName {
    span: Span,
    module: ModuleId,
    by: Adder,
}

impl Built {
    pub(super) fn schema(&self) -> &Schema {
        &self.schema
    }

    pub(super) fn into_schema(self) -> Schema {
        self.schema
    }

    /// Returns every object the built declarations declare, in creation order.
    pub(super) fn objects(&self) -> Vec<Object> {
        objects(&self.schema, &self.files, Some(ELEMENT_REFS), &|_| true)
    }

    /// Returns the catalog ids the build gave its objects.
    pub(super) fn placed(&self) -> Placed {
        let objs = objects(&self.schema, &self.files, None, &|_| true);
        Placed::new(
            &objs,
            objs.iter().map(|o| self.schema.ids().slot_id(o.slot())),
        )
    }

    /// Returns the text of file `file`, its module header included.
    pub(super) fn text(&self, file: FileId) -> &str {
        &self.texts[file.get() as usize]
    }

    /// Returns the span of the relation variable name of each `Key` type of file `file` that
    /// names one a later operator adds, with the module of that relation variable and what adds
    /// it.
    fn ahead(&self, file: FileId) -> Vec<AheadName> {
        let (Some(d), Some(module)) = (
            self.decl(file),
            self.file(file)
                .and_then(|sf| self.schema.module_named(&sf.module.text)),
        ) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        each_written_type(d, &mut |t| {
            let ast::TypeKind::Key(_, r) = &t.kind else {
                return;
            };
            let m = match &r.relation.module {
                Some(q) => self.schema.module_named(&q.text),
                None => Some(module),
            };
            let Some(m) = m else { return };
            let name = &r.relation.name;
            let found = self.schema.ahead.iter().find(
                |AheadRelation {
                     module: am,
                     name: n,
                     ..
                 }| *am == m && *n == name.text,
            );
            if let Some(AheadRelation { by, .. }) = found
                && !self
                    .schema
                    .relations
                    .iter()
                    .any(|x| x.module == m && x.name == name.text)
            {
                out.push(AheadName {
                    span: name.span,
                    module: m,
                    by: *by,
                });
            }
        });
        out
    }

    /// Returns the names of file `file`, as [`Source::names`] gives them.
    pub(super) fn names(&self, file: FileId) -> Names {
        let mut names = Names::default();
        if let Some(sf) = self.file(file) {
            let module = self.schema.module_named(&sf.module.text).unwrap_or(PRELUDE);
            for d in &sf.decls {
                canon::decl_names(&self.schema, module, d, &mut names);
            }
        }
        for FileRef { span, to: r, .. } in check::refs_in(&self.schema, file) {
            names.note(&self.schema, span, &r);
        }
        for AheadName {
            span, module: m, ..
        } in self.ahead(file)
        {
            names.qualify(&self.schema, span, m);
        }
        names
    }

    pub(super) fn ahead_ranges(&self, file: FileId) -> Vec<(Range<usize>, Adder)> {
        self.ahead(file)
            .into_iter()
            .map(|AheadName { span, by: k, .. }| (span.range(), k))
            .collect()
    }

    fn file(&self, file: FileId) -> Option<&ast::SchemaFile> {
        let (_, sf) = (self.files.get(file.get() as usize)).filter(|(f, _)| *f == file)?;
        Some(sf)
    }

    pub(super) fn decl(&self, file: FileId) -> Option<&ast::Decl> {
        self.file(file)?.decls.first()
    }

    /// Returns whether the build gives the objects of file `file` their ids.
    fn gives(&self, file: FileId) -> bool {
        self.given.as_ref().is_none_or(|fs| fs.contains(&file))
    }

    /// Returns the canonical form of file `file`'s declaration, names as they resolve there, or
    /// the first name of it that does not resolve there.
    pub(super) fn canonical(&self, file: FileId) -> Res<Result<String, Unnamed>> {
        let Some(d) = self.decl(file) else {
            return broken("a declaration the model printed does not parse");
        };
        Ok(canonical_term(self.text(file), d.span(), &self.names(file)))
    }

    /// Returns the errors of checking the schema in file `file`, a declaration an operator
    /// writes, judged as declaration text.
    pub(super) fn errors_in(&self, file: FileId) -> Vec<Diag> {
        check::judge_file(&self.schema, file)
    }

    /// Returns the errors of checking the schema.
    pub(super) fn errors(&self) -> Vec<FileDiag> {
        judged_in_migration(&self.schema).err().unwrap_or_default()
    }

    /// Returns the errors of checking the schema in a file `read` takes at a name that denotes
    /// no value, type or constructor of the schema from its file's module.
    ///
    /// Errors: `Fail::Broken` naming an error of such a file whose span lies outside it.
    pub(super) fn unbound(&self, read: impl Fn(FileId) -> bool) -> Res<Vec<FileDiag>> {
        let mut out = Vec::new();
        for d in self.errors().into_iter().filter(|d| read(d.file)) {
            if self.names_nothing(&d)? {
                out.push(d);
            }
        }
        Ok(out)
    }

    fn names_nothing(&self, d: &FileDiag) -> Res<bool> {
        let written = self
            .texts
            .get(d.file.get() as usize)
            .and_then(|text| Some((text, text.get(d.diag.span.range())?)));
        let Some((text, written)) = written else {
            return broken(format!(
                "a checker error at {:?} lies outside file {}: {}",
                d.diag.span,
                d.file.get(),
                d.diag.message
            ));
        };
        let module = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("module "))
            .and_then(|m| self.schema.module_named(m.trim()));
        let (Some(name), Some(module)) = (qname(written), module) else {
            return Ok(false);
        };
        let (s, vis) = (&self.schema, Visible::module(module));
        Ok(lookup_value(s, &vis, &name).is_err()
            && lookup_type(s, &vis, &name).is_err()
            && (name.module.is_some()
                || !s
                    .types
                    .iter()
                    .any(|t| t.ctors().iter().any(|c| c.name == name.name.text))))
    }
}

/// Returns `text` as a name, qualified or not, when it is one.
fn qname(text: &str) -> Option<ast::QName> {
    let toks: Vec<_> = lex(text)
        .0
        .into_iter()
        .filter(|t| t.tok != Tok::Eof)
        .collect();
    let ident = |t: &crate::lex::Token| {
        matches!(t.tok, Tok::Lower | Tok::Upper).then(|| ast::Ident {
            text: text[t.span.range()].to_string(),
            span: t.span,
        })
    };
    match toks.as_slice() {
        [n] => Some(ast::QName {
            module: None,
            name: ident(n)?,
        }),
        [m, c, n] if c.tok == Tok::ColonColon => Some(ast::QName {
            module: Some(ident(m)?),
            name: ident(n)?,
        }),
        _ => None,
    }
}

impl Model {
    /// Returns the relation variables the builder takes as ones a later operator adds.
    pub(in crate::evolve) fn ahead_inputs(&self) -> Vec<Ahead> {
        let m = self;
        self.ahead
            .iter()
            .filter_map(|e| {
                let (relation, state) = match e.added {
                    Added::Not => (e.name.clone(), AheadState::Pending),
                    Added::Refused if e.kind != AheadKind::Relation => {
                        return Some(Ahead::refused(
                            e.module.clone(),
                            e.name.clone(),
                            e.kind,
                            e.by,
                        ));
                    }
                    Added::Refused => (e.name.clone(), AheadState::Refused),
                    Added::Applying => (e.name.clone(), AheadState::UnlessDeclared),
                    Added::As(r) => {
                        let name = &m.relations.get(&r)?.name;
                        let name = if *name == *e.name {
                            e.name.clone()
                        } else {
                            name.as_str().into()
                        };
                        (name, AheadState::Declared)
                    }
                };
                Some(Ahead::new(e.module.clone(), relation, e.typed, state, e.by))
            })
            .collect()
    }

    /// Returns the id of each object of the files of `built` that `within` takes: each object a
    /// declaration of the model holds the model's id, and every other the id `known` holds for its
    /// key, else the next id of its space `next` gives, in creation order. An object takes a next
    /// id at the first build that has it: an object of a declaration an `add` operator builds or
    /// holds, and an object no operator makes, which is an index a reference field implies or a
    /// field of a stored view. An object of another file has the id `built` holds for it.
    pub(super) fn assigned(
        &self,
        built: &Built,
        within: &dyn Fn(FileId) -> bool,
        known: &BTreeMap<ObjectKey, u64>,
        next: &mut BTreeMap<Space, u64>,
    ) -> Vec<(Slot, Option<u64>)> {
        let Built { schema, files, .. } = built;
        let placed: BTreeMap<Slot, u64> = self.placed(schema, within).into_iter().collect();
        let objs = objects(schema, files, Some(ELEMENT_REFS), within);
        let outside = |s: &Slot| schema.ids().slot_id(s);
        let ids = placing(&objs, &|s| placed.get(s).copied(), &outside, known, next);
        (objs.iter().map(|o| o.slot().clone()))
            .zip(ids.into_iter().map(Some))
            .collect()
    }

    /// Returns the inputs of the build of the declarations and `more` after them, the relation
    /// variables `ahead` lists added later.
    fn inputs(&self, more: &[SourceDecl], ahead: &[Ahead]) -> Result<BuildInputs, Vec<FileDiag>> {
        let held = self.printed().map_err(|why| {
            vec![FileDiag {
                file: FileId::EMPTY_MODULE,
                diag: Diag {
                    kind: crate::span::DiagKind::Internal,
                    ..Diag::new(Span::new(0, 0), why)
                },
            }]
        })?;
        Ok(BuildInputs::new(
            held.into_iter().chain(more.iter().cloned()).collect(),
            self.modules.clone(),
            ahead.to_vec(),
        ))
    }

    /// Returns the files of the declarations, declaration `i` file `i`, then one file of each of
    /// `more`, and a file of each module that holds nothing.
    pub(super) fn files(&self, more: &[SourceDecl]) -> Result<Vec<File>, Vec<FileDiag>> {
        self.inputs(more, &[])?.files(&self.parsed)
    }

    /// Build the schema of the declarations and `more` after them. Returns it with the id
    /// counters after the objects no declaration holds an id for took theirs.
    pub(super) fn built(
        &self,
        more: &[SourceDecl],
        ahead: &[Ahead],
    ) -> Result<(Built, BTreeMap<Space, u64>), Vec<FileDiag>> {
        if let Some((built, next)) = self.extended(more, ahead) {
            #[cfg(any(test, feature = "testing"))]
            if crate::sampled::EXTENDED.due() {
                self.same_as_whole(more, ahead, &built, &next);
            }
            if more.is_empty() && next == self.next {
                self.last.hold(self, ahead, &built);
            }
            return Ok((built, next));
        }
        let (built, next) = self.whole(more, ahead)?;
        if more.is_empty() && next == self.next {
            self.last.hold(self, ahead, &built);
        }
        Ok((built, next))
    }

    /// Build as [`Model::built`] does, from the declarations alone.
    pub(super) fn whole(
        &self,
        more: &[SourceDecl],
        ahead: &[Ahead],
    ) -> Result<(Built, BTreeMap<Space, u64>), Vec<FileDiag>> {
        let inputs = self.inputs(more, ahead)?;
        let texts = inputs.texts().into_iter().map(Arc::from).collect();
        let (schema, files) = inputs.build(&self.parsed)?.into_parts();
        let mut built = Built {
            schema,
            files,
            texts: Arc::new(texts),
            given: None,
        };
        let mut known = self.held_ids.clone();
        known.extend(self.rules.iter().map(|(k, &id)| (k.clone(), id)));
        let mut next = self.next.clone();
        let placed = self.assigned(&built, &|_| true, &known, &mut next);
        let ids = Placed::ids(&built.schema, &placed);
        built.schema = built.schema.labelled(ids, &self.schema_states());
        Ok((built, next))
    }

    /// Hold in `src`'s memo the last build of this model, when it is one of the declarations of
    /// `src`, which this model prints.
    pub(super) fn seeded(&self, src: Source) -> Source {
        if let Some(built) = self.last.of(self, &src.ahead_inputs()) {
            src.memo.put(src.inputs(), built);
        }
        src
    }

    /// Build as `built` does, the objects no declaration holds an id for taking theirs, and
    /// give every clause of the model the id the schema gives it.
    pub(super) fn build_adopting(
        &mut self,
        more: &[SourceDecl],
        ahead: &[Ahead],
    ) -> Result<Built, Vec<FileDiag>> {
        self.identify();
        let (built, next) = self.built(more, ahead)?;
        self.next = next;
        self.lift_held(&built);
        self.adopt(&built);
        if more.is_empty() {
            self.last.hold(self, ahead, &built);
        }
        self.record_given(&built);
        Ok(built)
    }

    /// Record what `built`, a build the model adopted, gives each key and clause an operator
    /// wrote while the declarations did not build, when no build gave it one before.
    fn record_given(&mut self, built: &Built) {
        for &ComputedOf {
            relation: r,
            field: c,
        } in &self.computed_unbuilt
        {
            if !self.gave_computed.contains_key(&c) && self.relations.contains_key(&r) {
                let canonical = self.computed_canonical(built, r, c);
                self.gave_computed.insert(c, canonical);
            }
        }
        if self.unbuilt_clauses.is_empty() {
            return;
        }
        let mut gave = Vec::new();
        for (&r, rel) in &self.relations {
            for (k, held) in rel.indexes() {
                let Some(id) = held.id() else {
                    continue;
                };
                let key = Space::Index.obj(id);
                if self.unbuilt_clauses.contains(&key) && !self.gave_clauses.contains_key(&key) {
                    let given =
                        Gave::new(self.index_canonical(built, r, k), self.index_scope(r, k));
                    gave.push((key, given));
                }
            }
        }
        for &key in &self.unbuilt_clauses {
            let Obj { space, id: d } = key;
            if space != Space::Default || self.gave_clauses.contains_key(&key) {
                continue;
            }
            if let Some(r) = self.default_holder(d) {
                gave.push((
                    key,
                    Gave::new(self.default_canonical(built, r, d), Vec::new()),
                ));
            }
        }
        self.gave_clauses.extend(gave);
    }

    /// Lift each held declaration in its place from `built`, which the declarations built, and lift
    /// again each declaration whose terms an operator wrote as text.
    ///
    /// Panics:
    /// - A declaration the model printed does not lift from its own build.
    fn lift_held(&mut self, built: &Built) {
        for i in 0..self.decls.len() {
            let Item::Held(kind, key) = self.decls[i].item else {
                continue;
            };
            let file = FileId::at(i);
            let d = built
                .decl(file)
                .expect("a held declaration the declarations built parses");
            let names = built.names(file);
            let ahead = built.ahead_ranges(file);
            let module = self.decls[i].module.clone();
            let fine = self.origins_at(i);
            Lifting::new(
                built.schema(),
                file,
                built.text(file),
                &names,
                &ahead,
                &module,
            )
            .copying(&fine)
            .decl(self, d)
            .unwrap_or_else(|e| panic!("a held declaration lifts once it builds: {e}"));
            let lifted = self.decls.pop().expect("the lifted declaration");
            self.decls[i] = lifted.clone();
            let held = self.held.remove(&key).expect("a held declaration");
            self.naming.lifted(Item::Held(kind, key), lifted.item);
            self.lifted.insert(key, lifted.item);
            if held.enabling {
                self.enable(lifted.item, built, file);
            }
        }
        self.held_ids.clear();
        self.arms_built(built);
        for item in std::mem::take(&mut self.unlifted) {
            if self.decl_at(item).is_some() {
                self.relift(built, item).unwrap_or_else(|e| {
                    panic!("a declaration written as text lifts once it builds: {e:?}")
                });
            }
        }
    }

    /// Give each index a reference field implies, and each constraint the schema generates, the
    /// id `built` gives it. These are the objects no operator makes, which take their ids at the
    /// first build that has them.
    fn adopt(&mut self, built: &Built) {
        let (schema, ids) = (&built.schema, built.schema.ids());
        let rules = rule_keys(schema, &built.files, &|f| built.gives(f))
            .expect("a schema the model adopts holds the id of every constraint it generates");
        if built.given.is_none() {
            self.rules = Arc::new(rules);
        } else if built.given.as_ref().is_some_and(|given| !given.is_empty()) {
            let held = Arc::make_mut(&mut self.rules);
            held.extend(rules);
            held.retain(|_, id| ids.is_rule(*id));
        }
        for i in 0..self.decls.len() {
            let (file, Item::Relation(r)) = (FileId::at(i), self.decls[i].item) else {
                continue;
            };
            if !built.gives(file) {
                continue;
            }
            let Some(rel) = Found::new(schema, file).relation() else {
                continue;
            };
            let field_id = |f| ids.field_id(f).map(u64::from);
            let implied = (schema.implied_indexes(rel).into_iter())
                .filter_map(|x| {
                    let f = x.field_ref();
                    Some((
                        implied_key(schema, &x, |f| field_id(*f))?,
                        ids.implied_id(rel, f)?.raw(),
                    ))
                })
                .collect();
            let m = (self.relations.get_mut(&r)).expect("a declared relation variable");
            m.implied = implied;
        }
    }

    /// Returns the schema of the declarations.
    pub(in crate::evolve) fn schema(&self, ahead: &[Ahead]) -> Result<Schema, Vec<FileDiag>> {
        self.built(&[], ahead).map(|(b, _)| b.into_schema())
    }

    /// Returns whether the declarations check: they name no object that is gone, and build and
    /// check.
    pub(super) fn checks(&self) -> bool {
        self.unchecked(Span::default()).is_none()
    }

    /// Returns the diagnostic at `at` of why the declarations do not check, `None` when they do.
    pub(super) fn unchecked(&self, at: Span) -> Option<Diag> {
        if self.dropped_names() {
            return Some(Diag::new(at, "a declaration names a dropped object"));
        }
        let first = |ds: Vec<FileDiag>| match ds.into_iter().next() {
            Some(d) => Diag { span: at, ..d.diag },
            None => Diag::new(at, "a declaration names a poisoned name"),
        };
        match self.built(&[], &[]) {
            Err(ds) => Some(first(ds)),
            Ok((b, _)) => judged_in_migration(&b.schema).err().map(first),
        }
    }

    /// Build as `build_adopting` does, refusing the operator when the declarations do not build.
    pub(super) fn built_for(&mut self, run: &mut Run) -> Res<Built> {
        let ahead = run.ahead(self);
        self.build_adopting(&[], &ahead).or_else(|ds| unbuilt(&ds))
    }

    /// Returns the schema the model builds now, for an operator's preconditions, refusing the
    /// operator when the declarations do not build.
    pub(super) fn schema_now(&self, run: &mut Run) -> Res<Built> {
        match self.built(&[], &run.ahead(self)) {
            Ok((b, _)) => Ok(b),
            Err(ds) => unbuilt(&ds),
        }
    }
}

/// Returns the id of each constraint `schema`, built from `files`, generates for each file
/// `within` takes, by its key, `None` when one has no id.
pub(super) fn rule_keys(
    schema: &Schema,
    files: &[File],
    within: &dyn Fn(FileId) -> bool,
) -> Option<BTreeMap<ObjectKey, u64>> {
    let rules: Vec<Object> = objects(schema, files, None, within)
        .into_iter()
        .filter(|o| matches!(o.slot(), Slot::Rule(_)))
        .collect();
    let ids = schema.ids();
    Some(keyed(&rules, &|s| ids.slot_id(s))?.into_iter().collect())
}

/// Check `schema` as every check a migration's model runs does: the migration judges whether two
/// uniques or two indexes of a relation variable are one.
pub(super) fn checked_in_migration<S: check::AsSchema>(
    schema: S,
) -> Result<check::Compiled<S>, Vec<FileDiag>> {
    check::checked_as(schema, check::Judged::ByMigration)
}

/// Returns why `schema` does not check, as [`checked_in_migration`] judges it.
pub(super) fn judged_in_migration(schema: &Schema) -> Result<(), Vec<FileDiag>> {
    check::judge_schema(schema, check::Judged::ByMigration)
}

/// Refuse an operator that reads declarations failing with `ds`, by the first failure.
pub(super) fn unbuilt<T>(ds: &[FileDiag]) -> Res<T> {
    refuse_first(ds, str::to_string)
}

/// Call `f` on every type expression of a declaration and of the expressions it holds: lambda
/// parameters and type calls.
pub(super) fn each_written_type<'a>(d: &'a ast::Decl, f: &mut dyn FnMut(&'a ast::Type)) {
    each_type(d, f);
    for e in crate::evolve::text::decl_exprs(d) {
        crate::visit::each_expr(e, &mut |x| match &x.kind {
            ast::ExprKind::TypeCall { ty, .. } => walk_type(ty, f),
            ast::ExprKind::Lambda(ast::LambdaParams::List(ps), _) => {
                ps.iter().for_each(|p| walk_type(&p.ty, f));
            }
            _ => {}
        });
    }
}
