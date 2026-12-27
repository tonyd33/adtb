use crate::kernel::{Form, Kind, Terms, Tm};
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
    let mut shapes = Written::default();
    shapes.extend(terms);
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

/// The written out size, each term and each node of its type one, and the height of each term of an arena, up to the terms measured so far.
#[derive(Debug, Default)]
pub struct Written(Vec<(usize, u32)>);

impl Written {
    /// Measure each term added to `terms` since the last measure.
    ///
    /// Preconditions: `terms` holds each term measured before at the index it had then.
    fn extend(&mut self, terms: &Terms) {
        for at in self.0.len()..terms.len() {
            let kind = terms.kind(Tm(at as u32));
            let size = kind
                .children()
                .iter()
                .fold(1 + terms.ty(Tm(at as u32)).nodes(), |n, c| {
                    n.saturating_add(self.0[c.0 as usize].0)
                });
            let height = stack_height(kind, |c| self.0[c.0 as usize].1);
            self.0.push((size, height));
        }
    }

    /// Charge `t` of `terms` written out with no term shared to the text this thread compiles in
    /// `pass`.
    ///
    /// Preconditions: as [`Written::extend`].
    pub fn charge(&mut self, pass: Pass, terms: &Terms, t: Tm) -> Result<(), limit::Spent> {
        self.extend(terms);
        limit::charge(pass, self.0[t.0 as usize].0)
    }
}

/// Returns the height of a term given each child's `height`. A block's body stands at the block's
/// height, so every walk of a block must take its statements in a loop.
fn stack_height(kind: &Kind, height: impl Fn(Tm) -> u32) -> u32 {
    match kind.form() {
        Form::Block(write, body) => (height(write) + 1).max(height(body)),
        Form::Empty
        | Form::One(_)
        | Form::Union(..)
        | Form::For(..)
        | Form::If(..)
        | Form::Case(..)
        | Form::Let(..)
        | Form::LetBang(..)
        | Form::Whole => kind
            .children()
            .iter()
            .map(|c| height(*c) + 1)
            .max()
            .unwrap_or(0),
    }
}

/// How many loops nest in an output term, and its height.
#[derive(Clone, Copy, Debug, Default)]
struct Shape {
    loops: u32,
    height: u32,
}

/// What normalising one root has spent.
#[derive(Default)]
pub(super) struct Budget {
    /// The loops nested in each output term and its height, up to the terms measured so far.
    shapes: Vec<Shape>,
    pub(super) depth: u32,
}

impl Budget {
    /// Charge a step and each term added to `out` since the last, refusing a root past any limit.
    pub(super) fn spend(&mut self, out: &Terms) -> Result<(), Cause> {
        let added = self.shapes.len()..out.len();
        let nodes = |at| 1 + out.ty(Tm(at as u32)).nodes();
        limit::charge(Pass::Normalise, 1 + added.map(nodes).sum::<usize>())
            .map_err(|s| Cause::TooLarge(Some(s)))?;
        for at in self.shapes.len()..out.len() {
            let at = Tm(at as u32);
            let inner = out
                .children(at)
                .iter()
                .map(|c| self.shapes[c.0 as usize].loops)
                .max()
                .unwrap_or(0);
            let height = stack_height(out.kind(at), |c| self.shapes[c.0 as usize].height);
            let k = out.kind(at);
            let own = k.is_for() || k.is_reduction() || k.is_fix();
            let nested = inner + u32::from(own);
            if nested > MAX_LOOPS || height > MAX_HEIGHT {
                return Err(Cause::TooLarge(None));
            }
            self.shapes.push(Shape {
                loops: nested,
                height,
            });
        }
        if self.depth > MAX_RECURSION {
            return Err(Cause::TooLarge(None));
        }
        Ok(())
    }
}
