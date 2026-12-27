use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::Val;
use crate::kernel::Var;

/// The values of the variables of one arena's terms, innermost first.
#[derive(Clone, Debug, Default)]
pub(super) struct Env(Option<Rc<Frame>>);

#[derive(Debug)]
struct Frame {
    var: Var,
    val: Val,
    next: Env,
    /// The frames under this one.
    depth: u32,
    /// A frame under this one, by which any is reached in a logarithm of the depth.
    far: Env,
}

/// The depth each variable of the values of one function is bound at, of those bound past
/// [`NEAR`]. A binding may bind a variable again at another depth.
#[derive(Debug, Default)]
pub(super) struct Depths(RefCell<HashMap<Var, u32>>);

/// The frames a lookup walks one at a time.
const NEAR: u32 = 32;

impl Drop for Env {
    fn drop(&mut self) {
        let mut next = self.0.take();
        while let Some(frame) = next {
            next = match Rc::try_unwrap(frame) {
                Ok(mut f) => f.next.0.take(),
                Err(_) => None,
            };
        }
    }
}

impl Env {
    /// Returns these values with `var` bound to `val`.
    pub(super) fn with(&self, var: Var, val: Val, depths: &Depths) -> Env {
        let depth = self.0.as_ref().map_or(0, |f| f.depth + 1);
        if depth >= NEAR {
            depths.0.borrow_mut().insert(var, depth);
        }
        let far = match self.0.as_deref() {
            Some(f) => {
                let further = f.far.0.as_deref();
                let past = further.and_then(|g| g.far.0.as_deref());
                match (further, past) {
                    (Some(g), Some(h)) if f.depth - g.depth == g.depth - h.depth => g.far.clone(),
                    _ => self.clone(),
                }
            }
            None => Env::default(),
        };
        Env(Some(Rc::new(Frame {
            var,
            val,
            next: self.clone(),
            depth,
            far,
        })))
    }

    /// Returns the value of `var`.
    ///
    /// Preconditions: `depths` is of every binding of these values.
    pub(super) fn get(&self, var: Var, depths: &Depths) -> Option<&Val> {
        let top = self.0.as_deref()?;
        let found = top.within(var, NEAR);
        if found.is_some() || top.depth < NEAR {
            return found;
        }
        let bound = depths.0.borrow().get(&var).copied();
        let at = top.at(bound.unwrap_or(NEAR - 1).min(top.depth));
        if bound.is_some() && at.var != var {
            return top.within(var, u32::MAX);
        }
        at.within(var, NEAR)
    }
}

impl Frame {
    /// Returns the value of `var` when one of the first `frames` frames from this one binds it.
    fn within(&self, var: Var, frames: u32) -> Option<&Val> {
        let mut at = Some(self);
        for _ in 0..frames {
            let f = at?;
            if f.var == var {
                return Some(&f.val);
            }
            at = f.next.0.as_deref();
        }
        None
    }

    /// Returns the frame `depth` frames lie under.
    ///
    /// Preconditions: `depth` is at most this frame's.
    fn at(&self, depth: u32) -> &Frame {
        let mut f = self;
        while f.depth > depth {
            let far = f.far.0.as_deref().filter(|g| g.depth >= depth);
            let next = far.or(f.next.0.as_deref());
            f = next.expect("a frame lies under one of a greater depth");
        }
        f
    }
}
