//! The volatile relations a layer above the write path fills, read at each read of them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ids::CatRelId;
use adtb_lang::schema::Schema;

use crate::exec::Val;
use crate::runtime::Runtime;

use super::{Database, Error};

/// A source of the rows of volatile relations whose facts it holds.
pub(crate) trait Activity: Send + Sync {
    /// Returns the rows of the engine relation of catalog id `rel` of `schema`, `None` when the
    /// source holds no facts of it. `open` returns the interactive transaction each session has
    /// open, by session.
    fn rows(
        &self,
        schema: &Schema,
        rel: CatRelId,
        open: &dyn Fn() -> BTreeMap<u64, i64>,
    ) -> Option<Result<BTreeSet<Val>, Error>>;
}

impl<R: Runtime> Database<R> {
    /// Read the rows of the relations `activity` holds facts of from it from now on.
    ///
    /// Panic if a source is watched already.
    pub(crate) fn watch_activity(&self, activity: Arc<dyn Activity>) {
        if self.activity.set(activity).is_err() {
            panic!("a database watches one source of activity");
        }
    }

    /// Returns the rows of `rel` the watched source holds, `None` when it holds no facts of it.
    pub(super) fn activity_rows(&self, rel: CatRelId) -> Option<Result<BTreeSet<Val>, Error>> {
        let activity = self.activity.get()?;
        activity.rows(&self.schema, rel, &|| self.open_transactions())
    }
}
