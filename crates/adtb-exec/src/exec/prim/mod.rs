use std::cmp::Ordering;
use std::sync::Arc;

use adtb_lang::kernel::Prim;
use adtb_lang::pattern::Pattern;
use adtb_lang::schema::Schema;
use adtb_lang::textual::{self, Form};
use adtb_lang::types::{Base, Ty};

use super::types::{base, option_arg};
use super::value::Val;
use super::{Broken, Error, Fault};

mod named;
mod num;
mod number;
mod span;
mod syntax;
mod temporal;
mod text;

/// Returns the canonical printed form of `v`, a value of type `ty`.
pub fn print(schema: &Schema, ty: &Ty, v: &Val) -> Result<String, Error> {
    Ok(textual::print(v, &form(schema, ty)?)?)
}

fn form(schema: &Schema, ty: &Ty) -> Result<Form, Error> {
    let f = Form::of(schema, ty);
    if !f.has_syntax() {
        return unsupported(format!("the textual form of {}", schema.show_ty(ty)));
    }
    Ok(f)
}
mod time;

pub use time::zoned_offset;
pub(super) mod unicode;

use named::{named, unsupported_on};
pub(super) use number::{ConvertOp, DecOp, FloatOp, IntOp};
pub(super) use span::SpanOp;
pub(super) use temporal::{DurationOp, PeriodOp, PointOp, ZonedOp};
pub(super) use text::TextOp;
use unicode::{Case, Collator};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Width {
    I8,
    I16,
    I32,
    I64,
}

impl Width {
    fn of(b: Base) -> Option<Width> {
        Some(match b {
            Base::I8 => Width::I8,
            Base::I16 => Width::I16,
            Base::I32 => Width::I32,
            Base::I64 => Width::I64,
            _ => return None,
        })
    }

    fn fit(self, v: i128) -> Option<i64> {
        let b = match self {
            Width::I8 => Base::I8,
            Width::I16 => Base::I16,
            Width::I32 => Base::I32,
            Width::I64 => Base::I64,
        };
        b.fit_int(v)
    }

    /// Returns `v` as an integer value of this width, failing with `fault` past its range.
    fn int(self, v: i128, fault: Fault) -> Result<Val, Fault> {
        self.fit(v).map(Val::Int).ok_or(fault)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

/// A primitive operation, chosen for its operand types when the plan is compiled.
#[derive(Clone, Debug)]
pub(super) enum Op {
    Int(IntOp),
    Decimal(DecOp),
    Float(FloatOp),
    Convert(ConvertOp),
    Duration(DurationOp),
    Period(PeriodOp),
    Point(PointOp),
    Zoned(ZonedOp),
    Text(TextOp),
    Span(SpanOp),
    Eq,
    Ne,
    Cmp(Ordering, bool),
    /// The operation's value as `Some`, or `None` where it faults.
    Checked(Box<Op>),
    Same,
}

fn unsupported<T>(what: impl std::fmt::Display) -> Result<T, Error> {
    Err(Error::Unsupported(what.to_string()))
}

/// Choose the operation `p` performs on operands of types `args` with result type `ty`; `consts`
/// holds the value of each operand that is a literal.
///
/// Preconditions:
/// - The primitive's node satisfies its kind's typing rule.
pub(super) fn choose(
    schema: &Schema,
    p: Prim,
    args: &[Ty],
    consts: &[Option<Val>],
    ty: &Ty,
) -> Result<Op, Error> {
    let checked = matches!(
        p,
        Prim::CheckedAdd
            | Prim::CheckedSub
            | Prim::CheckedMul
            | Prim::CheckedDiv
            | Prim::CheckedRem
            | Prim::CheckedNeg
    );
    let result = if checked {
        option_arg(schema, ty).expect("a checked primitive returns an Option")
    } else {
        ty.clone()
    };
    let op = match arith(&p) {
        Some(a) => arith_op(schema, p, a, args, &result)?,
        None => other_op(schema, p, args, consts, ty)?,
    };
    Ok(if checked {
        Op::Checked(Box::new(op))
    } else {
        op
    })
}

fn arith(p: &Prim) -> Option<Arith> {
    match p {
        Prim::Add | Prim::CheckedAdd => Some(Arith::Add),
        Prim::Sub | Prim::CheckedSub => Some(Arith::Sub),
        Prim::Mul | Prim::CheckedMul => Some(Arith::Mul),
        Prim::Div | Prim::CheckedDiv => Some(Arith::Div),
        Prim::Rem | Prim::CheckedRem => Some(Arith::Rem),
        _ => None,
    }
}

fn arith_op(schema: &Schema, p: Prim, a: Arith, args: &[Ty], result: &Ty) -> Result<Op, Error> {
    let b = |t: &Ty| base(schema, t);
    let arg = |i: usize| args.get(i).and_then(b);
    Ok(match (arg(0), arg(1)) {
        (Some(x), _) if Width::of(x).is_some() => {
            let w = b(result).and_then(Width::of).ok_or(Broken::IntegerResult)?;
            Op::Int(IntOp::Arith(a, w))
        }
        (Some(Base::Decimal(s)), Some(Base::Decimal(t))) => match a {
            Arith::Add => Op::Decimal(DecOp::Add { s, t, sub: false }),
            Arith::Sub => Op::Decimal(DecOp::Add { s, t, sub: true }),
            Arith::Mul => Op::Decimal(DecOp::Mul),
            _ => return Err(unsupported_on(schema, p, args)),
        },
        (Some(Base::F32 | Base::F64), _) => Op::Float(FloatOp::Arith(a)),
        (Some(Base::Duration), Some(Base::Duration)) => match a {
            Arith::Add => Op::Duration(DurationOp::Add),
            Arith::Sub => Op::Duration(DurationOp::Sub),
            _ => return Err(unsupported_on(schema, p, args)),
        },
        (Some(Base::Duration), Some(_)) => match a {
            Arith::Mul => Op::Duration(DurationOp::Mul),
            Arith::Div => Op::Duration(DurationOp::Div),
            _ => return Err(unsupported_on(schema, p, args)),
        },
        (Some(Base::Period), Some(Base::Period)) => match a {
            Arith::Add => Op::Period(PeriodOp::Add),
            Arith::Sub => Op::Period(PeriodOp::Sub),
            _ => return Err(unsupported_on(schema, p, args)),
        },
        (Some(Base::Period), Some(_)) if a == Arith::Mul => Op::Period(PeriodOp::Mul),
        (Some(Base::Instant | Base::DateTime), Some(Base::Duration)) => match a {
            Arith::Add => Op::Point(PointOp::Shift { sub: false }),
            Arith::Sub => Op::Point(PointOp::Shift { sub: true }),
            _ => return Err(unsupported_on(schema, p, args)),
        },
        (Some(Base::ZonedDateTime), Some(Base::Duration)) => match a {
            Arith::Add => Op::Zoned(ZonedOp::Shift { sub: false }),
            Arith::Sub => Op::Zoned(ZonedOp::Shift { sub: true }),
            _ => return Err(unsupported_on(schema, p, args)),
        },
        (Some(Base::Instant), Some(Base::Instant))
        | (Some(Base::DateTime), Some(Base::DateTime))
            if a == Arith::Sub =>
        {
            Op::Point(PointOp::Diff)
        }
        (Some(Base::Date), Some(Base::Date)) if a == Arith::Sub => Op::Point(PointOp::DateDiff),
        _ => return Err(unsupported_on(schema, p, args)),
    })
}

fn sign_op(schema: &Schema, p: Prim, x: Option<Base>, args: &[Ty]) -> Result<Op, Error> {
    let abs = p == Prim::Abs;
    Ok(match x {
        Some(x) if Width::of(x).is_some() => {
            let w = Width::of(x).unwrap();
            if abs {
                Op::Int(IntOp::Abs(w))
            } else {
                Op::Int(IntOp::Neg(w))
            }
        }
        Some(Base::Decimal(_)) => {
            if abs {
                Op::Decimal(DecOp::Abs)
            } else {
                Op::Decimal(DecOp::Neg)
            }
        }
        Some(Base::F32 | Base::F64) => {
            if abs {
                Op::Float(FloatOp::Abs)
            } else {
                Op::Float(FloatOp::Neg)
            }
        }
        Some(Base::Duration) => {
            if abs {
                Op::Duration(DurationOp::Abs)
            } else {
                Op::Duration(DurationOp::Neg)
            }
        }
        Some(Base::Period) if !abs => Op::Period(PeriodOp::Neg),
        _ => return Err(unsupported_on(schema, p, args)),
    })
}

fn order_op(p: Prim, x: Option<Base>, y: Option<Base>) -> Result<Op, Error> {
    let (want, or_eq) = match p {
        Prim::Lt => (Ordering::Less, false),
        Prim::Le => (Ordering::Less, true),
        Prim::Gt => (Ordering::Greater, false),
        _ => (Ordering::Greater, true),
    };
    Ok(match (x, y) {
        (Some(Base::Decimal(s)), Some(Base::Decimal(t))) if s != t => {
            Op::Decimal(DecOp::Cmp { s, t, want, or_eq })
        }
        (Some(Base::ZonedDateTime), _) => {
            return unsupported("ordering zoned date-times by their instants");
        }
        _ => Op::Cmp(want, or_eq),
    })
}

fn convert_op(schema: &Schema, checked: bool, x: Option<Base>, ty: &Ty) -> Result<Op, Error> {
    let to = if checked {
        option_arg(schema, ty).expect("a checked conversion returns an Option")
    } else {
        ty.clone()
    };
    let op = match (x, base(schema, &to)) {
        (Some(x), Some(y)) if Width::of(x).is_some() && Width::of(y).is_some() => {
            Op::Convert(ConvertOp::IntToInt(Width::of(y).unwrap()))
        }
        (Some(x), Some(Base::Decimal(s))) if Width::of(x).is_some() => {
            Op::Convert(ConvertOp::IntToDec(s))
        }
        (Some(x), Some(Base::F32)) if Width::of(x).is_some() => Op::Convert(ConvertOp::IntToF32),
        (Some(x), Some(Base::F64)) if Width::of(x).is_some() => Op::Convert(ConvertOp::IntToF64),
        (Some(Base::F32), Some(Base::F64)) => Op::Convert(ConvertOp::F32ToF64),
        (Some(Base::F64), Some(Base::F32)) => Op::Convert(ConvertOp::F64ToF32),
        (Some(Base::Decimal(s)), Some(y)) if Width::of(y).is_some() => {
            Op::Convert(ConvertOp::DecToInt(s, Width::of(y).unwrap()))
        }
        (Some(Base::F32 | Base::F64), Some(y)) if Width::of(y).is_some() => {
            Op::Convert(ConvertOp::FloatToInt(Width::of(y).unwrap()))
        }
        (Some(Base::F32 | Base::F64), Some(Base::Decimal(s))) => {
            Op::Convert(ConvertOp::FloatToDec(s))
        }
        (Some(Base::Decimal(s)), Some(y @ (Base::F32 | Base::F64))) => {
            Op::Convert(ConvertOp::DecToFloat {
                s,
                single: y == Base::F32,
            })
        }
        _ => return unsupported(format!("a conversion to {}", schema.show_ty(&to))),
    };
    Ok(if checked {
        Op::Checked(Box::new(op))
    } else {
        op
    })
}

fn other_op(
    schema: &Schema,
    p: Prim,
    args: &[Ty],
    consts: &[Option<Val>],
    ty: &Ty,
) -> Result<Op, Error> {
    let b = |t: &Ty| base(schema, t);
    let arg = |i: usize| args.get(i).and_then(b);
    Ok(match p {
        Prim::Neg | Prim::CheckedNeg | Prim::Abs => sign_op(schema, p, arg(0), args)?,
        Prim::Eq | Prim::Ne => match (arg(0), arg(1)) {
            (Some(Base::Decimal(s)), Some(Base::Decimal(t))) if s != t => Op::Decimal(DecOp::Eq {
                s,
                t,
                ne: p == Prim::Ne,
            }),
            _ if p == Prim::Eq => Op::Eq,
            _ => Op::Ne,
        },
        Prim::Lt | Prim::Le | Prim::Gt | Prim::Ge => order_op(p, arg(0), arg(1))?,
        Prim::Concat => match arg(0) {
            Some(Base::Text) => Op::Text(TextOp::ConcatText),
            _ => Op::Text(TextOp::ConcatBytes),
        },
        Prim::Wrap | Prim::Unwrap | Prim::KeyValue => Op::Same,
        Prim::Convert { checked: c } => convert_op(schema, c, arg(0), ty)?,
        Prim::Rescale => match (arg(0), b(ty)) {
            (Some(Base::Decimal(from)), Some(Base::Decimal(to))) => {
                Op::Decimal(DecOp::Rescale { from, to })
            }
            _ => return unsupported("`rescale` off decimals"),
        },
        Prim::Round => match (arg(0), b(ty)) {
            (Some(Base::Decimal(from)), Some(Base::Decimal(to))) => {
                Op::Decimal(DecOp::Round { from, to })
            }
            _ => return unsupported("`round` off decimals"),
        },
        Prim::DecimalDiv => match (arg(0), arg(1), b(ty)) {
            (Some(Base::Decimal(s)), Some(Base::Decimal(t)), Some(Base::Decimal(u))) => {
                Op::Decimal(DecOp::Div { s, t, u })
            }
            _ => return unsupported("`div` off decimals"),
        },
        Prim::GraphemeLen => Op::Text(TextOp::GraphemeLen),
        Prim::Lower => Op::Text(TextOp::Case(Case::Lower)),
        Prim::Upper => Op::Text(TextOp::Case(Case::Upper)),
        Prim::Fold => Op::Text(TextOp::Case(Case::Fold)),
        Prim::Matches | Prim::Collate => {
            let Some(Some(Val::Text(c))) = consts.get(1) else {
                return unsupported(format!(
                    "`{}` with an operand that is not a literal",
                    named(p)
                ));
            };
            if p == Prim::Matches {
                Op::Text(TextOp::Matches(Arc::new(
                    Pattern::new(c).map_err(|e| Error::Unsupported(e.to_string()))?,
                )))
            } else {
                Op::Text(TextOp::Collate(Arc::new(
                    Collator::new(c).map_err(Error::Unsupported)?,
                )))
            }
        }
        Prim::ParseUuid => Op::Text(TextOp::ParseUuid),
        Prim::ToText => Op::Text(TextOp::ToText(Arc::new(form(schema, &args[0])?))),
        Prim::Print => Op::Text(TextOp::Print(Arc::new(form(schema, &args[0])?))),
        Prim::Parse => {
            let t = option_arg(schema, ty).expect("`parse` returns an Option");
            Op::Text(TextOp::Parse(Arc::new(form(schema, &t)?)))
        }
        Prim::AddPeriod => Op::Point(PointOp::AddPeriod {
            reject: option_arg(schema, ty).is_some(),
        }),
        Prim::Zoned => Op::Zoned(ZonedOp::New {
            reject: option_arg(schema, ty).is_some(),
        }),
        Prim::InZone => Op::Zoned(ZonedOp::InZone),
        Prim::ToInstant => Op::Zoned(ZonedOp::ToInstant),
        Prim::Span => Op::Span(SpanOp::New),
        Prim::Start => Op::Span(SpanOp::Start),
        Prim::End => Op::Span(SpanOp::End),
        Prim::Overlaps => Op::Span(SpanOp::Overlaps),
        Prim::Covers => Op::Span(SpanOp::Covers {
            point: args[1] != args[0],
        }),
        Prim::BytesLen => Op::Text(TextOp::BytesLen),
        Prim::ScalarLen => Op::Text(TextOp::ScalarLen),
        Prim::StartsWith => Op::Text(TextOp::StartsWith),
        Prim::EndsWith => Op::Text(TextOp::EndsWith),
        Prim::Contains => Op::Text(TextOp::Contains),
        Prim::Bytes => Op::Text(TextOp::ToBytes),
        Prim::Utf8 => Op::Text(TextOp::Utf8),
        Prim::Micros => Op::Convert(ConvertOp::IntToDuration(1)),
        Prim::Millis => Op::Convert(ConvertOp::IntToDuration(1_000)),
        Prim::Seconds => Op::Convert(ConvertOp::IntToDuration(1_000_000)),
        Prim::Minutes => Op::Convert(ConvertOp::IntToDuration(60_000_000)),
        Prim::Hours => Op::Convert(ConvertOp::IntToDuration(3_600_000_000)),
        Prim::Days => Op::Convert(ConvertOp::IntToPeriod {
            months: false,
            per: 1,
        }),
        Prim::Weeks => Op::Convert(ConvertOp::IntToPeriod {
            months: false,
            per: 7,
        }),
        Prim::Months => Op::Convert(ConvertOp::IntToPeriod {
            months: true,
            per: 1,
        }),
        Prim::Years => Op::Convert(ConvertOp::IntToPeriod {
            months: true,
            per: 12,
        }),
        other => return unsupported(format!("`{}`", named(other))),
    })
}

fn mistyped(want: &'static str, found: &Val) -> Error {
    Broken::Operand {
        want,
        found: found.clone(),
    }
    .into()
}

fn text(v: &Val) -> Result<&str, Error> {
    match v {
        Val::Text(t) => Ok(t),
        other => Err(mistyped("text", other)),
    }
}

fn int(v: &Val) -> Result<i64, Error> {
    match v {
        Val::Int(i) => Ok(*i),
        other => Err(mistyped("an integer", other)),
    }
}

impl Op {
    /// Returns whether the operation prints its first argument whole.
    pub(super) fn prints(&self) -> bool {
        matches!(self, Op::Text(TextOp::Print(_) | TextOp::ToText(_)))
    }
}

/// Returns `op` of `xs`, or the fault it raises. Fails with `Unsupported` for values it cannot
/// compute yet.
pub(super) fn apply(op: &Op, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
    Ok(Ok(match op {
        Op::Int(op) => return op.apply(xs),
        Op::Decimal(op) => return op.apply(xs),
        Op::Float(op) => return op.apply(xs),
        Op::Convert(op) => return op.apply(xs),
        Op::Duration(op) => return op.apply(xs),
        Op::Period(op) => return op.apply(xs),
        Op::Point(op) => return op.apply(xs),
        Op::Zoned(op) => return op.apply(xs),
        Op::Text(op) => return op.apply(xs),
        Op::Span(op) => return op.apply(xs),
        Op::Eq => Val::bool(xs[0] == xs[1]),
        Op::Ne => Val::bool(xs[0] != xs[1]),
        Op::Cmp(want, or_eq) => {
            let o = xs[0].cmp(xs[1]);
            Val::bool(o == *want || (*or_eq && o == Ordering::Equal))
        }
        Op::Checked(inner) => match apply(inner, xs)? {
            Ok(v) => Val::some(v),
            Err(_) => Val::none(),
        },
        Op::Same => xs[0].clone(),
    }))
}
