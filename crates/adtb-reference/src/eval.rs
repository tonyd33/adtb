//! Evaluate kernel terms over a database of constructor relations.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use adtb_file::{Disk, Files, Record};
use adtb_lang::check::Program;
use adtb_lang::kernel::{Agg, CaseArm, Const, FileFormat, Form, Kind, Terms, Tm, Transition, Var};
use adtb_lang::schema::{Committed, TypeDefKind, ctor};
use adtb_lang::textual::PrintError;
use adtb_lang::types::{Base, CtorSet, FnId, RelId, RelRef, Ty};

use crate::big::Big;
use crate::num::{digits38, in_range};
use crate::observe::{Observe, Whole};
use crate::prim;
use crate::stmt::{Formed, Rejection, Stmt};
use crate::unicode::Compiled;
use crate::value::{Value, canon32, canon64};

/// A database: the rows of each constructor relation, by relation variable and constructor index.
pub type Database = BTreeMap<(RelId, u32), BTreeSet<Value>>;

/// A constructor of the prelude sum `Fault`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    DivisionByZero,
    ArithmeticOverflow,
    OutOfRange,
    NotFinite,
    NoSuchDate,
    UnknownZone,
    InvalidText,
    InvalidSpan,
    NegativeCount,
    NoSuchRow,
    FunctionFailed,
}

impl Fault {
    /// Returns the position of the prelude constructor.
    pub(crate) const fn ctor(self) -> u32 {
        match self {
            Fault::DivisionByZero => ctor::DIVISION_BY_ZERO,
            Fault::ArithmeticOverflow => ctor::ARITHMETIC_OVERFLOW,
            Fault::OutOfRange => ctor::OUT_OF_RANGE,
            Fault::NotFinite => ctor::NOT_FINITE,
            Fault::NoSuchDate => ctor::NO_SUCH_DATE,
            Fault::UnknownZone => ctor::UNKNOWN_ZONE,
            Fault::InvalidText => ctor::INVALID_TEXT,
            Fault::InvalidSpan => ctor::INVALID_SPAN,
            Fault::NegativeCount => ctor::NEGATIVE_COUNT,
            Fault::NoSuchRow => ctor::NO_SUCH_ROW,
            Fault::FunctionFailed => ctor::FUNCTION_FAILED,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Fault::DivisionByZero => "DivisionByZero",
            Fault::ArithmeticOverflow => "ArithmeticOverflow",
            Fault::OutOfRange => "OutOfRange",
            Fault::NotFinite => "NotFinite",
            Fault::NoSuchDate => "NoSuchDate",
            Fault::UnknownZone => "UnknownZone",
            Fault::InvalidText => "InvalidText",
            Fault::InvalidSpan => "InvalidSpan",
            Fault::NegativeCount => "NegativeCount",
            Fault::NoSuchRow => "NoSuchRow",
            Fault::FunctionFailed => "FunctionFailed",
        }
    }
}

/// The limit a statement ran past, as the prelude's `Limit` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// A time limit or deadline, in microseconds.
    Time {
        after: i64,
    },
    Memory {
        bytes: i64,
    },
    /// The fixpoint round limit.
    Rounds {
        rounds: i64,
    },
}

/// Why an evaluation produced no value.
#[derive(Clone, Debug, PartialEq)]
pub enum Abort {
    Fault(Fault),
    /// The statement ran past a limit, rejected with `StatementLimit`.
    Limit(Limit),
    /// The statement is rejected for this reason.
    Reject(Rejection),
    /// A form the interpreter does not evaluate yet.
    NotYet(String),
    /// The term or a value breaks the invariant this text names, one the checker guarantees.
    Internal(String),
}

impl From<PrintError> for Abort {
    fn from(e: PrintError) -> Abort {
        Abort::Internal(e.message)
    }
}

impl From<Fault> for Abort {
    fn from(f: Fault) -> Abort {
        Abort::Fault(f)
    }
}

pub type R<T> = Result<T, Abort>;

pub(crate) fn not_yet<T>(what: &str) -> R<T> {
    Err(Abort::NotYet(what.to_string()))
}

pub(crate) fn internal<T>(what: impl Into<String>) -> R<T> {
    Err(Abort::Internal(what.into()))
}

/// The transition a constraint body reads: the state before the statement and the rows it
/// inserted and deleted. The interpreter's database is the state after.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Change {
    pub prior: Database,
    pub inserted: Database,
    pub deleted: Database,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arena {
    Program,
    Query,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Env(Option<Rc<Frame>>);

#[derive(Debug)]
struct Frame {
    var: Var,
    value: Value,
    next: Env,
}

impl Drop for Frame {
    /// Drop the frames this one alone holds in a loop, in constant stack.
    fn drop(&mut self) {
        let mut next = self.next.0.take();
        while let Some(f) = next {
            next = match Rc::try_unwrap(f) {
                Ok(mut f) => f.next.0.take(),
                Err(_) => None,
            };
        }
    }
}

impl Env {
    pub(crate) fn bind(&self, var: Var, value: Value) -> Env {
        Env(Some(Rc::new(Frame {
            var,
            value,
            next: self.clone(),
        })))
    }

    fn get(&self, var: Var) -> &Value {
        let mut at = &self.0;
        while let Some(f) = at {
            if f.var == var {
                return &f.value;
            }
            at = &f.next.0;
        }
        panic!("variable {var:?} is free in a closed kernel term")
    }
}

/// Where a term lives: its arena, and the type arguments its type parameters stand for.
#[derive(Clone, Debug)]
pub(crate) struct Here {
    pub(crate) arena: Arena,
    pub(crate) targs: Rc<[Ty]>,
}

#[derive(Debug)]
pub struct Closure {
    here: Here,
    var: Var,
    body: Tm,
    env: Env,
}

/// An observer, with the elements the generators of a `for` bound before the one under way.
#[derive(Clone, Copy)]
pub(crate) struct Observer<'a> {
    observe: &'a dyn Observe,
    generators: &'a RefCell<Vec<Value>>,
}

/// Tells an observer that a parameter is bound.
type Bind = fn(&dyn Observe, &Terms, Var);

/// The reference interpreter over one database value.
#[derive(Debug)]
pub struct Interpreter<'a> {
    pub(crate) schema: &'a Committed,
    pub(crate) program: &'a Program,
    pub(crate) db: &'a Database,
    caller: Option<Value>,
    change: Option<&'a Change>,
    pub(crate) fix_limit: usize,
    files: Option<&'a dyn Files>,
    pub(crate) compiled: Rc<Compiled>,
}

impl<'a> Interpreter<'a> {
    pub fn new(schema: &'a Committed, program: &'a Program, db: &'a Database) -> Interpreter<'a> {
        Interpreter {
            schema,
            program,
            db,
            caller: None,
            change: None,
            fix_limit: 10_000,
            files: None,
            compiled: Rc::default(),
        }
    }

    /// Set the value `caller` denotes.
    pub fn with_caller(mut self, caller: Value) -> Self {
        self.caller = Some(caller);
        self
    }

    /// Set the transition that `inserted`, `deleted` and `prior` read; without one they read the
    /// empty change.
    pub fn with_change(mut self, change: &'a Change) -> Self {
        self.change = Some(change);
        self
    }

    /// Set the files a file scan reads; without them it reads the file system, a relative path
    /// against the working directory.
    pub fn with_files(mut self, files: &'a dyn Files) -> Self {
        self.files = Some(files);
        self
    }

    /// Returns the records of the files `path` names, in `format`, read at `row`.
    /// A file that cannot be read fails the scan with `BadInput` naming it at line 0.
    pub(crate) fn file_records(
        &self,
        format: FileFormat,
        path: &str,
        row: &Ty,
    ) -> R<Vec<Record<Value>>> {
        let read = match self.files {
            Some(files) => adtb_file::records(self.schema, files, format, path, row),
            None => adtb_file::records(self.schema, &Disk::default(), format, path, row),
        };
        read.map_err(|e| match e {
            adtb_file::Error::Unreadable { source, detail } => Abort::Reject(Rejection::BadInput {
                source,
                line: 0,
                detail,
            }),
            adtb_file::Error::NotYet(what) => Abort::NotYet(what.to_string()),
        })
    }

    /// Set how many steps a `fix` may take before the statement is rejected for its limit.
    pub fn with_fix_limit(mut self, steps: usize) -> Self {
        self.fix_limit = steps;
        self
    }

    /// Evaluate term `t` of `terms` with each variable of `params` bound to its value.
    pub fn eval(&self, terms: &Terms, t: Tm, params: &[(Var, Value)]) -> R<Value> {
        let run = Run {
            it: self,
            query: terms,
            stmt: None,
            observer: None,
        };
        let env = params
            .iter()
            .fold(Env::default(), |e, (v, x)| e.bind(*v, x.clone()));
        run.eval(&run.here(Arena::Query), t, &env)
    }

    /// Evaluate term `t`, a function of the arguments, and apply it to `args` in order, or to
    /// `()` when there are none.
    pub fn apply(&self, terms: &Terms, t: Tm, args: Vec<Value>) -> R<Value> {
        let run = Run {
            it: self,
            query: terms,
            stmt: None,
            observer: None,
        };
        let f = run.eval(&run.here(Arena::Query), t, &Env::default())?;
        run.apply_all(f, args)
    }

    /// Apply term `t` to `args` as [`Interpreter::apply`] does, telling `observer` each step.
    pub fn apply_observed(
        &self,
        terms: &Terms,
        t: Tm,
        args: Vec<Value>,
        observer: &dyn Observe,
    ) -> R<Value> {
        let generators = RefCell::default();
        let run = Run {
            it: self,
            query: terms,
            stmt: None,
            observer: Some(Observer {
                observe: observer,
                generators: &generators,
            }),
        };
        let f = run.eval(&run.here(Arena::Query), t, &Env::default())?;
        run.apply_all(f, args)
    }

    pub fn call(&self, f: FnId, args: Vec<Value>) -> R<Value> {
        let run = Run {
            it: self,
            query: self.program.terms(),
            stmt: None,
            observer: None,
        };
        run.call(f, Rc::from(Vec::new()), args)
    }

    /// Returns the prelude `Fault` constructor value of `f`.
    pub fn fault_value(&self, f: Fault) -> Value {
        Value::Ctor(f.ctor(), Vec::new())
    }

    pub(crate) fn is_span(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Data { def, .. } if *def == self.schema.prelude().span())
    }

    /// Returns the key of `row`, a row of `rel` or a record of its several key fields.
    pub fn key_of(&self, rel: RelId, row: &Value) -> Value {
        let r = self.schema.relation(rel);
        let field = |f: &str| {
            row.field(f)
                .unwrap_or_else(|| panic!("a row of `{}` has its key field `{f}`", r.name))
                .clone()
        };
        match r.key.as_slice() {
            [f] if self.schema.self_key(rel, f) => field(f),
            [f] => Value::key(field(f)),
            fs => Value::key(Value::Record(
                fs.iter().map(|f| (f.clone(), field(f))).collect(),
            )),
        }
    }

    fn ctors(&self, rel: RelId, set: &Option<CtorSet>) -> CtorSet {
        match set {
            Some(s) => s.clone(),
            None => {
                let n = self
                    .schema
                    .ty(self.schema.relation(rel).elem_def)
                    .ctors()
                    .len();
                (0..n as u32).collect()
            }
        }
    }

    pub(crate) fn rows(&self, db: &Database, rel: RelId, set: &Option<CtorSet>) -> BTreeSet<Value> {
        let mut out = BTreeSet::new();
        for c in self.ctors(rel, set) {
            if let Some(rs) = db.get(&(rel, c)) {
                out.extend(rs.iter().cloned());
            }
        }
        out
    }

    /// The field names of constructor `c` of a declared sum, header fields first, each in
    /// declaration order.
    pub(crate) fn field_order(&self, ty: &Ty, c: u32) -> Option<Vec<String>> {
        let Ty::Data { def, .. } = ty else {
            return None;
        };
        let TypeDefKind::Sum { header, ctors, .. } = &self.schema.ty(*def).kind else {
            return None;
        };
        let own = &ctors.get(c as usize)?.fields;
        Some(header.iter().chain(own).map(|f| f.name.clone()).collect())
    }
}

pub(crate) struct Run<'r, 'a> {
    pub(crate) it: &'r Interpreter<'a>,
    pub(crate) query: &'r Terms,
    pub(crate) stmt: Option<&'r Stmt>,
    observer: Option<Observer<'r>>,
}

impl<'r, 'a> Run<'r, 'a> {
    /// Returns a run of `query` by `it`, inside statement `stmt` when there is one, with no
    /// observer.
    pub(crate) fn new(it: &'r Interpreter<'a>, query: &'r Terms, stmt: Option<&'r Stmt>) -> Self {
        Run {
            it,
            query,
            stmt,
            observer: None,
        }
    }
}

fn int(v: &Value) -> R<i64> {
    match v {
        Value::Int(i) => Ok(*i),
        other => internal(format!("expected an integer, found {other:?}")),
    }
}

pub(crate) fn bool_of(v: &Value) -> R<bool> {
    match v.as_bool() {
        Some(b) => Ok(b),
        None => internal(format!("expected a Bool, found {v:?}")),
    }
}

pub(crate) fn into_set(v: Value) -> R<BTreeSet<Value>> {
    match v {
        Value::Set(s) => Ok(s),
        other => internal(format!("expected a set, found {other:?}")),
    }
}

/// Returns the variable and body of the arm of a `Case` that the scrutinee's value takes.
pub(crate) fn case_arm(arms: &[CaseArm<Tm>], v: &Value) -> R<(Var, Tm)> {
    let Some(c) = v.tag() else {
        return internal(format!("a case scrutinee is a constructor value: {v:?}"));
    };
    match arms.iter().find(|a| a.ctor == c) {
        Some(CaseArm { var: x, body, .. }) => Ok((*x, *body)),
        None => internal(format!("a case names constructor {c} of its scrutinee")),
    }
}

/// Returns the ordering values the cursor `after` holds, one for each of `keys` keys, or `None` for
/// the cursor `None`.
fn cursor(after: Value, keys: usize) -> R<Option<Vec<Value>>> {
    match after {
        Value::Ctor(ctor::NONE, _) => Ok(None),
        Value::Ctor(ctor::SOME, mut fs) => {
            let Some((_, v)) = fs.pop() else {
                return internal("`Some` has a value");
            };
            Ok(Some(match (keys, v) {
                (1, v) => vec![v],
                (_, Value::Record(fs)) => fs.into_iter().map(|(_, v)| v).collect(),
                (_, v) => {
                    return internal(format!("a compound cursor is a record, found {v:?}"));
                }
            }))
        }
        v => internal(format!("a cursor is an `Option`, found {v:?}")),
    }
}

/// Compare two lists of ordering values, each key ascending unless its flag says descending.
fn cmp_keys(a: &[Value], b: &[Value], desc: &[bool]) -> Ordering {
    for ((x, y), d) in a.iter().zip(b).zip(desc) {
        let o = x.cmp(y);
        let o = if *d { o.reverse() } else { o };
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

impl Run<'_, '_> {
    pub(crate) fn here(&self, arena: Arena) -> Here {
        Here {
            arena,
            targs: Rc::from(Vec::new()),
        }
    }

    pub(crate) fn terms(&self, a: Arena) -> &Terms {
        match a {
            Arena::Program => self.it.program.terms(),
            Arena::Query => self.query,
        }
    }

    pub(crate) fn ty(&self, h: &Here, t: Tm) -> Ty {
        let ty = self.terms(h.arena).ty(t);
        if h.targs.is_empty() {
            ty.clone()
        } else {
            ty.subst(&h.targs)
        }
    }

    pub(crate) fn set(&self, h: &Here, t: Tm, env: &Env) -> R<BTreeSet<Value>> {
        into_set(self.eval(h, t, env)?)
    }

    fn eval_all(&self, h: &Here, ts: &[Tm], env: &Env) -> R<Vec<Value>> {
        ts.iter().map(|t| self.eval(h, *t, env)).collect()
    }

    pub(crate) fn apply(&self, f: Value, arg: Value) -> R<Value> {
        let Value::Fn(c) = f else {
            return internal(format!("applied a value that is not a function: {f:?}"));
        };
        self.eval(&c.here, c.body, &c.env.bind(c.var, arg))
    }

    fn apply_all(&self, f: Value, args: Vec<Value>) -> R<Value> {
        if args.is_empty() {
            return self.apply(f, Value::unit());
        }
        args.into_iter().try_fold(f, |g, a| self.apply(g, a))
    }

    /// Fold the inputs `ms` of user-defined aggregate `i` from its `init` with its `step`, then
    /// finish the state; `None` over no input when `ty`, the result type, is an `Option` of the
    /// declared result.
    fn user_aggregate(&self, i: u32, ms: Vec<Value>, nonempty: bool) -> R<Value> {
        let parts = self.it.program.aggregates()[i as usize].expect("a checked aggregate");
        if ms.is_empty() && !nonempty {
            return Ok(Value::none());
        }
        let h = Here {
            arena: Arena::Program,
            targs: Rc::from(Vec::new()),
        };
        let mut state = self.eval(&h, parts.init, &Env::default())?;
        let step = self.eval(&h, parts.step, &Env::default())?;
        let accumulator: Bind = |o, terms, v| o.accumulator(terms, v);
        for m in ms {
            state = self.apply_each(step.clone(), vec![state, m], accumulator)?;
        }
        let finish = self.eval(&h, parts.finish, &Env::default())?;
        let v = self.apply_each(finish, vec![state], accumulator)?;
        Ok(if nonempty { v } else { Value::some(v) })
    }

    fn call(&self, f: FnId, targs: Rc<[Ty]>, args: Vec<Value>) -> R<Value> {
        let Some(tm) = self.it.program.functions()[f.0 as usize] else {
            return not_yet(&format!(
                "`{}` is a Wasm or host function",
                self.it.schema.function(f).name
            ));
        };
        let h = Here {
            arena: Arena::Program,
            targs,
        };
        let g = self.eval(&h, tm, &Env::default())?;
        if args.is_empty() {
            return self.apply(g, Value::unit());
        }
        self.apply_each(g, args, |o, terms, v| o.parameter(terms, v))
    }

    /// Apply `f` to each of `args` in turn, telling the observer each parameter bound by `bind`.
    fn apply_each(&self, f: Value, args: Vec<Value>, bind: Bind) -> R<Value> {
        args.into_iter().try_fold(f, |g, a| {
            if let Value::Fn(c) = &g {
                self.note(|o| bind(o, self.terms(c.here.arena), c.var));
            }
            self.apply(g, a)
        })
    }

    /// Returns the set `for` term `t` yields under `env`, telling `observer` each step. Unless its
    /// body is a `for`, tell it that it merged rows when two iterations yield and one yields an
    /// element other than each its generators bound: its own and those of the `for`s it is the
    /// body of, each the body of the one before.
    fn for_observed(&self, h: &Here, t: Tm, env: &Env, observer: Observer) -> R<Value> {
        let Kind::For(x, src, body) = self.terms(h.arena).kind(t) else {
            return internal("an observed `for` is a `for`");
        };
        let outer = observer.generators.take();
        let source = self.set(h, *src, env)?;
        self.note(|o| o.bound(self.terms(h.arena), *x));
        let nested = self.terms(h.arena).kind(*body).is_for();
        let (mut out, mut other, mut yielding) = (BTreeSet::new(), false, 0);
        for v in source {
            if nested {
                let mut bound = outer.clone();
                bound.push(v.clone());
                *observer.generators.borrow_mut() = bound;
            }
            let ys = self.set(h, *body, &env.bind(*x, v.clone()))?;
            other |= !nested && ys.iter().any(|y| *y != v && !outer.contains(y));
            yielding += usize::from(!ys.is_empty());
            out.extend(ys);
        }
        if other && yielding > 1 {
            let merged: Vec<Value> = out.iter().cloned().collect();
            self.note(|o| o.whole(&self.ty(h, t), Whole::Select, &merged));
        }
        Ok(Value::Set(out))
    }

    /// Tell the observer, when there is one, what `note` tells it.
    fn note(&self, note: impl FnOnce(&dyn Observe)) {
        if let Some(o) = self.observer {
            note(o.observe);
        }
    }

    /// Returns the value of term `t` under `env`. Follow the taken branch of each `case`, `if`
    /// and `let` in a loop: the stack grows only with the nesting of other terms. Tell the
    /// observer of the term the loop ends at, other than `t`, that its evaluation begins and ends
    /// within that of `t`.
    pub(crate) fn eval(&self, h: &Here, t: Tm, env: &Env) -> R<Value> {
        let terms = self.terms(h.arena);
        let root = t;
        self.note(|o| o.enter(terms, root));
        let (mut t, mut env) = (t, env.clone());
        let v = loop {
            t = match terms.kind(t).form() {
                Form::Case(scrutinee, arms) => {
                    let v = match self.eval(h, scrutinee, &env) {
                        Ok(v) => v,
                        Err(e) => break Err(e),
                    };
                    self.note(|o| o.chose(terms, t));
                    let (x, body) = match case_arm(arms, &v) {
                        Ok(a) => a,
                        Err(e) => break Err(e),
                    };
                    self.note(|o| o.bound(terms, x));
                    env = env.bind(x, v);
                    body
                }
                Form::If(c, a, b) => {
                    let v = match self.eval(h, c, &env) {
                        Ok(v) => v,
                        Err(e) => break Err(e),
                    };
                    self.note(|o| o.chose(terms, t));
                    match bool_of(&v) {
                        Ok(true) => a,
                        Ok(false) => b,
                        Err(e) => break Err(e),
                    }
                }
                Form::Let(x, e, b) => {
                    let v = match self.eval(h, e, &env) {
                        Ok(v) => v,
                        Err(e) => break Err(e),
                    };
                    self.note(|o| o.bound(terms, x));
                    env = env.bind(x, v);
                    b
                }
                Form::Empty
                | Form::One(_)
                | Form::Union(..)
                | Form::For(..)
                | Form::LetBang(..)
                | Form::Block(..)
                | Form::Whole => {
                    if t == root {
                        break self.step(h, t, &env);
                    }
                    self.note(|o| o.enter(terms, t));
                    let v = self.step(h, t, &env);
                    self.note(|o| o.leave(terms, t));
                    break v;
                }
            };
        };
        self.note(|o| o.leave(terms, root));
        v
    }

    /// Tell the observer each operand of `args`, of values `vs`, it looks at whole.
    fn operands(&self, h: &Here, args: &[Tm], vs: &[Value]) {
        for (a, v) in args.iter().zip(vs) {
            self.note(|o| o.whole(&self.ty(h, *a), Whole::Operand, std::slice::from_ref(v)));
        }
    }

    fn step(&self, h: &Here, t: Tm, env: &Env) -> R<Value> {
        let terms = self.terms(h.arena);
        let it = self.it;
        match terms.kind(t) {
            Kind::Var(v) => Ok(env.get(*v).clone()),
            Kind::Const(c) => constant(c, &self.ty(h, t)),
            Kind::Prim(p, args) => {
                let vs = self.eval_all(h, args, env)?;
                self.operands(h, args, &vs);
                let tys: Vec<Ty> = args.iter().map(|a| self.ty(h, *a)).collect();
                prim::apply(it, p.clone(), vs, &self.ty(h, t), &tys)
            }
            Kind::Record(fs) => Ok(Value::Record(self.fields(h, fs, env)?)),
            Kind::Field(x, name) => {
                let v = self.eval(h, *x, env)?;
                self.note(|o| o.field(terms, t, &self.ty(h, *x), &v));
                match v.field(name) {
                    Some(f) => Ok(f.clone()),
                    None => internal(format!("{v:?} has no field `{name}`")),
                }
            }
            Kind::Ctor { ctor, fields } => self.ctor(h, *ctor, fields, &self.ty(h, t), env),
            Kind::Case { .. } | Kind::If(..) | Kind::Let(..) => self.eval(h, t, env),
            Kind::Lam(x, b) => Ok(Value::Fn(Rc::new(Closure {
                here: h.clone(),
                var: *x,
                body: *b,
                env: env.clone(),
            }))),
            Kind::App(f, a) => {
                let g = self.eval(h, *f, env)?;
                let x = self.eval(h, *a, env)?;
                if let Value::Fn(c) = &g {
                    self.note(|o| o.bound(self.terms(c.here.arena), c.var));
                }
                self.apply(g, x)
            }
            Kind::Call {
                func,
                type_args,
                args,
                ..
            } => {
                let mut vs = Vec::with_capacity(args.len());
                for a in args {
                    vs.push(self.eval(h, *a, env)?);
                    self.note(|o| o.argument());
                }
                let targs: Vec<Ty> = type_args.iter().map(|a| a.subst(&h.targs)).collect();
                self.call(*func, Rc::from(targs), vs)
            }
            Kind::Caller => match &it.caller {
                Some(c) => Ok(c.clone()),
                None => not_yet("`caller` with no caller given"),
            },
            Kind::Key(x) => self.key(h, *x, &self.ty(h, t), env),
            Kind::KeyOf(rel, x) => {
                let v = self.eval(h, *x, env)?;
                match it.schema.relation(*rel).key.as_slice() {
                    [_] => Ok(Value::key(v)),
                    _ => Ok(it.key_of(*rel, &v)),
                }
            }
            Kind::Deref { key, .. } => self.deref(h, *key, &self.ty(h, t), env),
            Kind::Tag(x) => {
                let v = self.eval(h, *x, env)?;
                let Some(c) = v.tag() else {
                    return internal("`tag` takes a constructor value");
                };
                Ok(Value::Ctor(c, Vec::new()))
            }
            Kind::Try(x) => match self.eval(h, *x, env) {
                Ok(v) => Ok(Value::Ctor(ctor::OK, vec![("value".into(), v)])),
                Err(Abort::Fault(f)) => Ok(Value::Ctor(
                    ctor::ERR,
                    vec![("error".into(), it.fault_value(f))],
                )),
                Err(other) => Err(other),
            },
            Kind::Rel(r, s) => Ok(Value::Set(it.rows(it.db, *r, s))),
            Kind::Transition(tr, r, s) => Ok(self.transition(*tr, *r, s)),
            Kind::Restrict(x, s) => self.restrict(h, *x, s, env),
            Kind::EmptySet => Ok(Value::Set(BTreeSet::new())),
            Kind::Singleton(x) => Ok(Value::set([self.eval(h, *x, env)?])),
            Kind::Union(a, b) => self.union(h, *a, *b, &self.ty(h, t), env),
            Kind::For(x, src, body) => match self.observer {
                Some(o) => self.for_observed(h, t, env, o),
                None => self.flat_map(h, *x, *src, *body, env),
            },
            Kind::IsEmpty(x) => Ok(Value::bool(self.set(h, *x, env)?.is_empty())),
            Kind::Exists(x) => Ok(Value::bool(!self.set(h, *x, env)?.is_empty())),
            Kind::Agg { .. } => self.aggregate(h, t, env),
            Kind::Group { var, source, by } => self.group(h, *var, *source, *by, env),
            Kind::Top {
                count,
                keys,
                var,
                source,
            } => self.top(h, *count, keys, *var, *source, env),
            Kind::Present {
                var,
                source,
                keys,
                take,
                after,
            } => {
                let a = self.set(h, *source, env)?;
                let sorted = self.ordered(h, a, keys, *var, env)?;
                self.page(h, sorted, keys, *take, *after, env)
            }
            Kind::Fix(binds, body) => self.fix(h, binds, *body, env),
            Kind::At { .. } | Kind::AtApart { .. } => {
                not_yet("`at` reads history, and this database value has none")
            }
            Kind::Unreachable => internal(
                "evaluation reached a position that exhaustiveness or a dominating test excludes",
            ),
            Kind::Placeholder { .. } => {
                internal("a placeholder occurs only in a statement the engine rewrote")
            }
            Kind::Fresh(g, r) => {
                let stmt = self
                    .stmt
                    .expect("`fresh` occurs only in the fills of a statement's writes");
                Ok(stmt.draw(*g, *r, &self.ty(h, t)))
            }
            Kind::Only(x) => {
                let mut s = self.set(h, *x, env)?.into_iter();
                match s.next() {
                    Some(v) => Ok(v),
                    None => internal("`only` takes a set of one element"),
                }
            }
            Kind::Reject(m) => self.reject(h, *m, env),
            Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {
                internal("a write or block is evaluated by `Interpreter::run`, never as a query")
            }
        }
    }

    /// Returns the value of each of `fs`, evaluated in the order given.
    fn fields(&self, h: &Here, fs: &[(String, Tm)], env: &Env) -> R<Vec<(String, Value)>> {
        let mut out = Vec::new();
        for (n, x) in fs {
            out.push((n.clone(), self.eval(h, *x, env)?));
        }
        Ok(out)
    }

    /// Returns the key, of type `ty`, of row `x`.
    fn key(&self, h: &Here, x: Tm, ty: &Ty, env: &Env) -> R<Value> {
        let row = self.eval(h, x, env)?;
        let Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } = ty
        else {
            return internal("`key` has a key type");
        };
        Ok(self.it.key_of(*rel, &row))
    }

    /// Returns the elements of `x` whose constructor `s` holds.
    fn restrict(&self, h: &Here, x: Tm, s: &CtorSet, env: &Env) -> R<Value> {
        let a = self.set(h, x, env)?;
        Ok(Value::Set(
            a.into_iter()
                .filter(|v| v.tag().is_some_and(|c| s.contains(&c)))
                .collect(),
        ))
    }

    /// Returns the union of the sets `body` is at each `x` of `src`.
    fn flat_map(&self, h: &Here, x: Var, src: Tm, body: Tm, env: &Env) -> R<Value> {
        let mut out = BTreeSet::new();
        for v in self.set(h, src, env)? {
            out.extend(self.set(h, body, &env.bind(x, v))?);
        }
        Ok(Value::Set(out))
    }

    /// Fail with the rejection of the input that the text `m` details.
    fn reject(&self, h: &Here, m: Tm, env: &Env) -> R<Value> {
        let Value::Text(detail) = self.eval(h, m, env)? else {
            return internal("`reject` takes a Text");
        };
        Err(Abort::Reject(Rejection::BadInput {
            source: String::new(),
            line: 0,
            detail,
        }))
    }

    /// Returns the union, of type `ty`, of `a` and `b`.
    fn union(&self, h: &Here, a: Tm, b: Tm, ty: &Ty, env: &Env) -> R<Value> {
        let mut x = self.set(h, a, env)?;
        let y = self.set(h, b, env)?;
        if !x.is_empty() && !y.is_empty() {
            let merged: Vec<Value> = x.iter().chain(&y).cloned().collect();
            self.note(|o| o.whole(ty, Whole::Union, &merged));
        }
        x.extend(y);
        Ok(Value::Set(x))
    }

    /// Returns the first `count` elements of `source` in the order of `keys`.
    fn top(
        &self,
        h: &Here,
        count: Tm,
        keys: &[(Tm, bool)],
        var: Var,
        source: Tm,
        env: &Env,
    ) -> R<Value> {
        let c = int(&self.eval(h, count, env)?)?;
        let a = self.set(h, source, env)?;
        let sorted = self.ordered(h, a, keys, var, env)?;
        if c < 0 {
            return Err(Fault::NegativeCount.into());
        }
        Ok(Value::set(
            sorted.into_iter().take(c as usize).map(|(_, v)| v),
        ))
    }

    /// Returns, as a list, the first `take` elements of `sorted` past the cursor `after`.
    fn page(
        &self,
        h: &Here,
        sorted: Vec<(Vec<Value>, Value)>,
        keys: &[(Tm, bool)],
        take: Option<Tm>,
        after: Option<Tm>,
        env: &Env,
    ) -> R<Value> {
        let take = match take {
            Some(n) => Some(int(&self.eval(h, n, env)?)?),
            None => None,
        };
        let cursor = match after {
            Some(c) => cursor(self.eval(h, c, env)?, keys.len())?,
            None => None,
        };
        if take.is_some_and(|n| n < 0) {
            return Err(Fault::NegativeCount.into());
        }
        let desc: Vec<bool> = keys.iter().map(|(_, d)| *d).collect();
        let rest = sorted.into_iter().filter(|(k, _)| match &cursor {
            Some(c) => cmp_keys(c, k, &desc) == Ordering::Less,
            None => true,
        });
        let n = take.map_or(usize::MAX, |n| n as usize);
        Ok(Value::List(rest.take(n).map(|(_, v)| v).collect()))
    }

    /// Returns constructor `ctor` of `ty` with `fields`, evaluated in the order given and held in
    /// the order declared.
    fn ctor(&self, h: &Here, ctor: u32, fields: &[(String, Tm)], ty: &Ty, env: &Env) -> R<Value> {
        let filled = |(_, f): &&(String, Tm)| self.terms(h.arena).kind(*f).is_fresh();
        let formed = self.stmt.map(|s| &s.formed);
        if let Some(formed) = formed.filter(|f| f.borrow().is_some())
            && fields.iter().any(|f| filled(&f))
        {
            let (drawn, record): (Vec<_>, Vec<_>) =
                fields.iter().cloned().partition(|f| filled(&f));
            let key = (ctor, self.fields(h, &record, env)?);
            let had = |rows: &Option<Formed>| rows.as_ref().and_then(|r| r.get(&key).cloned());
            if let Some(row) = had(&formed.borrow()) {
                return Ok(row);
            }
            let mut given = key.1.clone();
            given.extend(self.fields(h, &drawn, env)?);
            let row = self.ordered_fields(ctor, given, ty)?;
            if let Some(rows) = &mut *formed.borrow_mut() {
                rows.insert(key, row.clone());
            }
            return Ok(row);
        }
        let given = self.fields(h, fields, env)?;
        self.ordered_fields(ctor, given, ty)
    }

    /// Returns constructor `ctor` of `ty` with the fields `given`, in the order it declares them.
    fn ordered_fields(&self, ctor: u32, mut given: Vec<(String, Value)>, ty: &Ty) -> R<Value> {
        let given = match self.it.field_order(ty, ctor) {
            Some(order) => order
                .into_iter()
                .map(|n| {
                    let Some(i) = given.iter().position(|(g, _)| *g == n) else {
                        return internal(format!("constructor field `{n}` is given"));
                    };
                    Ok(given.swap_remove(i))
                })
                .collect::<R<_>>()?,
            None => given,
        };
        Ok(Value::Ctor(ctor, given))
    }

    /// Returns the row `key` is the key of, among the constructors `ty` admits.
    fn deref(&self, h: &Here, key: Tm, ty: &Ty, env: &Env) -> R<Value> {
        let k = self.eval(h, key, env)?;
        let Ty::Key {
            rel: RelRef::Declared(rel),
            ctors,
        } = self.ty(h, key)
        else {
            return internal("`deref` follows a key");
        };
        let ctors = match ty {
            Ty::Data { ctors: Some(s), .. } => Some(s.clone()),
            _ => ctors.committed().cloned(),
        };
        let it = self.it;
        it.rows(it.db, rel, &ctors)
            .into_iter()
            .find(|row| it.key_of(rel, row) == k)
            .ok_or(Abort::Fault(Fault::NoSuchRow))
    }

    /// Returns the rows of constructors `s` of `r` that the statement inserted or deleted, or that
    /// stood before it.
    fn transition(&self, tr: Transition, r: RelId, s: &Option<CtorSet>) -> Value {
        let empty = Database::new();
        let db = match (tr, self.it.change) {
            (Transition::Prior, None) => self.it.db,
            (Transition::Prior, Some(c)) => &c.prior,
            (Transition::Inserted, Some(c)) => &c.inserted,
            (Transition::Deleted, Some(c)) => &c.deleted,
            (_, None) => &empty,
        };
        Value::Set(self.it.rows(db, r, s))
    }

    /// Returns aggregate `t`: its operator over its body at each element of its source.
    fn aggregate(&self, h: &Here, t: Tm, env: &Env) -> R<Value> {
        let Kind::Agg {
            op,
            nonempty,
            var,
            source,
            body,
        } = *self.terms(h.arena).kind(t)
        else {
            return internal("an aggregate's value is of an aggregate");
        };
        let a = self.set(h, source, env)?;
        self.note(|o| o.bound(self.terms(h.arena), var));
        let mut ms = Vec::with_capacity(a.len());
        for v in a {
            ms.push(self.eval(h, body, &env.bind(var, v))?);
            self.note(|o| o.argument());
        }
        if matches!(op, Agg::Min | Agg::Max) && ms.len() > 1 {
            self.note(|o| o.whole(&self.ty(h, body), Whole::Compared, &ms));
        }
        match op {
            Agg::User(i) => self.user_aggregate(i, ms, nonempty),
            _ => aggregate(op, ms, &self.ty(h, t), nonempty),
        }
    }

    /// Returns the elements of `source` in one record for each value `by` takes at them.
    fn group(&self, h: &Here, var: Var, source: Tm, by: Tm, env: &Env) -> R<Value> {
        let mut groups: BTreeMap<Value, BTreeSet<Value>> = BTreeMap::new();
        let a = self.set(h, source, env)?;
        self.note(|o| o.bound(self.terms(h.arena), var));
        let compared = a.len() > 1;
        for v in a {
            let k = self.eval(h, by, &env.bind(var, v.clone()))?;
            groups.entry(k).or_default().insert(v);
        }
        if compared {
            let keys: Vec<Value> = groups.keys().cloned().collect();
            self.note(|o| o.whole(&self.ty(h, by), Whole::Compared, &keys));
        }
        Ok(Value::set(groups.into_iter().map(|(k, rows)| {
            Value::Record(vec![("key".into(), k), ("rows".into(), Value::Set(rows))])
        })))
    }

    /// Returns `body` with the variables of `binds` at their least fixpoint, or the limit the
    /// rounds passed.
    fn fix(&self, h: &Here, binds: &[(Var, Tm)], body: Tm, env: &Env) -> R<Value> {
        let mut cur: Vec<Value> = binds.iter().map(|_| Value::Set(BTreeSet::new())).collect();
        let mut steps = 0;
        loop {
            let inner = binds
                .iter()
                .zip(&cur)
                .fold(env.clone(), |e, ((x, _), s)| e.bind(*x, s.clone()));
            let next: Vec<Value> = binds
                .iter()
                .map(|(x, q)| {
                    let v = self.eval(h, *q, &inner);
                    self.note(|o| o.bound(self.terms(h.arena), *x));
                    v
                })
                .collect::<R<_>>()?;
            for ((_, q), v) in binds.iter().zip(&next) {
                self.note(|o| {
                    o.whole(&self.ty(h, *q), Whole::Compared, std::slice::from_ref(v));
                });
            }
            if next == cur {
                return self.eval(h, body, &inner);
            }
            steps += 1;
            if steps > self.it.fix_limit {
                return Err(Abort::Limit(Limit::Rounds {
                    rounds: self.it.fix_limit as i64,
                }));
            }
            cur = next;
        }
    }

    /// Returns the elements of `a` with their ordering values, sorted by them.
    fn ordered(
        &self,
        h: &Here,
        a: BTreeSet<Value>,
        keys: &[(Tm, bool)],
        var: Var,
        env: &Env,
    ) -> R<Vec<(Vec<Value>, Value)>> {
        self.note(|o| o.bound(self.terms(h.arena), var));
        let compared = a.len() > 1;
        let mut out = Vec::with_capacity(a.len());
        for v in a {
            let inner = env.bind(var, v.clone());
            let ks = keys
                .iter()
                .map(|(k, _)| self.eval(h, *k, &inner))
                .collect::<R<Vec<_>>>()?;
            out.push((ks, v));
        }
        if compared {
            for (i, (k, _)) in keys.iter().enumerate() {
                let vs: Vec<Value> = out.iter().map(|(ks, _)| ks[i].clone()).collect();
                self.note(|o| o.whole(&self.ty(h, *k), Whole::Compared, &vs));
            }
        }
        let desc: Vec<bool> = keys.iter().map(|(_, d)| *d).collect();
        out.sort_by(|a, b| cmp_keys(&a.0, &b.0, &desc));
        Ok(out)
    }
}

fn constant(c: &Const, ty: &Ty) -> R<Value> {
    Ok(match (c, ty) {
        (Const::Int(i), Ty::Base(Base::Decimal(s))) => {
            let d = i
                .checked_mul(10i128.pow(u32::from(*s)))
                .filter(|d| d.unsigned_abs() < 10u128.pow(38))
                .ok_or(Abort::Fault(Fault::ArithmeticOverflow))?;
            Value::Decimal(d, *s)
        }
        (Const::Int(i), Ty::Base(Base::F32)) => Value::F32(*i as f32),
        (Const::Int(i), Ty::Base(Base::F64)) => Value::F64(*i as f64),
        (Const::Int(i), Ty::Base(b)) => {
            Value::Int(in_range(*i, *b).ok_or(Abort::Fault(Fault::ArithmeticOverflow))?)
        }
        (Const::Int(i), t) => return internal(format!("integer constant {i} at {t:?}")),
        (Const::Decimal(d), Ty::Base(Base::Decimal(s))) => Value::Decimal(*d, *s),
        (Const::Decimal(d), t) => return internal(format!("decimal constant {d} at {t:?}")),
        (Const::Float(f), Ty::Base(Base::F32)) => Value::F32(canon32(*f as f32)),
        (Const::Float(f), _) => Value::F64(canon64(*f)),
        (Const::Text(s), _) => Value::Text(s.clone()),
        (Const::Duration(d), _) => Value::Duration(*d),
    })
}

/// Returns the value at type `ty` of an aggregate over the body values of its bindings, wrapped
/// in an `Option` when a semigroup aggregate's range is not `nonempty`.
fn aggregate(op: Agg, ms: Vec<Value>, ty: &Ty, nonempty: bool) -> R<Value> {
    let wrap = |v: Value| if nonempty { v } else { Value::some(v) };
    match op {
        Agg::Count => Ok(Value::Int(ms.len() as i64)),
        Agg::Sum => sum(ms, ty),
        Agg::Min | Agg::Max => {
            let m = if op == Agg::Min {
                ms.into_iter().min()
            } else {
                ms.into_iter().max()
            };
            match m {
                Some(v) => Ok(wrap(v)),
                None if nonempty => internal("an aggregate over a nonempty range saw no binding"),
                None => Ok(Value::none()),
            }
        }
        Agg::Avg => {
            if ms.is_empty() {
                if nonempty {
                    return internal("an aggregate over a nonempty range saw no binding");
                }
                return Ok(Value::none());
            }
            let n = ms.len();
            let v = match &ms[0] {
                Value::F32(_) => {
                    let s = ms.iter().try_fold(0f32, |a, m| match m {
                        Value::F32(x) => Ok(a + x),
                        _ => internal("`avg` over F32"),
                    })?;
                    Value::F32(canon32(s / n as f32))
                }
                _ => {
                    let s = ms.iter().try_fold(0f64, |a, m| match m {
                        Value::F64(x) => Ok(a + x),
                        _ => internal("`avg` over F64"),
                    })?;
                    Value::F64(canon64(s / n as f64))
                }
            };
            Ok(wrap(v))
        }
        Agg::User(_) => unreachable!("a user-defined aggregate folds with its own terms"),
    }
}

fn sum(ms: Vec<Value>, ty: &Ty) -> R<Value> {
    match ty {
        Ty::Base(b @ (Base::I8 | Base::I16 | Base::I32 | Base::I64)) => {
            let total = ms.iter().try_fold(Big::zero(), |a, m| {
                Ok::<_, Abort>(a.add(&Big::from_i128(i128::from(int(m)?))))
            })?;
            total
                .to_i128()
                .and_then(|v| in_range(v, *b))
                .map(Value::Int)
                .ok_or(Abort::Fault(Fault::ArithmeticOverflow))
        }
        Ty::Base(Base::Decimal(s)) => {
            let total = ms.iter().try_fold(Big::zero(), |a, m| match m {
                Value::Decimal(d, t) if t == s => Ok(a.add(&Big::from_i128(*d))),
                other => internal(format!("`sum` at Decimal {s} over {other:?}")),
            })?;
            digits38(&total)
                .map(|d| Value::Decimal(d, *s))
                .ok_or(Abort::Fault(Fault::ArithmeticOverflow))
        }
        Ty::Base(Base::F32) => {
            let s = ms.iter().try_fold(0f32, |a, m| match m {
                Value::F32(x) => Ok(a + x),
                _ => internal("`sum` over F32"),
            })?;
            Ok(Value::F32(canon32(s)))
        }
        Ty::Base(Base::F64) => {
            let s = ms.iter().try_fold(0f64, |a, m| match m {
                Value::F64(x) => Ok(a + x),
                _ => internal("`sum` over F64"),
            })?;
            Ok(Value::F64(canon64(s)))
        }
        t => internal(format!("`sum` at {t:?}")),
    }
}
