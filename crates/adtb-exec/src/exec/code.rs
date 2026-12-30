use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use adtb_lang::ast::FnBody;
use adtb_lang::kernel::{self, CaseArm, Const, Kind, Prim, Terms, Tm, Var};
use adtb_lang::limit::{self, Pass};
use adtb_lang::schema::{Schema, ctor};
use adtb_lang::types::{Base, FnId, IntRange, RelRef, Ty, decimal_in_range};

use super::layout::batch_type;

use super::frame::{Frame, Sel};
use super::host::{HostCall, Hosts};
use super::memory::{Arena, Grant};
use super::prim::{self, Op, TextOp};
use super::slots::Slots;
use super::store::conv;
use super::types::{At, base, ctor_count, field, key_fields};
use super::value::{F32, F64, Val, mistyped};
use super::{Broken, Error, Fault};
use crate::plan::repr;

/// An operand of an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Opd {
    Var(u32),
    Reg(u32),
    Lit(u32),
}

#[derive(Clone, Debug)]
pub(super) enum Ins {
    Prim {
        op: Op,
        args: Vec<Opd>,
        dst: u32,
    },
    /// Put the value `make` builds at each row in `dst`.
    Make {
        make: Make,
        dst: u32,
    },
    Bind {
        var: u32,
        src: Opd,
    },
    /// Bind `var` to `src`, failing with `Broken::Unreachable` at a row whose constructor is not
    /// `ctor`.
    Narrow {
        src: Opd,
        ctor: u32,
        var: u32,
    },
    If {
        cond: Opd,
        then: Block,
        els: Block,
        dst: u32,
    },
    /// One arm per constructor position, `None` for those the scrutinee cannot hold.
    Case {
        scrut: Opd,
        arms: Vec<Option<(u32, Block)>>,
        dst: u32,
    },
    Try {
        body: Block,
        dst: u32,
    },
    Caller {
        dst: u32,
    },
    /// Call a host function once for every selected row.
    Host {
        call: Box<HostCall>,
        args: Vec<Opd>,
        dst: u32,
    },
    /// Fault every selected row with this fault.
    Fault(Fault),
    /// Reject the statement's input with the text of `msg` at the first selected row.
    Reject {
        msg: Opd,
    },
    Unreachable,
}

/// A value built of a row's operands, which raises no fault.
#[derive(Clone, Debug)]
pub(super) enum Make {
    Record(Vec<Opd>),
    /// The placeholder of fresh value occurrence `occurrence` from the values of `scope`.
    Placeholder {
        occurrence: u32,
        scope: Vec<Opd>,
    },
    /// Constructor `ctor` of `fields`, already in the order a `Val::Ctor` holds them.
    Ctor {
        ctor: u32,
        fields: Vec<Opd>,
    },
    Field {
        src: Opd,
        at: At,
    },
    /// The key of a row: one field's value, or the record of the fields at `at`, in the order
    /// the key declares them.
    Key {
        src: Opd,
        at: Vec<At>,
        single: bool,
    },
    Tag(Opd),
    Singleton(Opd),
    Union(Opd, Opd),
    /// The elements of a set whose constructor `keep` holds.
    Restrict {
        src: Opd,
        keep: Vec<bool>,
    },
}

/// Instructions, and the operand holding their value once they have run.
#[derive(Clone, Debug)]
pub(super) struct Block {
    ins: Vec<Ins>,
    out: Opd,
}

/// A compiled scalar expression.
#[derive(Clone, Debug)]
pub struct Code {
    block: Block,
    regs: u32,
    lits: Vec<Val>,
}

/// The values the instructions of a frame's code write, one column per register.
struct Regs {
    cols: Vec<Vec<Val>>,
    held: RefCell<Option<Arena>>,
    /// The bytes of `cols` not held in the grant yet.
    loose: usize,
}

/// The bytes of registers an evaluation holds before it takes them from its grant.
const LOOSE: usize = 64 << 10;

impl Regs {
    fn new(regs: u32) -> Regs {
        Regs {
            cols: vec![Vec::new(); regs as usize],
            held: RefCell::new(None),
            loose: 0,
        }
    }

    /// Hold `bytes` of the grant of `sh` as long as these registers.
    fn hold(&self, bytes: usize, sh: &Shared) -> Result<(), Error> {
        let Some(grant) = &sh.grant else {
            return Ok(());
        };
        let mut held = self.held.borrow_mut();
        held.get_or_insert_with(|| grant.arena()).grow(bytes)
    }

    /// Put `vals` in register `dst`, a column of `len` rows.
    fn put(
        &mut self,
        len: usize,
        dst: u32,
        vals: Vec<(u32, Val)>,
        sh: &Shared,
    ) -> Result<(), Error> {
        let col = &mut self.cols[dst as usize];
        if col.len() < len {
            self.loose += (len - col.len()) * size_of::<Val>();
            col.resize(len, Val::Int(0));
        }
        for (r, v) in vals {
            col[r as usize] = v;
        }
        if self.loose < LOOSE {
            return Ok(());
        }
        self.hold(self.loose, sh)?;
        self.loose = 0;
        Ok(())
    }

    /// Hold the bytes of `args` of the grant of `sh` as long as these registers, when `op` joins
    /// them into one value.
    fn charge_join(&self, op: &Op, args: &[&Val], sh: &Shared) -> Result<(), Error> {
        if !matches!(op, Op::Text(TextOp::ConcatText | TextOp::ConcatBytes)) {
            return Ok(());
        }
        self.hold(args.iter().map(|v| v.size()).sum(), sh)
    }
}

/// What the instructions of one evaluation read and write besides the rows selected.
struct Running<'f> {
    frame: &'f mut Frame,
    regs: Regs,
    sh: &'f Shared,
}

/// Where faults of rows go while they run.
#[derive(Debug, Default)]
pub struct Catch {
    /// Whether a fault is caught; when false it aborts the evaluation.
    on: bool,
    faults: Vec<(u32, Fault)>,
}

impl Catch {
    pub fn on() -> Catch {
        Catch {
            on: true,
            faults: Vec::new(),
        }
    }

    pub fn off() -> Catch {
        Catch::default()
    }

    /// Record `f` at `row`, or return it as the evaluation's error.
    pub fn fault(&mut self, row: u32, f: Fault) -> Result<(), Error> {
        if self.on {
            self.faults.push((row, f));
            Ok(())
        } else {
            Err(Error::Fault(f))
        }
    }

    /// Returns the faults caught so far, each with its row, in the order they were caught.
    pub fn faults(&self) -> &[(u32, Fault)] {
        &self.faults
    }

    /// Fault every row of `sel` with `f`, leaving none.
    fn fault_all(&mut self, sel: &mut Sel, f: Fault) -> Result<(), Error> {
        let since = self.faults.len();
        for &r in sel.iter() {
            self.fault(r, f)?;
        }
        self.drop_faulted(since, sel);
        Ok(())
    }

    /// Remove from `sel` the rows faulted since the catch held `since` faults.
    pub fn drop_faulted(&self, since: usize, sel: &mut Sel) {
        if self.faults.len() == since {
            return;
        }
        let bad: BTreeSet<u32> = self.faults[since..].iter().map(|(r, _)| *r).collect();
        sel.retain(|r| !bad.contains(r));
    }
}

/// What every evaluation of a plan shares.
#[derive(Clone, Debug)]
pub struct Shared {
    caller: Option<Val>,
    /// The grant of the running call, charged for what a value grows to.
    grant: Option<Arc<Grant>>,
    pub hosts: Arc<Hosts>,
    /// What counts the rows the call reads of each heap, `None` for a call nothing counts.
    reads: Option<Arc<dyn super::RowsRead>>,
    /// What the call drew of the statement's fresh values, `None` for a call that draws none.
    draws: Option<Arc<super::Draws>>,
}

impl Shared {
    /// Returns what a call for `caller` with the host functions `hosts` shares, before it runs.
    pub fn new(caller: Option<Val>, hosts: Arc<Hosts>) -> Shared {
        Shared {
            caller,
            grant: None,
            hosts,
            reads: None,
            draws: None,
        }
    }

    /// Returns this running for `caller` in `grant`, counting the rows it reads in `reads`, with
    /// the fresh values of `draws`.
    pub(super) fn running(
        self,
        caller: Option<Val>,
        grant: Arc<Grant>,
        reads: Option<Arc<dyn super::RowsRead>>,
        draws: Option<Arc<super::Draws>>,
    ) -> Shared {
        Shared {
            caller,
            grant: Some(grant),
            reads,
            draws,
            ..self
        }
    }

    /// Returns what counts the rows the call reads, `None` when nothing does.
    pub(super) fn reads(&self) -> Option<&Arc<dyn super::RowsRead>> {
        self.reads.as_ref()
    }
}

/// Rows by whether a condition holds of them.
struct Split {
    holds: Sel,
    fails: Sel,
}

/// Returns the rows of `sel` by whether `value` holds.
fn split_bool(sel: &Sel, value: impl Fn(u32) -> Result<bool, Error>) -> Result<Split, Error> {
    let mut t = Vec::new();
    let mut f = Vec::new();
    for &r in sel {
        if value(r)? {
            t.push(r);
        } else {
            f.push(r);
        }
    }
    Ok(Split { holds: t, fails: f })
}

impl Code {
    /// Evaluate the expression at the rows of `sel`, removing rows that fault when `catch` is
    /// on. Returns the value at each remaining row, by row.
    pub fn eval(
        &self,
        f: &mut Frame,
        sel: &mut Sel,
        catch: &mut Catch,
        sh: &Shared,
    ) -> Result<Vec<(u32, Val)>, Error> {
        let mut on = Running {
            frame: f,
            regs: Regs::new(self.regs),
            sh,
        };
        self.run(&self.block, &mut on, sel, catch)?;
        Ok(self.column(self.block.out, &on, sel))
    }

    /// Evaluate the expression at one row of a frame of one row.
    /// Returns the number of literals the code holds.
    #[cfg(test)]
    pub(super) fn literals(&self) -> usize {
        self.lits.len()
    }

    /// Returns whether an instruction of the code routes rows among several arms by their
    /// constructor.
    #[cfg(test)]
    pub(super) fn routes_by_tag(&self) -> bool {
        fn routes(b: &Block) -> bool {
            b.ins.iter().any(|i| match i {
                Ins::Case { arms, .. } => {
                    arms.iter().flatten().count() > 1
                        || arms.iter().flatten().any(|(_, b)| routes(b))
                }
                Ins::If { then, els, .. } => routes(then) || routes(els),
                Ins::Try { body, .. } => routes(body),
                _ => false,
            })
        }
        routes(&self.block)
    }

    pub fn eval_one(&self, f: &mut Frame, sh: &Shared) -> Result<Val, Error> {
        let mut sel = vec![0];
        let mut v = self.eval(f, &mut sel, &mut Catch::off(), sh)?;
        Ok(v.pop().expect("a row with no catch keeps its value").1)
    }

    fn get<'a>(&'a self, o: Opd, on: &'a Running<'_>, row: u32) -> &'a Val {
        match o {
            Opd::Var(v) => on.frame.get(v, row),
            Opd::Reg(r) => &on.regs.cols[r as usize][row as usize],
            Opd::Lit(i) => &self.lits[i as usize],
        }
    }

    /// Returns the value of `o` at each row of `sel`, by row.
    fn column(&self, o: Opd, on: &Running<'_>, sel: &Sel) -> Vec<(u32, Val)> {
        sel.iter()
            .map(|&r| (r, self.get(o, on, r).clone()))
            .collect()
    }

    /// Returns what `each` gives at every row of `sel`, by row.
    fn map<'a>(
        &'a self,
        on: &'a Running<'_>,
        sel: &Sel,
        mut each: impl FnMut(&dyn Fn(Opd) -> &'a Val) -> Result<Val, Error>,
    ) -> Result<Vec<(u32, Val)>, Error> {
        let mut out = Vec::with_capacity(sel.len());
        for &r in sel {
            out.push((r, each(&|o| self.get(o, on, r))?));
        }
        Ok(out)
    }

    fn run(
        &self,
        b: &Block,
        on: &mut Running<'_>,
        sel: &mut Sel,
        catch: &mut Catch,
    ) -> Result<(), Error> {
        let len = on.frame.len();
        for ins in &b.ins {
            if sel.is_empty() {
                return Ok(());
            }
            match ins {
                Ins::Prim { op, args, dst } => {
                    let out = self.prim(op, args, on, sel, catch)?;
                    on.regs.put(len, *dst, out, on.sh)?;
                }
                Ins::Make { make, dst } => {
                    let out = self.make(make, on, sel)?;
                    on.regs.put(len, *dst, out, on.sh)?;
                }
                Ins::Bind { var, src } => {
                    let vals = self.column(*src, on, sel);
                    on.frame.bind(*var, vals)?;
                }
                Ins::Narrow { src, ctor, var } => {
                    let mut vals = Vec::with_capacity(sel.len());
                    for &r in sel.iter() {
                        let v = self.get(*src, on, r);
                        if v.ctor_of()? != *ctor {
                            return Err(Broken::Unreachable.into());
                        }
                        vals.push((r, v.clone()));
                    }
                    on.frame.bind(*var, vals)?;
                }
                Ins::If {
                    cond,
                    then,
                    els,
                    dst,
                } => {
                    let Split {
                        holds: mut t,
                        fails: mut e,
                    } = split_bool(sel, |r| self.get(*cond, on, r).truth())?;
                    let since = catch.faults().len();
                    let mut out = Vec::new();
                    for (blk, s) in [(then, &mut t), (els, &mut e)] {
                        self.run(blk, on, s, catch)?;
                        out.extend(self.column(blk.out, on, s));
                    }
                    catch.drop_faulted(since, sel);
                    on.regs.put(len, *dst, out, on.sh)?;
                }
                Ins::Case { scrut, arms, dst } => {
                    let out = self.case(*scrut, arms, on, sel, catch)?;
                    on.regs.put(len, *dst, out, on.sh)?;
                }
                Ins::Try { body, dst } => {
                    let out = self.caught(body, on, sel)?;
                    on.regs.put(len, *dst, out, on.sh)?;
                }
                Ins::Caller { dst } => {
                    let c = on.sh.caller.clone().ok_or(Error::NoCaller)?;
                    let out = sel.iter().map(|&r| (r, c.clone())).collect();
                    on.regs.put(len, *dst, out, on.sh)?;
                }
                Ins::Host { call, args, dst } => {
                    let rows: Vec<Vec<&Val>> = sel
                        .iter()
                        .map(|&r| args.iter().map(|o| self.get(*o, on, r)).collect())
                        .collect();
                    match call.call(&on.sh.hosts, &rows)? {
                        Ok(vals) => {
                            let out = sel.iter().copied().zip(vals).collect();
                            on.regs.put(len, *dst, out, on.sh)?;
                        }
                        Err(fault) => catch.fault_all(sel, fault)?,
                    }
                }
                Ins::Fault(fault) => catch.fault_all(sel, *fault)?,
                Ins::Reject { msg } => {
                    if let Some(&r) = sel.first() {
                        let t = self.get(*msg, on, r).as_text()?;
                        return Err(Error::Rejected {
                            source: String::new(),
                            line: 0,
                            detail: t.to_owned(),
                        });
                    }
                }
                Ins::Unreachable => {
                    return Err(Broken::Unreachable.into());
                }
            }
        }
        Ok(())
    }

    /// Returns `op` of `args` at each row of `sel`, dropping the rows it faults at.
    fn prim(
        &self,
        op: &Op,
        args: &[Opd],
        on: &Running<'_>,
        sel: &mut Sel,
        catch: &mut Catch,
    ) -> Result<Vec<(u32, Val)>, Error> {
        let mut xs: Vec<&Val> = Vec::with_capacity(args.len());
        let since = catch.faults().len();
        let mut out = Vec::with_capacity(sel.len());
        for &r in sel.iter() {
            xs.clear();
            xs.extend(args.iter().map(|o| self.get(*o, on, r)));
            on.regs.charge_join(op, &xs, on.sh)?;
            if op.prints()
                && let Some(d) = &on.sh.draws
                && d.record(xs[0])
            {
                out.push((r, Val::Text(Arc::from(""))));
                continue;
            }
            match prim::apply(op, &xs)? {
                Ok(v) => out.push((r, v)),
                Err(fault) => catch.fault(r, fault)?,
            }
        }
        catch.drop_faulted(since, sel);
        Ok(out)
    }

    /// Returns the value `make` builds at each row of `sel`.
    fn make(&self, make: &Make, on: &Running<'_>, sel: &Sel) -> Result<Vec<(u32, Val)>, Error> {
        match make {
            Make::Record(fields) => self.map(on, sel, |get| {
                Ok(Val::record(
                    fields.iter().map(|o| get(*o).clone()).collect(),
                ))
            }),
            Make::Placeholder { occurrence, scope } => self.map(on, sel, |get| {
                let p = Val::Placeholder {
                    occurrence: *occurrence,
                    scope: scope.iter().map(|o| get(*o).clone()).collect(),
                };
                Ok(match on.sh.draws.as_ref().and_then(|d| d.drawn(&p)) {
                    Some(v) => v.clone(),
                    None => p,
                })
            }),
            Make::Ctor { ctor, fields } => self.map(on, sel, |get| {
                Ok(Val::ctor(
                    *ctor,
                    fields.iter().map(|o| get(*o).clone()).collect(),
                ))
            }),
            Make::Field { src, at } => self.map(on, sel, |get| {
                let v = get(*src);
                let i = match v {
                    Val::Ctor(..) => at.of(v.ctor_of()?)?,
                    _ => at.of(0)?,
                };
                Ok(v.fields()?[i].clone())
            }),
            Make::Key { src, at, single } => self.map(on, sel, |get| {
                let v = get(*src);
                let c = match v {
                    Val::Record(_) => 0,
                    v => v.ctor_of()?,
                };
                let fs = v.fields()?;
                let mut ks: Vec<Val> = at
                    .iter()
                    .map(|a| {
                        let at = a.of(c)?;
                        fs.get(at)
                            .cloned()
                            .ok_or_else(|| mistyped("a value with the key's fields", v))
                    })
                    .collect::<Result<_, Error>>()?;
                Ok(if *single {
                    ks.pop().expect("a key has a field")
                } else {
                    Val::record(ks)
                })
            }),
            Make::Tag(src) => self.map(on, sel, |get| Ok(Val::tag(get(*src).ctor_of()?))),
            Make::Singleton(src) => self.map(on, sel, |get| {
                Ok(Val::set(BTreeSet::from([get(*src).clone()])))
            }),
            Make::Union(a, b) => self.map(on, sel, |get| {
                let (x, y) = (get(*a).as_set()?, get(*b).as_set()?);
                Ok(if y.is_empty() {
                    get(*a).clone()
                } else if x.is_empty() {
                    get(*b).clone()
                } else {
                    Val::set(x.union(y).cloned().collect())
                })
            }),
            Make::Restrict { src, keep } => self.map(on, sel, |get| {
                let mut kept = BTreeSet::new();
                for v in get(*src).as_set()? {
                    let c = v.ctor_of()?;
                    let kept_ctor = keep.get(c as usize).copied();
                    if kept_ctor.ok_or_else(|| mistyped("a constructor of the set", v))? {
                        kept.insert(v.clone());
                    }
                }
                Ok(Val::set(kept))
            }),
        }
    }

    /// Returns the value of the arm each row of `sel` takes by the constructor of `scrut`, dropping
    /// the rows that fault.
    fn case(
        &self,
        scrut: Opd,
        arms: &[Option<(u32, Block)>],
        on: &mut Running<'_>,
        sel: &mut Sel,
        catch: &mut Catch,
    ) -> Result<Vec<(u32, Val)>, Error> {
        let mut by: Vec<Sel> = vec![Vec::new(); arms.len()];
        for &r in sel.iter() {
            let c = self.get(scrut, on, r).ctor_of()?;
            super::arm(arms, c)?;
            by[c as usize].push(r);
        }
        let since = catch.faults().len();
        let mut out = Vec::new();
        for (c, mut s) in by.into_iter().enumerate() {
            if s.is_empty() {
                continue;
            }
            let (var, blk) = super::arm(arms, c as u32)?;
            let vals = self.column(scrut, on, &s);
            on.frame.bind(*var, vals)?;
            self.run(blk, on, &mut s, catch)?;
            out.extend(self.column(blk.out, on, &s));
        }
        catch.drop_faulted(since, sel);
        Ok(out)
    }

    /// Returns `body` at each row of `sel` as `Ok` its value, or `Err` the fault it raises.
    fn caught(
        &self,
        body: &Block,
        on: &mut Running<'_>,
        sel: &Sel,
    ) -> Result<Vec<(u32, Val)>, Error> {
        let mut inner = Catch::on();
        let mut s = sel.clone();
        self.run(body, on, &mut s, &mut inner)?;
        let mut out: Vec<(u32, Val)> = s
            .iter()
            .map(|&r| {
                let v = self.get(body.out, on, r).clone();
                (r, Val::ctor(ctor::OK, vec![v]))
            })
            .collect();
        out.extend(
            inner
                .faults()
                .iter()
                .map(|(r, x)| (*r, Val::ctor(ctor::ERR, vec![Val::tag(x.ctor())]))),
        );
        Ok(out)
    }
}

/// The compiler of the scalar expressions of one arena.
pub(super) struct Compiler<'a> {
    schema: &'a Schema,
    terms: &'a Terms,
    codes: HashMap<Tm, Compiled>,
    pub(super) slots: Slots,
    stop: StopCheck<'a>,
    /// The terms visited so far.
    visited: usize,
    /// The terms and chains gone through so far.
    looked: usize,
    /// The most registers a code has.
    pub(super) regs: u32,
}

/// Fail with what stops the call that compiles, if anything does.
pub type StopCheck<'a> = &'a dyn Fn() -> Result<(), Error>;

/// The terms a compiler visits for one unit. The plan paid for its chains and their steps.
const VISITS: usize = 2;

/// The terms and chains a compiler goes through between two looks at what stops it.
const LOOK: usize = 256;

/// The code of a term, which holds wherever each variable it reads has the slot it had and no
/// variable in scope has one of `own` on.
struct Compiled {
    code: Arc<Code>,
    reads: Vec<(Var, u32)>,
    own: u32,
}

/// The state of compiling one expression.
struct Emit {
    /// The first slot of the expression's own variables.
    own: u32,
    /// The variables it reads and does not bind, each with its slot.
    reads: BTreeMap<Var, u32>,
    regs: u32,
    lits: Vec<Val>,
    /// The literal of each constant term, which a term written out many times holds once.
    at: HashMap<Tm, Opd>,
}

impl Emit {
    fn reg(&mut self) -> u32 {
        self.regs += 1;
        self.regs - 1
    }

    /// Push the instruction `of` makes of a new register. Returns the register.
    fn put(&mut self, ins: &mut Vec<Ins>, of: impl FnOnce(u32) -> Ins) -> Opd {
        let dst = self.reg();
        ins.push(of(dst));
        Opd::Reg(dst)
    }

    fn make(&mut self, ins: &mut Vec<Ins>, make: Make) -> Opd {
        self.put(ins, |dst| Ins::Make { make, dst })
    }

    fn lit(&mut self, v: Val) -> Opd {
        self.lits.push(v);
        Opd::Lit(self.lits.len() as u32 - 1)
    }
}

impl<'a> Compiler<'a> {
    pub(super) fn new(schema: &'a Schema, terms: &'a Terms, stop: StopCheck<'a>) -> Compiler<'a> {
        Compiler {
            schema,
            terms,
            codes: HashMap::new(),
            slots: Slots::default(),
            stop,
            visited: 0,
            looked: 0,
            regs: 0,
        }
    }

    /// Charge `n` units to the text this thread compiles.
    pub(super) fn pay(&self, n: usize) -> Result<(), Error> {
        limit::charge(Pass::Plan, n).map_err(Error::Spent)
    }

    /// Charge the visit of a term, before it, and look at what stops the call.
    fn visit(&mut self) -> Result<(), Error> {
        self.visited += 1;
        if self.visited.is_multiple_of(VISITS) {
            self.pay(1)?;
        }
        self.look()
    }

    /// Fail with what stops the call, looking at it once every [`LOOK`] calls.
    pub(super) fn look(&mut self) -> Result<(), Error> {
        self.looked += 1;
        match self.looked.is_multiple_of(LOOK) {
            true => (self.stop)(),
            false => Ok(()),
        }
    }

    pub(super) fn stop(&self) -> StopCheck<'a> {
        self.stop
    }

    pub(super) fn schema(&self) -> &'a Schema {
        self.schema
    }

    pub(super) fn terms(&self) -> &'a Terms {
        self.terms
    }

    /// Returns the code of scalar expression `t`.
    pub(super) fn code(&mut self, t: Tm) -> Result<Arc<Code>, Error> {
        let own = self.slots.next();
        if let Some(c) = self.codes.get(&t)
            && own <= c.own
            && (c.reads.iter()).all(|(v, slot)| self.slots.of(*v).is_ok_and(|s| s == *slot))
        {
            return Ok(c.code.clone());
        }
        let mut e = Emit {
            own,
            reads: BTreeMap::new(),
            regs: 0,
            lits: Vec::new(),
            at: HashMap::new(),
        };
        let block = self.block(&mut e, t)?;
        self.regs = self.regs.max(e.regs);
        let code = Arc::new(Code {
            block,
            regs: e.regs,
            lits: e.lits,
        });
        let held = Compiled {
            code: code.clone(),
            reads: e.reads.into_iter().collect(),
            own,
        };
        self.codes.insert(t, held);
        Ok(code)
    }

    /// Returns the call of host function `func` with `args` for a result of type `ty`.
    ///
    /// Fail with `Unsupported` for a function of another kind and for one whose argument or
    /// result types no batch column holds.
    fn host(&self, func: FnId, args: &[Tm], ty: &Ty) -> Result<HostCall, Error> {
        let def = self.schema.function(func);
        let unsupported = || Error::Unsupported(format!("a call of `{}`", def.name));
        let FnBody::Host { name, version, .. } = &def.body else {
            return Err(unsupported());
        };
        let column = |t: &Ty| batch_type(self.schema, t).ok_or_else(unsupported);
        Ok(HostCall {
            function: def.name.clone(),
            symbol: name.clone(),
            version: version.clone(),
            params: args
                .iter()
                .map(|x| column(self.terms.ty(*x)))
                .collect::<Result<_, _>>()?,
            result: column(ty)?,
            conv: conv(self.schema, ty),
        })
    }

    fn block(&mut self, e: &mut Emit, t: Tm) -> Result<Block, Error> {
        let mut ins = Vec::new();
        let next = self.slots.next();
        let out = self.expr(e, &mut ins, t)?;
        self.slots.release(next);
        Ok(Block { ins, out })
    }

    /// Returns the value of constant `c` at `ty`, or the fault of an integer constant outside the
    /// range of its type.
    fn constant(&self, c: &Const, ty: &Ty) -> Result<Val, Fault> {
        let b = base(self.schema, ty);
        Ok(match (c, b) {
            (Const::Int(i), Some(Base::Decimal(s))) => Val::Decimal(
                i.checked_mul(10i128.pow(u32::from(s)))
                    .filter(|d| decimal_in_range(*d))
                    .ok_or(Fault::ArithmeticOverflow)?,
            ),
            (Const::Int(i), Some(Base::F32)) => Val::F32(F32::new(*i as f32)),
            (Const::Int(i), Some(Base::F64)) => Val::F64(F64::new(*i as f64)),
            (Const::Int(i), b) => {
                let IntRange { lo, hi } = b.and_then(Base::int_range).unwrap_or(IntRange {
                    lo: i64::MIN,
                    hi: i64::MAX,
                });
                let v = i64::try_from(*i).map_err(|_| Fault::ArithmeticOverflow)?;
                if !(lo..=hi).contains(&v) {
                    return Err(Fault::ArithmeticOverflow);
                }
                Val::Int(v)
            }
            (Const::Decimal(d), _) => Val::Decimal(*d),
            (Const::Float(x), Some(Base::F32)) => Val::F32(F32::new(*x as f32)),
            (Const::Float(x), _) => Val::F64(F64::new(*x)),
            (Const::Text(s), _) => Val::text(s),
            (Const::Duration(d), _) => Val::Duration(*d),
        })
    }

    /// Returns the operands of `xs`, compiled in order.
    fn exprs<'t>(
        &mut self,
        e: &mut Emit,
        ins: &mut Vec<Ins>,
        xs: impl IntoIterator<Item = &'t Tm>,
    ) -> Result<Vec<Opd>, Error> {
        xs.into_iter().map(|x| self.expr(e, ins, *x)).collect()
    }

    fn expr(&mut self, e: &mut Emit, ins: &mut Vec<Ins>, t: Tm) -> Result<Opd, Error> {
        self.visit()?;
        let terms = self.terms;
        kernel::validate_node(self.schema, terms, t).map_err(Broken::IllTyped)?;
        let ty = terms.ty(t);
        let kind = terms.kind(t);
        Ok(match kind {
            Kind::Var(v) => self.var(e, *v)?,
            Kind::Const(c) => match (e.at.get(&t), self.constant(c, ty)) {
                (Some(opd), _) => *opd,
                (None, Ok(v)) => {
                    let opd = e.lit(v);
                    e.at.insert(t, opd);
                    opd
                }
                (None, Err(fault)) => e.put(ins, |_| Ins::Fault(fault)),
            },
            Kind::Prim(p, xs) => self.prim(e, ins, p, xs, ty)?,
            Kind::Record(fs) => {
                let fields = self.exprs(e, ins, fs.iter().map(|(_, x)| x))?;
                e.make(ins, Make::Record(fields))
            }
            Kind::Placeholder {
                occurrence, scope, ..
            } => {
                let scope = self.exprs(e, ins, scope)?;
                let occurrence = *occurrence;
                e.make(ins, Make::Placeholder { occurrence, scope })
            }
            Kind::Ctor { ctor, fields } => {
                let fields = self.ctor_fields(e, ins, *ctor, fields, ty)?;
                e.make(
                    ins,
                    Make::Ctor {
                        ctor: *ctor,
                        fields,
                    },
                )
            }
            Kind::Field(x, name) => {
                let at = field(self.schema, terms.ty(*x), name)?;
                if let At::ByCtor(at) = &at {
                    self.pay(at.len())?;
                }
                let src = self.expr(e, ins, *x)?;
                e.make(ins, Make::Field { src, at })
            }
            Kind::Key(x) => self.key(e, ins, *x, ty)?,
            Kind::KeyOf(rel, x) if self.schema.relation(*rel).key.len() > 1 => {
                let (at, single) = key_fields(self.schema, *rel, terms.ty(*x))?;
                let src = self.expr(e, ins, *x)?;
                e.make(ins, Make::Key { src, at, single })
            }
            Kind::KeyOf(_, x) => self.expr(e, ins, *x)?,
            Kind::Tag(x) => {
                let src = self.expr(e, ins, *x)?;
                e.make(ins, Make::Tag(src))
            }
            Kind::Singleton(x) => {
                let src = self.expr(e, ins, *x)?;
                e.make(ins, Make::Singleton(src))
            }
            Kind::EmptySet => e.lit(Val::empty_set()),
            Kind::Union(a, b) => {
                let a = self.expr(e, ins, *a)?;
                let b = self.expr(e, ins, *b)?;
                e.make(ins, Make::Union(a, b))
            }
            Kind::Restrict(x, set) => self.restrict(e, ins, *x, set)?,
            Kind::Let(v, a, b) => {
                let src = self.expr(e, ins, *a)?;
                let v = self.slots.bind(*v);
                ins.push(Ins::Bind { var: v.slot, src });
                let out = self.expr(e, ins, *b)?;
                self.slots.unbind(v);
                out
            }
            Kind::If(c, a, b) => {
                let cond = self.expr(e, ins, *c)?;
                let then = self.block(e, *a)?;
                let els = self.block(e, *b)?;
                e.put(ins, |dst| Ins::If {
                    cond,
                    then,
                    els,
                    dst,
                })
            }
            Kind::Case { scrutinee, arms } => self.case(e, ins, *scrutinee, arms)?,
            Kind::Try(x) => {
                let body = self.block(e, *x)?;
                e.put(ins, |dst| Ins::Try { body, dst })
            }
            Kind::Caller => e.put(ins, |dst| Ins::Caller { dst }),
            Kind::Call { func, args, .. } => {
                let call = Box::new(self.host(*func, args, ty)?);
                let args = self.exprs(e, ins, args)?;
                e.put(ins, |dst| Ins::Host { call, args, dst })
            }
            Kind::Reject(m) => {
                let msg = self.expr(e, ins, *m)?;
                ins.push(Ins::Reject { msg });
                e.lit(Val::Int(0))
            }
            Kind::Unreachable => {
                ins.push(Ins::Unreachable);
                e.lit(Val::Int(0))
            }
            other @ (Kind::Lam(..)
            | Kind::App(..)
            | Kind::Deref { .. }
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..)) => {
                return Err(Error::Unsupported(format!(
                    "{} in a scalar expression",
                    form(other)
                )));
            }
        })
    }

    fn var(&self, e: &mut Emit, v: Var) -> Result<Opd, Error> {
        let slot = self.slots.of(v)?;
        if slot < e.own {
            e.reads.insert(v, slot);
        }
        Ok(Opd::Var(slot))
    }

    /// Compile the key, of type `ty`, of row `x`.
    fn key(&mut self, e: &mut Emit, ins: &mut Vec<Ins>, x: Tm, ty: &Ty) -> Result<Opd, Error> {
        let Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } = ty
        else {
            panic!("`key` names a declared relation, found {ty:?}");
        };
        let of = self.terms.ty(x);
        self.pay(ctor_count(self.schema, of))?;
        let (at, single) = key_fields(self.schema, *rel, of)?;
        let src = self.expr(e, ins, x)?;
        Ok(e.make(ins, Make::Key { src, at, single }))
    }

    /// Compile the selection of the elements of set `x` whose constructor `set` holds.
    fn restrict(
        &mut self,
        e: &mut Emit,
        ins: &mut Vec<Ins>,
        x: Tm,
        set: &[u32],
    ) -> Result<Opd, Error> {
        let elem = super::types::elem(self.schema, self.terms.ty(x));
        let n = ctor_count(self.schema, &elem.expect("a restriction is of a set"));
        self.pay(n)?;
        let mut keep = vec![false; n];
        for c in set {
            keep[*c as usize] = true;
        }
        let src = self.expr(e, ins, x)?;
        Ok(e.make(ins, Make::Restrict { src, keep }))
    }

    /// Compile primitive `p` of `xs` at result type `ty`, chosen by their types and literals.
    fn prim(
        &mut self,
        e: &mut Emit,
        ins: &mut Vec<Ins>,
        p: &Prim,
        xs: &[Tm],
        ty: &Ty,
    ) -> Result<Opd, Error> {
        if let (Prim::KeyValue, [x], Ty::Record(fs)) = (p, xs, ty)
            && let Ty::Key { rel, .. } = self.terms.ty(*x)
        {
            let held = super::declared_key_ty(self.schema, *rel);
            let at = (fs.iter())
                .map(|(n, _)| field(self.schema, &held, n))
                .collect::<Result<_, _>>()?;
            let (src, single) = (self.expr(e, ins, *x)?, false);
            return Ok(e.make(ins, Make::Key { src, at, single }));
        }
        let args = self.exprs(e, ins, xs)?;
        let tys: Vec<Ty> = xs.iter().map(|x| self.terms.ty(*x).clone()).collect();
        let consts: Vec<Option<Val>> = args
            .iter()
            .map(|a| match a {
                Opd::Lit(i) => Some(e.lits[*i as usize].clone()),
                _ => None,
            })
            .collect();
        let op = prim::choose(self.schema, p.clone(), &tys, &consts, ty)?;
        Ok(e.put(ins, |dst| Ins::Prim { op, args, dst }))
    }

    /// Returns the operands of `fields`, compiled in the order given, in the order constructor
    /// `ctor` of `ty` declares them.
    fn ctor_fields(
        &mut self,
        e: &mut Emit,
        ins: &mut Vec<Ins>,
        ctor: u32,
        fields: &[(String, Tm)],
        ty: &Ty,
    ) -> Result<Vec<Opd>, Error> {
        let given: Vec<(String, Opd)> = fields
            .iter()
            .map(|(n, x)| Ok((n.clone(), self.expr(e, ins, *x)?)))
            .collect::<Result<_, Error>>()?;
        let order = match repr(self.schema, ty) {
            Ty::Data { .. } => super::types::ctor_fields(self.schema, ty, ctor)
                .expect("a constructor's data type is a sum")
                .into_iter()
                .map(|(n, _)| n)
                .collect(),
            _ => given.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
        };
        Ok(order
            .iter()
            .map(|n| {
                given
                    .iter()
                    .find(|(g, _)| g == n)
                    .map(|(_, o)| *o)
                    .expect("a constructor is given every field it declares")
            })
            .collect())
    }

    /// Compile a `case` of `scrutinee`. One with a single reachable arm runs that arm in place,
    /// after a check of the constructor.
    fn case(
        &mut self,
        e: &mut Emit,
        ins: &mut Vec<Ins>,
        scrutinee: Tm,
        arms: &[CaseArm<Tm>],
    ) -> Result<Opd, Error> {
        let reachable: Vec<_> = arms
            .iter()
            .filter(|a| !self.terms.kind(a.body).is_unreachable())
            .collect();
        if let [CaseArm { ctor, var: v, body }] = reachable[..] {
            let src = self.expr(e, ins, scrutinee)?;
            let v = self.slots.bind(*v);
            ins.push(Ins::Narrow {
                src,
                ctor: *ctor,
                var: v.slot,
            });
            let out = self.expr(e, ins, *body);
            self.slots.unbind(v);
            return out;
        }
        let n = ctor_count(self.schema, self.terms.ty(scrutinee));
        self.pay(n)?;
        let scrut = self.expr(e, ins, scrutinee)?;
        let mut compiled = vec![None; n];
        for CaseArm {
            ctor: c,
            var: v,
            body,
        } in arms
        {
            let (next, v) = (self.slots.next(), self.slots.bind(*v));
            compiled[*c as usize] = Some((v.slot, self.block(e, *body)?));
            self.slots.unbind(v);
            self.slots.release(next);
        }
        Ok(e.put(ins, |dst| Ins::Case {
            scrut,
            arms: compiled,
            dst,
        }))
    }
}

/// Returns what a term of kind `kind` is, as a refusal names it.
fn form(kind: &Kind) -> &'static str {
    match kind {
        Kind::Var(_) => "a variable",
        Kind::Const(_) => "a constant",
        Kind::Prim(..) => "a primitive",
        Kind::Record(_) => "a record",
        Kind::Field(..) => "a field read",
        Kind::Ctor { .. } => "a constructor",
        Kind::Case { .. } => "a `match`",
        Kind::If(..) => "an `if`",
        Kind::Let(..) => "a `let`",
        Kind::Lam(..) => "a function value",
        Kind::App(..) => "an application of a function value",
        Kind::Call { .. } => "a call",
        Kind::Caller => "`caller`",
        Kind::Key(_) => "`key`",
        Kind::KeyOf(..) => "a key value",
        Kind::Deref { .. } => "the row of a key",
        Kind::Tag(_) => "a constructor tag",
        Kind::Try(_) => "`try`",
        Kind::Rel(..) => "a relation",
        Kind::Transition(..) => "the rows a statement inserts or deletes",
        Kind::Restrict(..) => "a constructor selection",
        Kind::EmptySet => "an empty set",
        Kind::Singleton(_) => "a set",
        Kind::Union(..) => "a union",
        Kind::For(..) => "a comprehension",
        Kind::IsEmpty(_) => "a test for an empty set",
        Kind::Exists(_) => "an `exists`",
        Kind::Agg { .. } => "an aggregate",
        Kind::Group { .. } => "a `group`",
        Kind::Top { .. } => "a `top`",
        Kind::Fix(..) => "a `fix`",
        Kind::Fresh(..) | Kind::Placeholder { .. } => "a generated value",
        Kind::Only(_) => "`only`",
        Kind::At { .. } | Kind::AtApart { .. } => "an `at` block",
        Kind::Present { .. } => "an ordered result",
        Kind::Reject(_) => "`reject`",
        Kind::Unreachable => "an unreachable position",
        Kind::Skip => "`skip`",
        Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Upsert { .. }
        | Kind::Rejects { .. }
        | Kind::Par(_)
        | Kind::LetBang(..)
        | Kind::Block(..) => "a write",
        Kind::Fail(_) => "`fail`",
        Kind::Transact(..) => "a `transact` block",
    }
}
