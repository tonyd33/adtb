use crate::kernel::{Kind, Terms, Tm};
use crate::limit::{self, Limit, Pass};

use super::{Cause, Error, Root};

/// The most loops a normal form nests: a generator, an aggregate, a grouping, a top or a fixpoint.
const MAX_LOOPS: u32 = 64;

/// The most nested normalising steps of a root, within any thread's default stack.
const MAX_RECURSION: u32 = 128;

/// The most terms on a path down a normal form, within any thread's default stack.
const MAX_HEIGHT: u32 = 128;

/// The most terms on a path down a term the engine plans and runs, within a worker's stack.
#[cfg_attr(
    not(feature = "testing"),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops re-exporting it"
    )
)]
pub static MAX_RUN_HEIGHT: Limit = Limit::new(64);

/// Charge each of `roots` written out with no term shared, failing on the first past the spend
/// left or past the height the engine plans and runs.
pub(super) fn within_run_bound(
    terms: &Terms,
    roots: impl IntoIterator<Item = (Root, Tm)>,
) -> Result<(), Error> {
    let shapes = RunBound::of(terms);
    for (root, t) in roots {
        let (size, height) = shapes.0[t.0 as usize];
        let cause = if height as usize > MAX_RUN_HEIGHT.get() {
            Cause::TooLarge(None)
        } else {
            match limit::charge(Pass::Normalise, size) {
                Ok(()) => continue,
                Err(spent) => Cause::TooLarge(Some(spent)),
            }
        };
        return Err(Error { root, cause });
    }
    Ok(())
}

/// The written out size and the height of each term of an arena.
struct RunBound(Vec<(usize, u32)>);

impl RunBound {
    fn of(terms: &Terms) -> RunBound {
        let mut shapes: Vec<(usize, u32)> = Vec::with_capacity(terms.len());
        for at in 0..terms.len() {
            let kind = terms.kind(Tm(at as u32));
            let size = kind
                .children()
                .iter()
                .fold(1usize, |n, c| n.saturating_add(shapes[c.0 as usize].0));
            shapes.push((size, stack_height(kind, |c| shapes[c.0 as usize].1)));
        }
        RunBound(shapes)
    }
}

/// Returns the height of a term given each child's `height`. A block's body stands at the block's
/// height, so every walk of a block must take its statements in a loop.
fn stack_height(kind: &Kind, height: impl Fn(Tm) -> u32) -> u32 {
    match kind {
        Kind::Block(write, body) => (height(*write) + 1).max(height(*body)),
        _ => kind
            .children()
            .iter()
            .map(|c| height(*c) + 1)
            .max()
            .unwrap_or(0),
    }
}

/// What normalising one root has spent.
#[derive(Default)]
pub(super) struct Budget {
    /// The loops nested in each output term and its height, up to the terms measured so far.
    shapes: Vec<(u32, u32)>,
    pub(super) depth: u32,
}

impl Budget {
    /// Charge a step and each term added to `out` since the last, refusing a root past any limit.
    pub(super) fn spend(&mut self, out: &Terms) -> Result<(), Cause> {
        limit::charge(
            Pass::Normalise,
            1 + out.len().saturating_sub(self.shapes.len()),
        )
        .map_err(|s| Cause::TooLarge(Some(s)))?;
        for at in self.shapes.len()..out.len() {
            let at = Tm(at as u32);
            let inner = out
                .children(at)
                .iter()
                .map(|c| self.shapes[c.0 as usize].0)
                .max()
                .unwrap_or(0);
            let height = stack_height(out.kind(at), |c| self.shapes[c.0 as usize].1);
            let own = matches!(
                out.kind(at),
                Kind::For(..)
                    | Kind::Agg { .. }
                    | Kind::Group { .. }
                    | Kind::Top { .. }
                    | Kind::Fix(..)
            );
            let nested = inner + u32::from(own);
            if nested > MAX_LOOPS || height > MAX_HEIGHT {
                return Err(Cause::TooLarge(None));
            }
            self.shapes.push((nested, height));
        }
        if self.depth > MAX_RECURSION {
            return Err(Cause::TooLarge(None));
        }
        Ok(())
    }
}
