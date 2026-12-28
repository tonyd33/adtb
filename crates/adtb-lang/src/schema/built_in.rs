use std::sync::{Arc, LazyLock, OnceLock};

use super::build::built_in_defs;
use super::{ENGINE_SRC, File, PRELUDE_SRC, SchemaDefs};
use crate::ast;
use crate::parse::{self, Options};
use crate::span::{FileDiag, FileId};

/// The prelude and the engine's own module files, parsed once.
pub(super) static BUILT_IN: LazyLock<BuiltIn> =
    LazyLock::new(|| BuiltIn::new(PRELUDE_SRC, ENGINE_SRC));

/// The prelude and the engine's module files, parsed, with what they declare once a build over
/// them computed it.
pub(super) struct BuiltIn {
    files: Vec<File>,
    defs: OnceLock<Result<Arc<SchemaDefs>, Vec<FileDiag>>>,
}

impl BuiltIn {
    /// Returns the prelude `prelude` and the module files of the engine's declarations `engine`,
    /// parsed.
    pub(super) fn new(prelude: &str, engine: &str) -> BuiltIn {
        let prelude = parse::parse_schema(prelude, Options::default())
            .ok()
            .expect("the prelude parses");
        let mut files = vec![(FileId::PRELUDE, Arc::new(prelude))];
        files.extend(
            engine_files(engine)
                .into_iter()
                .map(|f| (FileId::ENGINE, Arc::new(f))),
        );
        BuiltIn {
            files,
            defs: OnceLock::new(),
        }
    }

    /// Returns what the files declare, which every schema built over them holds first.
    pub(super) fn defs(&self) -> Result<Arc<SchemaDefs>, Vec<FileDiag>> {
        self.defs.get_or_init(|| built_in_defs(&self.files)).clone()
    }
}

/// Returns the module files of the engine's declarations `engine`.
fn engine_files(engine: &str) -> Vec<ast::SchemaFile> {
    let items = parse::parse_example(engine, Options::default())
        .ok()
        .expect("the engine's declarations parse");
    let mut files: Vec<ast::SchemaFile> = Vec::new();
    for item in items {
        match item {
            ast::ExampleItem::Module(m) => files.push(ast::SchemaFile {
                module: m,
                decls: Vec::new(),
            }),
            ast::ExampleItem::Decl(d) => files
                .last_mut()
                .expect("the engine's declarations start with a module")
                .decls
                .push(d),
            _ => panic!("the engine's declarations hold only modules and declarations"),
        }
    }
    files
}
