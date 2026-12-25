use std::cmp::Ordering;

use adtb_lang::types::decimal_in_range;

use super::super::value::{F32, F64, Val};
use super::super::wide::{Wide, cmp_decimal, rescaled};
use super::super::{Error, Fault};
use super::num::{self, Rounding};
use super::{Arith, Width, int, mistyped};

#[derive(Clone, Debug)]
pub(crate) enum IntOp {
    Arith(Arith, Width),
    Neg(Width),
    Abs(Width),
}

impl IntOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let p = i128::from(int(xs[0])?);
        let (r, w) = match self {
            IntOp::Arith(a, w) => {
                let q = i128::from(int(xs[1])?);
                let r = match a {
                    Arith::Add => p + q,
                    Arith::Sub => p - q,
                    Arith::Mul => p * q,
                    Arith::Div | Arith::Rem if q == 0 => return Ok(Err(Fault::DivisionByZero)),
                    Arith::Div => p / q,
                    Arith::Rem => p % q,
                };
                (r, w)
            }
            IntOp::Neg(w) => (-p, w),
            IntOp::Abs(w) => (p.abs(), w),
        };
        Ok(w.int(r, Fault::ArithmeticOverflow))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DecOp {
    /// Decimals of scales `s` and `t` added or subtracted at the larger scale.
    Add {
        s: u8,
        t: u8,
        sub: bool,
    },
    Mul,
    Neg,
    Abs,
    /// Decimals of scales `s` and `t`.
    Eq {
        s: u8,
        t: u8,
        ne: bool,
    },
    Cmp {
        s: u8,
        t: u8,
        want: Ordering,
        or_eq: bool,
    },
    /// A decimal at scale `from` at the larger scale `to`.
    Rescale {
        from: u8,
        to: u8,
    },
    /// A decimal at scale `from` rounded to the smaller scale `to`.
    Round {
        from: u8,
        to: u8,
    },
    /// Decimals of scales `s` and `t` divided to scale `u`.
    Div {
        s: u8,
        t: u8,
        u: u8,
    },
}

impl DecOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let v = match self {
            DecOp::Add { s, t, sub } => {
                let m = (*s).max(*t);
                let a = rescaled(dec(xs[0])?, *s, m);
                let mut b = rescaled(dec(xs[1])?, *t, m);
                if *sub {
                    b = b.neg();
                }
                match a.add(b).and_then(Wide::digits38) {
                    Some(v) => Val::Decimal(v),
                    None => return Ok(Err(Fault::ArithmeticOverflow)),
                }
            }
            DecOp::Mul => match dec(xs[0])?.checked_mul(dec(xs[1])?).and_then(digits38) {
                Some(v) => Val::Decimal(v),
                None => return Ok(Err(Fault::ArithmeticOverflow)),
            },
            DecOp::Neg => Val::Decimal(-dec(xs[0])?),
            DecOp::Abs => Val::Decimal(dec(xs[0])?.abs()),
            DecOp::Eq { s, t, ne } => {
                let eq = cmp_decimal(dec(xs[0])?, *s, dec(xs[1])?, *t) == Ordering::Equal;
                Val::bool(eq != *ne)
            }
            DecOp::Cmp { s, t, want, or_eq } => {
                let o = cmp_decimal(dec(xs[0])?, *s, dec(xs[1])?, *t);
                Val::bool(o == *want || (*or_eq && o == Ordering::Equal))
            }
            DecOp::Rescale { from, to } => match rescaled(dec(xs[0])?, *from, *to).digits38() {
                Some(v) => Val::Decimal(v),
                None => return Ok(Err(Fault::ArithmeticOverflow)),
            },
            DecOp::Round { from, to } => {
                let d = 10i128.pow(u32::from(from - to));
                Val::Decimal(Rounding::of(xs[2])?.div(dec(xs[0])?, d))
            }
            DecOp::Div { s, t, u } => {
                match num::decimal_div(dec(xs[0])?, *s, dec(xs[1])?, *t, *u, Rounding::of(xs[3])?) {
                    Ok(v) => Val::Decimal(v),
                    Err(f) => return Ok(Err(f)),
                }
            }
        };
        Ok(Ok(v))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum FloatOp {
    Arith(Arith),
    Neg,
    Abs,
}

impl FloatOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let v = match self {
            FloatOp::Arith(a) => {
                let (p, q) = (float(xs[0])?, float(xs[1])?);
                let r = match (xs[0], a) {
                    (Val::F32(_), _) => {
                        let (p, q) = (p as f32, q as f32);
                        f64::from(match a {
                            Arith::Add => p + q,
                            Arith::Sub => p - q,
                            Arith::Mul => p * q,
                            Arith::Div => p / q,
                            Arith::Rem => return Err(Error::Unsupported("`%` on floats".into())),
                        })
                    }
                    _ => match a {
                        Arith::Add => p + q,
                        Arith::Sub => p - q,
                        Arith::Mul => p * q,
                        Arith::Div => p / q,
                        Arith::Rem => return Err(Error::Unsupported("`%` on floats".into())),
                    },
                };
                float_like(xs[0], r)
            }
            FloatOp::Neg => float_like(xs[0], -float(xs[0])?),
            FloatOp::Abs => float_like(xs[0], float(xs[0])?.abs()),
        };
        Ok(Ok(v))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ConvertOp {
    IntToInt(Width),
    IntToDec(u8),
    IntToF32,
    IntToF64,
    F32ToF64,
    F64ToF32,
    /// A decimal of scale `s` rounded to an integer.
    DecToInt(u8, Width),
    FloatToInt(Width),
    /// A float rounded to a decimal of this scale.
    FloatToDec(u8),
    /// A decimal of scale `s` at the nearest float, an `F32` when `single`.
    DecToFloat {
        s: u8,
        single: bool,
    },
    /// A count of units of this many microseconds.
    IntToDuration(i64),
    /// A count of units of this many days, or of months when `months`.
    IntToPeriod {
        months: bool,
        per: i64,
    },
}

impl ConvertOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let v = match self {
            ConvertOp::IntToInt(w) => match w.int(i128::from(int(xs[0])?), Fault::OutOfRange) {
                Ok(v) => v,
                Err(f) => return Ok(Err(f)),
            },
            ConvertOp::IntToDec(s) => {
                match Wide::from_i128(i128::from(int(xs[0])?))
                    .scale(u32::from(*s))
                    .and_then(Wide::digits38)
                {
                    Some(v) => Val::Decimal(v),
                    None => return Ok(Err(Fault::OutOfRange)),
                }
            }
            ConvertOp::IntToF32 => Val::F32(F32::new(int(xs[0])? as f32)),
            ConvertOp::IntToF64 => Val::F64(F64::new(int(xs[0])? as f64)),
            ConvertOp::F32ToF64 => Val::F64(F64::new(float(xs[0])?)),
            ConvertOp::F64ToF32 => {
                let v = float(xs[0])?;
                if v.is_finite() && v.abs() > f64::from(f32::MAX) {
                    return Ok(Err(Fault::OutOfRange));
                }
                Val::F32(F32::new(v as f32))
            }
            ConvertOp::IntToDuration(per) => match int(xs[0])?.checked_mul(*per) {
                Some(v) => Val::Duration(v),
                None => return Ok(Err(Fault::ArithmeticOverflow)),
            },
            ConvertOp::IntToPeriod { months, per } => {
                let n = int(xs[0])?
                    .checked_mul(*per)
                    .and_then(|n| i32::try_from(n).ok());
                match (n, months) {
                    (None, _) => return Ok(Err(Fault::OutOfRange)),
                    (Some(n), true) => Val::Period { months: n, days: 0 },
                    (Some(n), false) => Val::Period { months: 0, days: n },
                }
            }
            ConvertOp::DecToInt(s, w) => {
                let r = Rounding::of(xs[1])?.div(dec(xs[0])?, 10i128.pow(u32::from(*s)));
                match w.int(r, Fault::OutOfRange) {
                    Ok(v) => v,
                    Err(f) => return Ok(Err(f)),
                }
            }
            ConvertOp::FloatToInt(w) => {
                match num::float_to_int(float(xs[0])?, Rounding::of(xs[1])?, *w) {
                    Ok(v) => v,
                    Err(f) => return Ok(Err(f)),
                }
            }
            ConvertOp::FloatToDec(s) => {
                match num::float_to_decimal(float(xs[0])?, *s, Rounding::of(xs[2])?) {
                    Ok(v) => Val::Decimal(v),
                    Err(f) => return Ok(Err(f)),
                }
            }
            ConvertOp::DecToFloat { s, single } => {
                let t = num::decimal_text(dec(xs[0])?, *s);
                if *single {
                    Val::F32(F32::new(t.parse().expect("a decimal reads as a float")))
                } else {
                    Val::F64(F64::new(t.parse().expect("a decimal reads as a float")))
                }
            }
        };
        Ok(Ok(v))
    }
}

fn dec(v: &Val) -> Result<i128, Error> {
    match v {
        Val::Decimal(d) => Ok(*d),
        other => Err(mistyped("a decimal", other)),
    }
}

fn digits38(v: i128) -> Option<i128> {
    decimal_in_range(v).then_some(v)
}

fn float(v: &Val) -> Result<f64, Error> {
    match v {
        Val::F32(x) => Ok(f64::from(x.get())),
        Val::F64(x) => Ok(x.get()),
        other => Err(mistyped("a float", other)),
    }
}

/// Returns a float of the same type as `like`.
fn float_like(like: &Val, x: f64) -> Val {
    match like {
        Val::F32(_) => Val::F32(F32::new(x as f32)),
        _ => Val::F64(F64::new(x)),
    }
}
