use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use super::*;
use crate::schema::File;

/// The most schemas one memo holds.
pub(super) const BOUND: usize = 32;

/// The inputs of a build of declarations before their ids are relabelled: the declarations,
/// declaration `i` file `i`, every user module, and the relation variables a later operator of
/// the migration being applied adds.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct BuildInputs {
    decls: Vec<SourceDecl>,
    modules: BTreeSet<String>,
    ahead: Vec<schema::Ahead>,
}

/// A build of [`BuildInputs`]: the schema, its ids those of declaration order, and the files it
/// was built from, file `i` holding declaration `i`, then a file of each module that holds
/// nothing.
#[derive(Clone)]
pub(super) struct Prebuilt {
    schema: Arc<Schema>,
    files: Arc<Vec<File>>,
}

impl Prebuilt {
    /// Returns the build of `files` that gave `schema`, whatever ids and write states it holds.
    pub(super) fn of(schema: &Schema, files: Arc<Vec<File>>) -> Prebuilt {
        Prebuilt {
            schema: Arc::new(schema.unlabelled(&files)),
            files,
        }
    }

    /// Returns the schema and the files.
    pub(super) fn into_parts(self) -> (Schema, Arc<Vec<File>>) {
        (Arc::unwrap_or_clone(self.schema), self.files)
    }

    pub(super) fn schema(&self) -> &Arc<Schema> {
        &self.schema
    }
}

impl BuildInputs {
    pub(super) fn new(
        decls: Vec<SourceDecl>,
        modules: BTreeSet<String>,
        ahead: Vec<schema::Ahead>,
    ) -> BuildInputs {
        BuildInputs {
            decls,
            modules,
            ahead,
        }
    }

    /// Returns the text of each declaration's file, module header included.
    pub(super) fn texts(&self) -> Vec<String> {
        self.decls.iter().map(SourceDecl::file_text).collect()
    }

    /// Returns the files of the declarations and of each module that holds nothing, parsed
    /// through `parsed`.
    pub(super) fn files(&self, parsed: &ParsedMemo) -> Result<Vec<File>, Vec<FileDiag>> {
        let mut files = parsed.files(&self.decls, self.decls.len())?;
        for m in &self.modules {
            if !files.iter().any(|(_, f)| f.module.text == *m) {
                let empty = parse_schema(&header(m), Options::default())
                    .ok()
                    .expect("a module header parses");
                files.push((FileId::EMPTY_MODULE, Arc::new(empty)));
            }
        }
        Ok(files)
    }

    /// Build the declarations, their ids those of declaration order, parsing them through
    /// `parsed`.
    pub(super) fn build(&self, parsed: &ParsedMemo) -> Result<Prebuilt, Vec<FileDiag>> {
        let files = self.files(parsed)?;
        let schema = schema::build_shared(&files, &self.ahead)?;
        Ok(Prebuilt {
            schema: Arc::new(schema),
            files: Arc::new(files),
        })
    }
}

/// The entries a memo and its clones share, none of which its `Debug` prints.
#[derive(Default)]
struct Shared<T>(Arc<Mutex<T>>);

impl<T> Shared<T> {
    fn entries(&self) -> MutexGuard<'_, T> {
        self.0.lock().expect(
            "no panic while the memo's lock is held: it only compares, looks up and moves entries",
        )
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Shared<T> {
        Shared(self.0.clone())
    }
}

impl<T> std::fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shared")
    }
}

struct Built {
    inputs: BuildInputs,
    built: Prebuilt,
}

/// A bounded memo of builds by their inputs, most recently used first.
///
/// A source and its clones share one, and so do the models lifted from it and their clones.
#[derive(Clone, Debug, Default)]
pub(super) struct BuiltMemo(Shared<VecDeque<Built>>);

impl BuiltMemo {
    pub(super) fn get(&self, inputs: &BuildInputs) -> Option<Prebuilt> {
        let mut entries = self.0.entries();
        let at = entries.iter().position(|b| b.inputs == *inputs)?;
        let hit = entries.remove(at)?;
        let built = hit.built.clone();
        entries.push_front(hit);
        Some(built)
    }

    pub(super) fn put(&self, inputs: BuildInputs, built: Prebuilt) {
        let mut entries = self.0.entries();
        entries.push_front(Built { inputs, built });
        entries.truncate(BOUND);
    }

    /// Returns the build of `inputs`, from the memo or built through `parsed` and kept.
    pub(super) fn built(
        &self,
        inputs: BuildInputs,
        parsed: &ParsedMemo,
    ) -> Result<Prebuilt, Vec<FileDiag>> {
        if let Some(hit) = self.get(&inputs) {
            #[cfg(any(test, feature = "testing"))]
            if crate::sampled::BUILDS.due() {
                same_as_uncached(&inputs, &hit);
            }
            return Ok(hit);
        }
        let built = inputs.build(parsed)?;
        self.put(inputs, built.clone());
        Ok(built)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.entries().len()
    }
}

/// Panic unless `hit` is what a build of `inputs` gives with no memo.
#[cfg(any(test, feature = "testing"))]
fn same_as_uncached(inputs: &BuildInputs, hit: &Prebuilt) {
    let uncached = inputs
        .build(&ParsedMemo::default())
        .expect("a build the memo holds builds");
    assert_eq!(
        (&uncached.schema, &uncached.files[..]),
        (&hit.schema, &hit.files[..]),
        "a memoised build equals an uncached one of its inputs {:?}",
        inputs.decls
    );
}

/// A memo of the module files a source and its clones parsed, by their text, emptied when it holds
/// too many.
#[derive(Clone, Debug, Default)]
pub(super) struct ParsedMemo(Shared<HashMap<String, Arc<ast::SchemaFile>>>);

/// The most files one parse memo holds, or four for each declaration of the source it serves: a
/// migration adding one writes it as its text does and as the model prints it.
const PARSED_BOUND: usize = 256;

impl ParsedMemo {
    /// Returns the parse of module file `text`, one of a source of `of` declarations, as
    /// `parse_schema` with elisions gives it.
    fn parsed(&self, text: &str, of: usize) -> Result<Arc<ast::SchemaFile>, Vec<Diag>> {
        if let Some(f) = self.0.entries().get(text) {
            return Ok(f.clone());
        }
        let f = Arc::new(parse_schema(text, Options { elisions: true }).ok()?);
        let mut entries = self.0.entries();
        if entries.len() >= PARSED_BOUND.max(4 * of) {
            entries.clear();
        }
        entries.insert(text.to_owned(), f.clone());
        Ok(f)
    }

    /// Returns the file of each declaration as `parse_schema` with elisions gives it, file `i` holding
    /// declaration `i`, for a source of `of`.
    pub(super) fn files(
        &self,
        decls: &[SourceDecl],
        of: usize,
    ) -> Result<Vec<File>, Vec<FileDiag>> {
        let mut out = Vec::with_capacity(decls.len());
        let mut errs = Vec::new();
        for (i, d) in decls.iter().enumerate() {
            match self.parsed(&d.file_text(), of) {
                Ok(f) => out.push((FileId::at(i), f)),
                Err(ds) => errs.extend(ds.into_iter().map(|diag| FileDiag {
                    file: FileId::at(i),
                    diag,
                })),
            }
        }
        if errs.is_empty() { Ok(out) } else { Err(errs) }
    }
}
