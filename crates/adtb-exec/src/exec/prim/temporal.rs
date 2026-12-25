use std::sync::Arc;

use super::super::value::Val;
use super::super::{Broken, Error, Fault};
use super::time::{self, MICROS_PER_DAY};
use super::{int, mistyped, text};

#[derive(Clone, Debug)]
pub(crate) enum DurationOp {
    Add,
    Sub,
    Neg,
    Abs,
    Mul,
    Div,
}

impl DurationOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let d = duration(xs[0])?;
        let r = match self {
            DurationOp::Add => d.checked_add(duration(xs[1])?),
            DurationOp::Sub => d.checked_sub(duration(xs[1])?),
            DurationOp::Neg => d.checked_neg(),
            DurationOp::Abs => d.checked_abs(),
            DurationOp::Mul => d.checked_mul(int(xs[1])?),
            DurationOp::Div => match int(xs[1])? {
                0 => return Ok(Err(Fault::DivisionByZero)),
                n => d.checked_div(n),
            },
        };
        Ok(r.map(Val::Duration).ok_or(Fault::ArithmeticOverflow))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PeriodOp {
    Add,
    Sub,
    Neg,
    Mul,
}

impl PeriodOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let PeriodParts { months: m, days: d } = period(xs[0])?;
        let by = |c: i32, n: i64| i32::try_from(i64::from(c).checked_mul(n)?).ok();
        let (m, d) = match self {
            PeriodOp::Add => {
                let PeriodParts { months: n, days: e } = period(xs[1])?;
                (m.checked_add(n), d.checked_add(e))
            }
            PeriodOp::Sub => {
                let PeriodParts { months: n, days: e } = period(xs[1])?;
                (m.checked_sub(n), d.checked_sub(e))
            }
            PeriodOp::Neg => (m.checked_neg(), d.checked_neg()),
            PeriodOp::Mul => {
                let n = int(xs[1])?;
                (by(m, n), by(d, n))
            }
        };
        Ok(match (m, d) {
            (Some(months), Some(days)) => Ok(Val::Period { months, days }),
            _ => Err(Fault::ArithmeticOverflow),
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PointOp {
    /// `Instant` or `DateTime` plus or minus a `Duration`.
    Shift {
        sub: bool,
    },
    /// The `Duration` between two `Instant`s or two `DateTime`s.
    Diff,
    DateDiff,
    /// `add_period` on a `Date`, `DateTime` or `ZonedDateTime`, giving an `Option` when `reject`.
    AddPeriod {
        reject: bool,
    },
}

impl PointOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let v = match self {
            PointOp::Shift { sub } => {
                let d = duration(xs[1])?;
                let shift = |p: i64| {
                    if *sub {
                        p.checked_sub(d)
                    } else {
                        p.checked_add(d)
                    }
                };
                match xs[0] {
                    Val::Instant(p) => match shift(*p) {
                        Some(v) => Val::Instant(v),
                        None => return Ok(Err(Fault::ArithmeticOverflow)),
                    },
                    Val::DateTime(p) => match shift(*p) {
                        Some(v) => Val::DateTime(v),
                        None => return Ok(Err(Fault::ArithmeticOverflow)),
                    },
                    other => return Err(mistyped("an instant or a date-time", other)),
                }
            }
            PointOp::Diff => {
                let r = match (xs[0], xs[1]) {
                    (Val::Instant(a), Val::Instant(b)) | (Val::DateTime(a), Val::DateTime(b)) => {
                        a.checked_sub(*b)
                    }
                    (a, b) => {
                        return Err(Broken::Operands {
                            want: "two instants or two date-times",
                            left: a.clone(),
                            right: b.clone(),
                        }
                        .into());
                    }
                };
                match r {
                    Some(v) => Val::Duration(v),
                    None => return Ok(Err(Fault::ArithmeticOverflow)),
                }
            }
            PointOp::DateDiff => match (xs[0], xs[1]) {
                (Val::Date(a), Val::Date(b)) => {
                    match (i64::from(*a) - i64::from(*b)).checked_mul(MICROS_PER_DAY) {
                        Some(v) => Val::Duration(v),
                        None => return Ok(Err(Fault::ArithmeticOverflow)),
                    }
                }
                (a, b) => {
                    return Err(Broken::Operands {
                        want: "two dates",
                        left: a.clone(),
                        right: b.clone(),
                    }
                    .into());
                }
            },
            PointOp::AddPeriod { reject } => {
                let PeriodParts { months, days } = period(xs[1])?;
                let r = match xs[0] {
                    Val::Date(d) => {
                        time::add_period_date(*d, months, days, *reject).map(|o| o.map(Val::Date))
                    }
                    Val::DateTime(t) => time::add_period_datetime(*t, months, days, *reject)
                        .map(|o| o.map(Val::DateTime)),
                    Val::Zoned { local, zone: name } => time::zone(name).and_then(|zone| {
                        let Some(moved) = time::add_period_datetime(*local, months, days, *reject)?
                        else {
                            return Ok(None);
                        };
                        Ok(time::resolve(moved, &zone, *reject)?.map(|l| Val::Zoned {
                            local: l,
                            zone: name.clone(),
                        }))
                    }),
                    other => {
                        return Err(mistyped("a date, a date-time or a zoned date-time", other));
                    }
                };
                match (r, reject) {
                    (Ok(Some(v)), false) => v,
                    (Ok(Some(v)), true) => Val::some(v),
                    (Ok(None), _) => Val::none(),
                    (Err(f), _) => return Ok(Err(f)),
                }
            }
        };
        Ok(Ok(v))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ZonedOp {
    Shift { sub: bool },
    New { reject: bool },
    InZone,
    ToInstant,
}

impl ZonedOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let v = match self {
            ZonedOp::Shift { sub } => {
                let (local, name) = zoned(xs[0])?;
                let d = duration(xs[1])?;
                let r = time::zone(name).and_then(|z| {
                    let i = time::to_instant(local, &z)?;
                    let i = if *sub {
                        i.checked_sub(d)
                    } else {
                        i.checked_add(d)
                    }
                    .ok_or(Fault::ArithmeticOverflow)?;
                    time::in_zone(i, &z)
                });
                match r {
                    Ok(local) => zoned_val(local, xs[0])?,
                    Err(f) => return Ok(Err(f)),
                }
            }
            ZonedOp::New { reject } => {
                let Val::DateTime(local) = xs[0] else {
                    return Err(mistyped("a date-time", xs[0]));
                };
                let name = text(xs[1])?;
                let r = time::zone(name).and_then(|z| time::resolve(*local, &z, *reject));
                let made = |l: i64| Val::Zoned {
                    local: l,
                    zone: Arc::from(name),
                };
                match (r, reject) {
                    (Ok(Some(l)), false) => made(l),
                    (Ok(Some(l)), true) => Val::some(made(l)),
                    (Ok(None), _) => Val::none(),
                    (Err(f), _) => return Ok(Err(f)),
                }
            }
            ZonedOp::InZone => {
                let Val::Instant(i) = xs[0] else {
                    return Err(mistyped("an instant", xs[0]));
                };
                let name = text(xs[1])?;
                match time::zone(name).and_then(|z| time::in_zone(*i, &z)) {
                    Ok(local) => Val::Zoned {
                        local,
                        zone: Arc::from(name),
                    },
                    Err(f) => return Ok(Err(f)),
                }
            }
            ZonedOp::ToInstant => {
                let (local, name) = zoned(xs[0])?;
                match time::zone(name).and_then(|z| time::to_instant(local, &z)) {
                    Ok(i) => Val::Instant(i),
                    Err(f) => return Ok(Err(f)),
                }
            }
        };
        Ok(Ok(v))
    }
}

fn duration(v: &Val) -> Result<i64, Error> {
    match v {
        Val::Duration(d) => Ok(*d),
        other => Err(mistyped("a duration", other)),
    }
}

/// A period's months and days.
struct PeriodParts {
    months: i32,
    days: i32,
}

fn period(v: &Val) -> Result<PeriodParts, Error> {
    match v {
        Val::Period { months, days } => Ok(PeriodParts {
            months: *months,
            days: *days,
        }),
        other => Err(mistyped("a period", other)),
    }
}

fn zoned(v: &Val) -> Result<(i64, &str), Error> {
    match v {
        Val::Zoned { local, zone } => Ok((*local, zone)),
        other => Err(mistyped("a zoned date-time", other)),
    }
}

/// Returns civil time `local` in the zone of `like`.
fn zoned_val(local: i64, like: &Val) -> Result<Val, Error> {
    match like {
        Val::Zoned { zone, .. } => Ok(Val::Zoned {
            local,
            zone: zone.clone(),
        }),
        other => Err(mistyped("a zoned date-time", other)),
    }
}
