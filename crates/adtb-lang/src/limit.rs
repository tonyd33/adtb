//! Limits of this build, each of which a build with the `testing` feature may change for its
//! process.

use std::sync::atomic::{AtomicUsize, Ordering};

/// A limit of this build.
#[derive(Debug)]
pub struct Limit {
    shipped: usize,
    tested: AtomicUsize,
}

impl Limit {
    pub const fn new(shipped: usize) -> Limit {
        Limit {
            shipped,
            tested: AtomicUsize::new(shipped),
        }
    }

    /// Returns the value this process holds to.
    pub fn get(&self) -> usize {
        if cfg!(feature = "testing") {
            self.tested.load(Ordering::Relaxed)
        } else {
            self.shipped
        }
    }

    /// Returns the value a build without the `testing` feature holds to.
    pub fn shipped(&self) -> usize {
        self.shipped
    }

    /// Hold this process to `value` until the returned guard drops, which restores the value held
    /// before.
    #[cfg(feature = "testing")]
    pub fn hold(&'static self, value: usize) -> Held {
        Held {
            limit: self,
            before: self.tested.swap(value, Ordering::Relaxed),
        }
    }
}

/// A limit held to a value other than its own until this drops.
#[cfg(feature = "testing")]
#[derive(Debug)]
#[must_use = "the limit is restored when this drops"]
pub struct Held {
    limit: &'static Limit,
    before: usize,
}

#[cfg(feature = "testing")]
impl Held {
    /// Returns the value the limit is held to.
    pub fn value(&self) -> usize {
        self.limit.get()
    }
}

#[cfg(feature = "testing")]
impl Drop for Held {
    fn drop(&mut self) {
        self.limit.tested.store(self.before, Ordering::Relaxed);
    }
}

/// The spend a text may take whatever its length: about seven times the most spent by any text of
/// the conformance suite. A unit is one node of a type, a term or a scope a pass visits or makes,
/// where a constructor of an anonymous sum is a node of its type. Over texts that double at each
/// link a unit took at most 135 bytes held at once and 7,200 instructions, so that this spend
/// takes at most 256 MiB.
pub static BASE_SPEND: Limit = Limit::new(1400 << 10);

/// The spend each token of a text adds to [`BASE_SPEND`]: a list of ten thousand records that
/// each hold an anonymous sum spends 14 a token, and a list of as many constructors 50.
pub static SPEND_PER_TOKEN: Limit = Limit::new(64);

/// Returns the spend a text of `tokens` tokens is allowed.
pub fn allowance(tokens: usize) -> usize {
    SPEND_PER_TOKEN
        .get()
        .saturating_mul(tokens)
        .saturating_add(BASE_SPEND.get())
}

/// A pass of compiling a text that charges its spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    Check,
    Normalise,
    Reads,
    Delta,
    Plan,
}

/// The pass a text spent past its allowance in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spent(Pass);

impl std::fmt::Display for Spent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pass = match self.0 {
            Pass::Check => "checking it",
            Pass::Normalise => "normalising it",
            Pass::Reads => "judging what it reads",
            Pass::Delta => "building the incremental checks of its constraints",
            Pass::Plan => "planning it",
        };
        write!(f, "the text spends past this build's limits {pass}")
    }
}

impl Spent {
    /// Returns the diagnostic of this refusal at `span`.
    pub(crate) fn at(self, span: crate::span::Span) -> crate::span::Diag {
        crate::span::Diag {
            span,
            message: self.to_string(),
            kind: crate::span::DiagKind::Spent,
        }
    }
}

/// What the text this thread compiles has left to spend, or the pass it spent past its allowance
/// in, and its whole allowance.
type Left = Option<(Result<usize, Pass>, usize)>;

thread_local! {
    /// The spend of the text this thread compiles; none while no spend is installed.
    static LEFT: std::cell::Cell<Left> = const { std::cell::Cell::new(None) };
}

/// The spend left to the text this thread compiles. While one lives, each [`Pass`] on this thread
/// charges it; with none, nothing is charged.
#[derive(Debug)]
#[must_use = "the text is charged only while this lives"]
pub struct Spend {
    before: Left,
    thread: std::marker::PhantomData<*const ()>,
}

impl Spend {
    /// Charge what this thread compiles until the returned spend drops to a text of `tokens`
    /// tokens, allowed [`BASE_SPEND`] and a multiple of them.
    pub fn of_tokens(tokens: usize) -> Spend {
        let whole = allowance(tokens);
        Spend::installing(Some((Ok(whole), whole)))
    }

    fn installing(left: Left) -> Spend {
        Spend {
            before: LEFT.replace(left),
            thread: std::marker::PhantomData,
        }
    }
}

#[cfg(test)]
impl Spend {
    /// Charge what this thread compiles until the returned spend drops to an allowance of `left`.
    pub(crate) fn of(left: usize) -> Spend {
        Spend::installing(Some((Ok(left), left)))
    }
}

impl Drop for Spend {
    fn drop(&mut self) {
        LEFT.set(self.before);
    }
}

/// What a text had left to spend when [`rest`] read it, for its later passes to charge on any
/// thread; by default nothing to charge.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rest(Left);

/// Returns what is left to the text this thread compiles.
pub fn rest() -> Rest {
    Rest(LEFT.get())
}

impl Rest {
    /// Charge what this thread compiles until the returned spend drops against what was left, or
    /// nothing when no spend was installed.
    pub fn resume(self) -> Spend {
        Spend::installing(self.0)
    }
}

/// Run `f` against the whole allowance of the text this thread compiles, charging the text
/// nothing for it. A refusal `f` meets reaches the text only through what `f` returns.
pub fn afresh<T>(f: impl FnOnce() -> T) -> T {
    let _outer = Spend::installing(LEFT.get().map(|(_, whole)| (Ok(whole), whole)));
    f()
}

/// Run `f` with no spend installed: it charges the text this thread compiles nothing and is held to
/// no allowance.
pub fn uncharged<T>(f: impl FnOnce() -> T) -> T {
    let _outer = Spend::installing(None);
    f()
}

/// Run `f` and return whether it gives `true` within what is left to the text this thread
/// compiles. Otherwise charge the text nothing for it.
pub(crate) fn charged_if(f: impl FnOnce() -> bool) -> bool {
    let before = LEFT.get();
    let kept = f() && !matches!(LEFT.get(), Some((Err(_), _)));
    if !kept {
        LEFT.set(before);
    }
    kept
}

/// Run `f`, charging the text this thread compiles nothing for it. Returns what `f` charged.
pub(crate) fn charged_by(f: impl FnOnce()) -> usize {
    let whole = usize::MAX;
    let _outer = Spend::installing(Some((Ok(whole), whole)));
    f();
    match LEFT.get() {
        Some((Ok(left), _)) => whole - left,
        _ => whole,
    }
}

/// Returns the tokens of `text`.
pub fn tokens(text: &str) -> usize {
    crate::lex::lex(text).0.len()
}

/// Charge `n` units to the text this thread compiles in `pass`, before the work they stand for.
/// Fail when less is left, naming the first pass that found too little; every later charge under
/// the same spend fails naming that pass, until [`afresh`] returns, which restores what was left before it.
pub fn charge(pass: Pass, n: usize) -> Result<(), Spent> {
    match LEFT.get() {
        Some((Ok(left), whole)) if left >= n => {
            LEFT.set(Some((Ok(left - n), whole)));
            Ok(())
        }
        Some((Ok(_), whole)) => {
            LEFT.set(Some((Err(pass), whole)));
            Err(Spent(pass))
        }
        Some((Err(first), _)) => Err(Spent(first)),
        None => Ok(()),
    }
}
