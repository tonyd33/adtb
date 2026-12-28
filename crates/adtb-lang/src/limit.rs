//! Limits of this build, each of which a build with the `testing` feature may change for its
//! process.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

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
/// the conformance suite. A unit is one node of a type, a term, a scope or a plan a pass visits or
/// makes, where a constructor of an anonymous sum is a node of its type. Over texts that double at
/// each link a unit took at most 135 bytes held at once and 7,200 instructions, so that compiling
/// a text, to the program a run takes, holds at most 256 MiB for this spend. What a run holds is
/// charged to the grant of its call, and the operators of a plan printed for an `explain` or a
/// registration are charged to neither.
pub static BASE_SPEND: Limit = Limit::new(1400 << 10);

/// The spend each token of a text adds to [`BASE_SPEND`]: a list of ten thousand records that
/// each hold an anonymous sum spends 14 a token, a list of as many constructors 50, and a list
/// joined with a relation 53.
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

/// What a text has left to spend.
#[derive(Clone, Copy, Debug)]
struct Left {
    /// The units left, or the pass that found too few.
    units: Result<usize, Pass>,
    /// The whole allowance.
    whole: usize,
    /// Whether a pass ran out, one run [`afresh`] included.
    ran_out: bool,
}

impl Left {
    const fn all(whole: usize) -> Left {
        Left {
            units: Ok(whole),
            whole,
            ran_out: false,
        }
    }
}

thread_local! {
    /// The spend of the text this thread compiles; none while no spend is installed.
    static LEFT: Cell<Option<Left>> = const { Cell::new(None) };
}

/// The spend left to the text this thread compiles. While one lives, each [`Pass`] on this thread
/// charges it; with none, nothing is charged.
#[derive(Debug)]
#[must_use = "the text is charged only while this lives"]
pub struct Spend {
    before: Option<Left>,
    thread: std::marker::PhantomData<*const ()>,
}

impl Spend {
    /// Charge what this thread compiles until the returned spend drops to a text of `tokens`
    /// tokens, allowed [`BASE_SPEND`] and a multiple of them.
    pub fn of_tokens(tokens: usize) -> Spend {
        Spend::installing(Some(Left::all(allowance(tokens))))
    }

    fn installing(left: Option<Left>) -> Spend {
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
        Spend::installing(Some(Left::all(left)))
    }
}

impl Drop for Spend {
    fn drop(&mut self) {
        LEFT.set(self.before);
    }
}

/// The allowance of one new text, which each pass over what the text states pays from through
/// [`Purse::pay`]. Work outside a `pay` is charged to no text, whatever text sets it off.
#[derive(Debug)]
pub struct Purse(Mutex<Option<Left>>);

impl Purse {
    /// Returns the allowance of a text of `tokens` tokens.
    pub fn of_tokens(tokens: usize) -> Purse {
        Purse(Mutex::new(Some(Left::all(allowance(tokens)))))
    }

    /// Returns a purse of no text, whose [`Purse::pay`] charges what the thread charges already.
    pub const fn none() -> Purse {
        Purse(Mutex::new(None))
    }

    fn left(&self) -> MutexGuard<'_, Option<Left>> {
        self.0
            .lock()
            .expect("no panic while a purse is read or set")
    }

    /// Returns the refusal of the text once a pass spent past what was left, `None` before.
    pub fn spent(&self) -> Option<Spent> {
        self.left().and_then(|l| l.units.err().map(Spent))
    }

    /// Run `f`, charging it to the text.
    pub fn pay<T>(&self, f: impl FnOnce() -> T) -> T {
        let left = *self.left();
        if left.is_none() {
            return f();
        }
        let _outer = Spend::installing(left);
        let out = f();
        *self.left() = LEFT.get();
        out
    }

    /// Returns a purse holding what this one does, for a run of the text that may run again.
    ///
    /// Postcondition: neither purse pays for the other, so passes that share one allowance pay
    /// from one purse.
    #[must_use]
    pub fn for_a_run(&self) -> Purse {
        Purse(Mutex::new(*self.left()))
    }

    /// Set what is left to what `other` holds.
    pub fn refill(&self, other: &Purse) {
        let left = *other.left();
        *self.left() = left;
    }
}

/// The passes of one text that go over declarations a database holds beside those the text states:
/// the text pays for what each costs more than the same pass over what the database held before.
///
/// A pass is run against what is left first. Only when it runs out are the passes over what the
/// database held run, each one the text has paid for so far, to add what they cost to the
/// allowance, and the pass run again. So one account serves every such pass of a text: another
/// would know nothing of what the first held.
#[expect(missing_debug_implementations, reason = "it holds closures")]
pub struct Account<'a> {
    /// `None` for stored text, which pays for nothing.
    purse: Option<Purse>,
    /// The passes over what the database held whose cost the allowance lacks.
    held: Vec<Box<dyn FnOnce() + 'a>>,
}

impl<'a> Account<'a> {
    /// Returns the account of the new text whose allowance is `purse`.
    pub fn of_new(purse: Purse) -> Account<'a> {
        Account {
            purse: Some(purse),
            held: Vec::new(),
        }
    }

    /// Returns the account of stored text, which pays for nothing.
    pub fn of_stored() -> Account<'a> {
        Account {
            purse: None,
            held: Vec::new(),
        }
    }

    /// Returns whether the text is new.
    pub fn is_new(&self) -> bool {
        self.purse.is_some()
    }

    /// Return what `pass` returns, charged to the text for what it costs more than `held`, the
    /// same pass over what the database held before the text.
    ///
    /// Preconditions: `pass` gives the same each time it runs.
    pub fn pay<T>(&mut self, held: impl FnOnce() + 'a, pass: impl Fn() -> T) -> T {
        let Some(purse) = &self.purse else {
            return pass();
        };
        self.held.push(Box::new(held));
        let before = *purse.left();
        let out = purse.pay(&pass);
        let ran_out = |left: Option<Left>| left.is_some_and(|l| l.ran_out);
        if ran_out(before) || !ran_out(*purse.left()) {
            return out;
        }
        let cost: usize = self.held.drain(..).map(charged_by).sum();
        *purse.left() = before;
        purse.pay(|| {
            credit(cost);
            pass()
        })
    }

    /// Return what `pass` returns, a pass [`Account::pay`] charges elsewhere, run here against the
    /// whole allowance and what `held` costs, charging the text nothing.
    ///
    /// Preconditions: `pass` gives the same each time it runs.
    pub fn repeat<T>(&self, held: impl FnOnce(), pass: impl Fn() -> T) -> T {
        let whole = |purse: &Purse| Purse(Mutex::new(purse.left().map(|l| Left::all(l.whole))));
        let mut again = Account {
            purse: self.purse.as_ref().map(whole),
            held: Vec::new(),
        };
        again.pay(held, pass)
    }
}

/// Run `f` against the whole allowance of the text this thread compiles, charging the text
/// nothing for it. A refusal `f` meets reaches the text only through what `f` returns.
pub fn afresh<T>(f: impl FnOnce() -> T) -> T {
    let outer = Spend::installing(LEFT.get().map(|l| Left::all(l.whole)));
    let out = f();
    let ran_out = LEFT.get().is_some_and(|l| l.ran_out);
    drop(outer);
    LEFT.set(LEFT.get().map(|l| Left {
        ran_out: l.ran_out || ran_out,
        ..l
    }));
    out
}

/// Add `n` units to what is left to the text this thread compiles and to its allowance: what the
/// passes that follow spend on declarations the text does not state.
pub(crate) fn credit(n: usize) {
    LEFT.set(LEFT.get().map(|l| Left {
        units: l.units.map(|left| left.saturating_add(n)),
        whole: l.whole.saturating_add(n),
        ..l
    }));
}

/// Returns whether what this thread compiles is charged to a text.
pub(crate) fn charging() -> bool {
    LEFT.get().is_some()
}

/// Run `f` with no spend installed: it charges the text this thread compiles nothing and is held to
/// no allowance.
pub(crate) fn uncharged<T>(f: impl FnOnce() -> T) -> T {
    let _outer = Spend::installing(None);
    f()
}

/// Run `f` and return whether it gives `true` within what is left to the text this thread
/// compiles. Otherwise charge the text nothing for it.
pub(crate) fn charged_if(f: impl FnOnce() -> bool) -> bool {
    let before = LEFT.get();
    let kept = f() && LEFT.get().is_none_or(|l| l.units.is_ok());
    if !kept {
        LEFT.set(before);
    }
    kept
}

/// Run `f`, charging the text this thread compiles nothing for it. Returns what `f` charged.
pub(crate) fn charged_by(f: impl FnOnce()) -> usize {
    let whole = usize::MAX;
    let _outer = Spend::installing(Some(Left::all(whole)));
    f();
    match LEFT.get() {
        Some(Left {
            units: Ok(left), ..
        }) => whole - left,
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
    let Some(left) = LEFT.get() else {
        return Ok(());
    };
    let (units, charged) = match left.units {
        Ok(units) if units >= n => (Ok(units - n), Ok(())),
        Ok(_) => (Err(pass), Err(Spent(pass))),
        Err(first) => (Err(first), Err(Spent(first))),
    };
    LEFT.set(Some(Left {
        units,
        ran_out: left.ran_out || charged.is_err(),
        ..left
    }));
    charged
}
