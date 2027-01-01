//! Build the declarations of a model from the last build, resolving again only what changed.

use std::sync::{Arc, Mutex};

use super::run::Built;
use super::*;
use crate::evolve::SourceDecl;
use crate::schema::{Ahead, File, objects};
use crate::span::FileId;
use crate::types::{KeyCtors, RelRef, Ty};

/// The last build of a model's declarations each object of which had its id before it or took it
/// by it, shared by the model and its clones until one of them builds again.
#[derive(Debug, Default)]
pub(super) struct LastBuild(Mutex<Option<Arc<Last>>>);

#[derive(Debug)]
pub(super) struct Last {
    /// What the build is of, with no last build of its own.
    of: Declared,
    modules: BTreeSet<String>,
    ahead: Vec<Ahead>,
    pub(super) built: Built,
}

impl Clone for LastBuild {
    fn clone(&self) -> LastBuild {
        LastBuild(Mutex::new(self.get()))
    }
}

impl LastBuild {
    pub(super) fn get(&self) -> Option<Arc<Last>> {
        self.0
            .lock()
            .expect("no holder of the last build panics")
            .clone()
    }

    /// Hold `built`, the build of `of`'s declarations, or none when one of them is held as text.
    pub(super) fn hold(&self, of: &Model, ahead: &[Ahead], built: &Built) {
        let last = of.held.is_empty().then(|| Last {
            of: Declared {
                last: LastBuild::default(),
                ..of.declared()
            },
            modules: of.modules.clone(),
            ahead: ahead.to_vec(),
            built: built.clone(),
        });
        *self.0.lock().expect("no holder of the last build panics") = last.map(Arc::new);
    }
}

/// The declarations of a model, their objects and their last build: all a source holds of its model,
/// the rest being the source's own.
#[derive(Clone, Debug)]
pub(in crate::evolve) struct Declared {
    decls: Vec<Arc<Decl>>,
    types: Shared<TypeM>,
    ctors: Shared<CtorM>,
    fields: Shared<FieldM>,
    relations: Shared<RelM>,
    sets: Shared<SetM>,
    functions: Shared<Body>,
    denials: Shared<Body>,
    stores: Shared<StoreM>,
    rules: Arc<BTreeMap<ObjectKey, u64>>,
    last: LastBuild,
}

impl Declared {
    /// Returns the model of these declarations, the rest of it `outside`'s.
    pub(super) fn model(self, outside: Model) -> Model {
        let Declared {
            decls,
            types,
            ctors,
            fields,
            relations,
            sets,
            functions,
            denials,
            stores,
            rules,
            last,
        } = self;
        Model {
            decls,
            types,
            ctors,
            fields,
            relations,
            sets,
            functions,
            denials,
            stores,
            rules,
            last,
            ..outside
        }
    }
}

impl Model {
    /// Returns the declarations with their last build.
    pub(super) fn declared(&self) -> Declared {
        let m = self.clone();
        Declared {
            decls: m.decls,
            types: m.types,
            ctors: m.ctors,
            fields: m.fields,
            relations: m.relations,
            sets: m.sets,
            functions: m.functions,
            denials: m.denials,
            stores: m.stores,
            rules: m.rules,
            last: m.last,
        }
    }

    /// Returns the positions of the declarations that `before` does not hold as they are, `None`
    /// when `before` holds an object that is gone.
    pub(super) fn touched(&self, before: &Model) -> Option<BTreeSet<usize>> {
        type Changed = (Vec<u64>, fn(u64) -> Item);
        let of: [Changed; 6] = [
            (self.types.changed(&before.types)?, Item::Type),
            (self.relations.changed(&before.relations)?, Item::Relation),
            (self.sets.changed(&before.sets)?, Item::Set),
            (self.stores.changed(&before.stores)?, Item::Store),
            (self.functions.changed(&before.functions)?, Item::Fn),
            (self.denials.changed(&before.denials)?, Item::Constraint),
        ];
        let mut items = BTreeSet::new();
        for (ids, item) in of {
            items.extend(ids.into_iter().map(item));
        }
        let ctors = self.ctors.changed(&before.ctors)?.into_iter();
        items.extend(ctors.map(|c| Item::Type(self.ctors[&c].ty)));
        let fields = self.fields.changed(&before.fields)?.into_iter();
        items.extend(fields.filter_map(|f| self.field_type(f)).map(Item::Type));
        let held = |d: &Decl| match d.item {
            Item::Aggregate(f) => items.contains(&Item::Fn(f)),
            Item::Check(c) => items.contains(&Item::Constraint(c)),
            item => items.contains(&item),
        };
        let at = self.decls.iter().enumerate();
        Some(at.filter(|(_, d)| held(d)).map(|(i, _)| i).collect())
    }

    /// Returns, by its file, each declaration `last` built that is not as it was, `None` when one
    /// is gone, or changed otherwise than [`crate::schema::Schema::extended`] allows.
    fn since(&self, last: &Last) -> Option<BTreeMap<FileId, SourceDecl>> {
        let was = &last.of.clone().model(Model::default());
        let same = self.modules == last.modules
            && self.held.is_empty()
            && self.restating.is_empty()
            && self.decls.len() >= was.decls.len()
            && self.decls.iter().zip(&was.decls).all(|(a, b)| a == b);
        same.then_some(())?;
        let mut again = BTreeMap::new();
        for i in self.touched(was)?.range(..was.decls.len()) {
            let (file, d) = (FileId::at(*i), self.printed_at(*i).ok()?);
            if matches!(self.decls[*i].item, Item::Relation(_)) {
                again.insert(file, d);
            } else if last.built.text(file) != d.file_text() {
                return None;
            }
        }
        Some(again)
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
        let (was, first) = (&last.built, last.of.decls.len());
        // Defining the function of a stored view again gives the view's objects to its new place.
        let moved = |s: &StoreM| {
            let ids = was.schema.ids();
            let held = |f| ids.holder(Space::Function, f).is_some();
            !s.function().is_some_and(held)
        };
        let stores = last.of.stores.keys().filter_map(|v| self.stores.get(v));
        if stores.into_iter().any(moved) {
            return None;
        }
        let mut again = self.since(&last)?;
        let mut added = Vec::new();
        for i in first..self.decls.len() {
            added.push(self.printed_at(i).ok()?);
        }
        added.extend_from_slice(more);
        let mut landed = landed(&last.ahead, ahead)?;
        let parsed = self
            .parsed
            .files(&added, self.decls.len())
            .ok()?
            .into_iter()
            .enumerate();
        let new: Vec<File> = parsed
            .map(|(k, (_, f))| (FileId::at(first + k), f))
            .collect();
        // A name a declaration takes is no longer the expected relation variable's.
        let named = |a: &&Ahead| {
            let mut new = new.iter().flat_map(|(_, f)| &f.decls);
            new.any(|d| a.names(&crate::evolve::key_of(d).1))
        };
        landed.extend(last.ahead.iter().filter(named).map(Ahead::by));
        let sets = (new.iter()).any(|(_, f)| matches!(f.decls[..], [ast::Decl::Set(_)]));
        let selects = sets || ahead.is_empty() && !last.ahead.is_empty();
        let moves = selects || !landed.is_empty();
        let moved = moves.then(|| {
            was.schema.naming(&|t| match t {
                Ty::Key {
                    rel: RelRef::Ahead(by),
                    ..
                } => landed.contains(by),
                Ty::Key { ctors, .. } => selects && matches!(ctors, KeyCtors::Late(_)),
                _ => false,
            })
        });
        for file in moved.into_iter().flatten() {
            again.insert(file, self.printed_at(file.get() as usize).ok()?);
        }
        let states = self.schema_states();
        if again.is_empty()
            && added.is_empty()
            && landed.is_empty()
            && last.ahead.len() == ahead.len()
        {
            let mut built = was.clone();
            let ids = was.schema.ids().clone();
            built.schema = built.schema.labelled(ids, &states);
            built.given = Some(BTreeSet::new());
            return Some((built, self.next.clone()));
        }
        let modules = &was.files[..first];
        let holds = |d: &SourceDecl| modules.iter().any(|(_, f)| f.module.text == d.module);
        added.iter().all(holds).then_some(())?;
        let (mut files, mut texts) = ((*was.files).clone(), (*was.texts).clone());
        let mut given: BTreeSet<FileId> = again.keys().copied().collect();
        let gone = objects(&was.schema, &was.files, None, &|f| given.contains(&f));
        for (file, f) in self
            .parsed
            .files(
                &again.values().cloned().collect::<Vec<_>>(),
                self.decls.len(),
            )
            .ok()?
        {
            let (&at, d) = again.iter().nth(file.get() as usize)?;
            let held = &mut files[at.get() as usize].1;
            if !reads_alike(held, &f) {
                return None;
            }
            (*held, texts[at.get() as usize]) = (f, d.file_text().into());
        }
        let changed: Vec<File> = (given.iter().map(|f| files[f.get() as usize].clone())).collect();
        texts.extend(added.iter().map(|d| Arc::from(d.file_text())));
        files.splice(first..first, new.iter().cloned());
        let schema = was.schema.extended(&changed, &new, ahead)?;
        given.extend(new.iter().map(|(f, _)| *f));
        let mut built = Built {
            schema,
            files: Arc::new(files),
            texts: Arc::new(texts),
            given: Some(given.clone()),
        };
        let mut next = self.next.clone();
        let within = |f: FileId| given.contains(&f);
        let mut placed: Vec<_> = gone.iter().map(|o| (o.slot().clone(), None)).collect();
        placed.extend(self.assigned(&built, &within, &self.rules, &mut next));
        let ids = built.schema.ids().placed(&placed);
        built.schema = built.schema.labelled(ids, &states);
        Some((built, next))
    }
}

/// Returns what adds each relation variable `was` lists as one a later operator adds and `now` as
/// one added, `None` when the two differ otherwise. Before a migration's first operator and after
/// its last, a schema expects none.
fn landed(was: &[Ahead], now: &[Ahead]) -> Option<BTreeSet<Adder>> {
    let mut landed = BTreeSet::new();
    if was.is_empty() && now.iter().all(|a| a.waits() || a.lands())
        || now.is_empty() && was.iter().all(Ahead::lands)
    {
        return Some(landed);
    }
    (was.len() == now.len()).then_some(())?;
    for (was, now) in was.iter().zip(now).filter(|(was, now)| was != now) {
        (was.is(now) && now.lands()).then_some(())?;
        landed.extend(was.waits().then(|| now.by()));
    }
    Some(landed)
}

/// Returns whether every declaration naming what `was` declares resolves alike when it declares
/// `now`: the same text, or a relation variable of the same name, element type and key, with each
/// computed field it had.
fn reads_alike(was: &ast::SchemaFile, now: &ast::SchemaFile) -> bool {
    let ([ast::Decl::Relation(was)], [ast::Decl::Relation(now)]) = (&was.decls[..], &now.decls[..])
    else {
        return true;
    };
    let key = |r: &ast::RelationDecl| {
        let key = (r.clauses.iter()).find(|c| matches!(c, ast::RelationClause::Key(..)));
        key.cloned()
    };
    let computed = |r: &ast::RelationDecl| -> BTreeSet<String> {
        let name = |c: &ast::RelationClause| match c {
            ast::RelationClause::Computed(n, ..) => Some(n.text.clone()),
            _ => None,
        };
        r.clauses.iter().filter_map(name).collect()
    };
    (&was.name, &was.ty, key(was)) == (&now.name, &now.ty, key(now))
        && computed(was).is_subset(&computed(now))
}
