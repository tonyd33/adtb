use std::sync::{Arc, OnceLock};

use super::{Replaying, ResolvedOp, Source};
use crate::ast::Operator;
use crate::canon::Names;

/// A migration of the log, with the schema before it.
#[derive(Clone)]
pub struct Logged {
    number: u64,
    module: String,
    text: String,
    operators: Vec<Operator>,
    before: Arc<Source>,
    /// The migration applied again to `before`: its operators resolved and the names of its
    /// text, or why it does not apply. Filled from this migration's own fields only, or by its
    /// one application, and shared by every clone. Assumes no `limit::Limit` a `testing` build
    /// holds changes while it lives.
    resolution: Arc<OnceLock<Replaying<Resolution>>>,
}

impl std::fmt::Debug for Logged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logged")
            .field("number", &self.number)
            .field("module", &self.module)
            .field("text", &self.text)
            .field("operators", &self.operators)
            .field("before", &self.before)
            .finish()
    }
}

/// The operators of a migration of the log resolved, and the names of its text.
pub(super) type Resolution = (Vec<ResolvedOp>, Names);

impl Logged {
    pub(super) fn new(
        number: u64,
        module: String,
        text: String,
        operators: Vec<Operator>,
        before: Arc<Source>,
    ) -> Logged {
        Logged {
            number,
            module,
            text,
            operators,
            before,
            resolution: Arc::default(),
        }
    }

    /// Returns this migration, holding `operators` and `names` as what applying it again gives.
    ///
    /// Precondition: applying it once gave them.
    pub(super) fn resolved_as(self, operators: Vec<ResolvedOp>, names: Names) -> Logged {
        Logged {
            resolution: Arc::new(OnceLock::from(Ok((operators, names)))),
            ..self
        }
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    pub fn module(&self) -> &str {
        &self.module
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn operators(&self) -> &[Operator] {
        &self.operators
    }

    /// Returns the source the migration applied to.
    pub fn before(&self) -> &Source {
        &self.before
    }

    /// Returns the migration applied again to the source before it as `resolve` gives it,
    /// calling `resolve` once for this migration and every clone of it, under no spend: the text
    /// this thread compiles is charged the same whether the result is held or not.
    pub(super) fn resolved_once(
        &self,
        resolve: impl Fn() -> Replaying<Resolution>,
    ) -> Replaying<Resolution> {
        let resolve = || crate::limit::uncharged(&resolve);
        let Some(held) = self.resolution.get() else {
            return self.resolution.get_or_init(resolve).clone();
        };
        #[cfg(any(test, feature = "testing"))]
        if crate::sampled::REPLAYS.due() {
            assert_eq!(
                resolve(),
                *held,
                "a held replay of migration {} equals the migration applied again",
                self.number
            );
        }
        held.clone()
    }
}
