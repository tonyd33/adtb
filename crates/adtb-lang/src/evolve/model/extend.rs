//! Build the declarations of a model from the last build, resolving again only what changed.

use std::sync::{Arc, Mutex};

use super::run::Built;
use super::shared::Shared;
use super::*;
use crate::evolve::SourceDecl;
use crate::evolve::memo::Prebuilt;
use crate::ids::Slot;
use crate::schema::{Ahead, File, objects};
use crate::span::FileId;

/// The last build of a model's declarations each object of which had its id before it or took it
/// by it, shared by the model and its clones until one of them builds again.
#[derive(Debug, Default)]
pub(super) struct LastBuild(Mutex<Option<Arc<Last>>>);

#[derive(Debug)]
struct Last {
    /// The model, with no last build of its own.
    of: Model,
    ahead: Vec<Ahead>,
    built: Built,
}

impl Clone for LastBuild {
    fn clone(&self) -> LastBuild {
        LastBuild(Mutex::new(self.get()))
    }
}

impl LastBuild {
    fn get(&self) -> Option<Arc<Last>> {
        self.0
            .lock()
            .expect("no holder of the last build panics")
            .clone()
    }

    /// Hold `built`, the build of `of`'s declarations.
    pub(super) fn hold(&self, of: &Model, ahead: &[Ahead], built: &Built) {
        let last = Last {
            of: Model {
                last: LastBuild::default(),
                ..of.clone()
            },
            ahead: ahead.to_vec(),
            built: built.clone(),
        };
        *self.0.lock().expect("no holder of the last build panics") = Some(Arc::new(last));
    }

    /// Returns the last build when it is one of `model`'s declarations as they are and of the
    /// relation variables `ahead`.
    pub(super) fn of(&self, model: &Model, ahead: &[Ahead]) -> Option<Prebuilt> {
        let last = self.get().filter(|last| last.ahead == ahead)?;
        let same = model.since(&last)?.is_empty() && model.decls.len() == last.of.decls.len();
        same.then(|| Prebuilt::of(&last.built.schema, last.built.files.clone()))
    }
}

/// What a model's declarations are, compared with a build of them earlier.
struct Since {
    /// The files whose declarations the build holds and that resolve to other objects now.
    again: BTreeMap<FileId, SourceDecl>,
    /// The first declaration the build does not hold.
    first: usize,
}

impl Since {
    fn is_empty(&self) -> bool {
        self.again.is_empty()
    }
}

impl Model {
    /// Returns the positions of the declarations that `before` does not hold as they are, `None`
    /// when `before` holds an object that is gone.
    pub(super) fn touched(&self, before: &Model) -> Option<BTreeSet<usize>> {
        fn ids<T: Clone>(
            now: &Shared<T>,
            was: &Shared<T>,
            items: &mut BTreeSet<Item>,
            item: impl Fn(u64) -> Item,
        ) -> Option<()> {
            for id in now.changed(was) {
                now.get(&id)?;
                items.insert(item(id));
            }
            Some(())
        }
        let mut items = BTreeSet::new();
        ids(&self.types, &before.types, &mut items, Item::Type)?;
        ids(&self.ctors, &before.ctors, &mut items, |c| {
            Item::Type(self.ctors[&c].ty)
        })?;
        for f in self.fields.changed(&before.fields) {
            items.insert(Item::Type(self.field_type(f)?));
        }
        ids(
            &self.relations,
            &before.relations,
            &mut items,
            Item::Relation,
        )?;
        ids(&self.sets, &before.sets, &mut items, Item::Set)?;
        ids(&self.stores, &before.stores, &mut items, Item::Store)?;
        ids(&self.functions, &before.functions, &mut items, Item::Fn)?;
        ids(&self.denials, &before.denials, &mut items, Item::Constraint)?;
        let held = |d: &Decl| match d.item {
            Item::Aggregate(f) => items.contains(&Item::Fn(f)),
            Item::Check(c) => items.contains(&Item::Constraint(c)),
            item => items.contains(&item),
        };
        let at = self.decls.iter().enumerate();
        Some(at.filter(|(_, d)| held(d)).map(|(i, _)| i).collect())
    }

    /// Returns what the declarations are since `last` built, `None` when they are not those it
    /// built, some changed as [`Schema::extended`] allows, and others after them.
    fn since(&self, last: &Last) -> Option<Since> {
        let (was, first) = (&last.of, last.of.decls.len());
        let same = self.modules == was.modules
            && self.held.is_empty()
            && was.held.is_empty()
            && self.restating.is_empty()
            && self.decls.len() >= first
            && self.decls.iter().zip(&was.decls).all(|(a, b)| a == b);
        same.then_some(())?;
        let mut again = BTreeMap::new();
        for i in self.touched(was)?.into_iter().filter(|&i| i < first) {
            let text = self.text(i)?;
            let written = last.built.text(FileId::at(i));
            let written = written.split_once('\n').map(|(_, d)| d);
            let alike = match self.decls[i].item {
                Item::Relation(r) => {
                    let was = was.relations.get(&r);
                    was.is_none_or(|was| self.relations[&r].same_ids(was))
                        && written == Some(&text.text)
                }
                Item::Store(v) => {
                    let was = was.stores.get(&v);
                    was.is_none_or(|was| self.stores[&v].ids == was.ids)
                        && written == Some(&text.text)
                }
                _ => written == Some(&text.text),
            };
            if alike {
                continue;
            }
            let Item::Relation(r) = self.decls[i].item else {
                return None;
            };
            self.relations[&r]
                .reads_alike(was.relations.get(&r)?)
                .then_some(())?;
            again.insert(FileId::at(i), text);
        }
        Some(Since { again, first })
    }

    fn text(&self, i: usize) -> Option<SourceDecl> {
        let text = self.printed_at(i).ok()?;
        Some(text)
    }

    /// Build as [`Model::built`] does from the last build. Returns `None` when there is none, when
    /// it is of other declarations than [`Model::since`] takes, or when what changed does not
    /// build.
    pub(super) fn extended(
        &self,
        more: &[SourceDecl],
        ahead: &[Ahead],
    ) -> Option<(Built, BTreeMap<Space, u64>)> {
        let last = self.last.get()?;
        let Since { mut again, first } = self.since(&last)?;
        let mut added = Vec::new();
        for i in first..self.decls.len() {
            added.push(self.text(i)?);
        }
        added.extend_from_slice(more);
        let parsed = |d: &SourceDecl| {
            let mut fs = self.parsed.files(std::slice::from_ref(d)).ok()?;
            fs.pop().map(|(_, f)| f)
        };
        let mut new: Vec<File> = Vec::new();
        for (k, d) in added.iter().enumerate() {
            new.push((FileId::at(first + k), parsed(d)?));
        }
        let ends = ahead.is_empty() && last.ahead.iter().all(Ahead::is_added);
        let mut moved = match ends {
            true => BTreeSet::new(),
            false => last.of.awaiting(&last.ahead, ahead, &new)?,
        };
        if ends || (new.iter()).any(|(_, f)| matches!(f.decls[..], [ast::Decl::Set(_)])) {
            moved.extend(last.built.schema.selecting_late());
        }
        for file in moved.into_iter().filter(|f| (f.get() as usize) < first) {
            again.insert(file, self.text(file.get() as usize)?);
        }
        let states = self.schema_states();
        if again.is_empty() && added.is_empty() && last.ahead.len() == ahead.len() {
            let mut built = last.built.clone();
            built.schema = built.schema.with_states(&states);
            built.given = Some(BTreeSet::new());
            return Some((built, self.next.clone()));
        }
        let was = &last.built;
        let modules = &was.files[..first];
        let holds = |d: &SourceDecl| modules.iter().any(|(_, f)| f.module.text == d.module);
        added.iter().all(holds).then_some(())?;
        let mut files = (*was.files).clone();
        let mut texts = (*was.texts).clone();
        let mut changed = Vec::new();
        for (&file, d) in &again {
            let at = file.get() as usize;
            files[at].1 = parsed(d)?;
            texts[at] = d.file_text().into();
            changed.push(files[at].clone());
        }
        texts.extend(added.iter().map(|d| Arc::from(d.file_text())));
        files.splice(first..first, new.iter().cloned());
        let schema = was.schema.extended(&changed, &new, ahead)?;
        let mut given: BTreeSet<FileId> = again.keys().copied().collect();
        let gone = objects(&was.schema, &was.files, None, &|f| given.contains(&f));
        given.extend(new.iter().map(|(f, _)| *f));
        let mut built = Built {
            schema,
            files: Arc::new(files),
            texts: Arc::new(texts),
            given: Some(given.clone()),
        };
        let mut next = self.next.clone();
        let within = |f: FileId| given.contains(&f);
        let assigned = self.assigned(&built, &within, &self.rules, &mut next);
        let mut placed: Vec<(Slot, Option<u64>)> =
            gone.iter().map(|o| (o.slot().clone(), None)).collect();
        placed.extend(assigned);
        let ids = built.schema.ids().placed(&placed);
        built.schema = built.schema.labelled(ids, &states);
        Some((built, next))
    }

    /// Returns the files of the declarations of this model, one built, whose types name a relation variable that `was` lists
    /// as one a later operator adds and `now` as one `new` adds, `None` when the two differ
    /// otherwise.
    fn awaiting(&self, was: &[Ahead], now: &[Ahead], new: &[File]) -> Option<BTreeSet<FileId>> {
        if was.is_empty() && now.iter().all(Ahead::is_pending) {
            return Some(BTreeSet::new());
        }
        (was.len() == now.len()).then_some(())?;
        let mut items = BTreeSet::new();
        for (was, now) in was.iter().zip(now).filter(|(was, now)| was != now) {
            if !was.lands_as(now)? {
                continue;
            }
            let adds =
                |d: &ast::Decl| matches!(d, ast::Decl::Relation(r) if now.names(&r.name.name));
            (new.iter().flat_map(|(_, f)| &f.decls))
                .any(adds)
                .then_some(())?;
            let waits = |t: &Term| t.waits_for(now.by());
            let types = self.types.iter().filter(|(_, t)| t.any(&waits));
            items.extend(types.map(|(&t, _)| Item::Type(t)));
            let fields = self.fields.iter().filter(|(_, f)| f.any(&waits));
            for (&f, _) in fields {
                items.insert(Item::Type(self.field_type(f)?));
            }
            let relations = self.relations.iter().filter(|(_, r)| r.any(&waits));
            items.extend(relations.map(|(&r, _)| Item::Relation(r)));
            let functions = self.functions.iter().filter(|(_, b)| b.any(&waits));
            items.extend(functions.flat_map(|(&f, _)| [Item::Fn(f), Item::Aggregate(f)]));
        }
        let at = self.decls.iter().enumerate();
        Some(
            (at.filter(|(_, d)| items.contains(&d.item)))
                .map(|(i, _)| FileId::at(i))
                .collect(),
        )
    }

    /// Panic unless `built` and `next` are what a build of every declaration gives.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn same_as_whole(
        &self,
        more: &[SourceDecl],
        ahead: &[Ahead],
        built: &Built,
        next: &BTreeMap<Space, u64>,
    ) {
        let (whole, whole_next) = crate::limit::uncharged(|| self.whole(more, ahead))
            .expect("declarations that build from the last build build");
        let same = (&whole.schema, &whole.files, &whole.texts, &whole_next)
            == (&built.schema, &built.files, &built.texts, next);
        if same {
            return;
        }
        let shown = |b: &Built, next| format!("{:#?}\n{next:?}", (&b.schema, &b.texts, &b.files));
        let (whole, built) = (shown(&whole, &whole_next), shown(built, next));
        let lines = whole.lines().zip(built.lines()).enumerate();
        let differs = lines.filter(|(_, (a, b))| a != b).take(8);
        let differs: Vec<_> = differs.collect();
        panic!(
            "the build extending the last one, right, differs from one of every declaration with {ahead:?} added later: {differs:#?}"
        );
    }
}
