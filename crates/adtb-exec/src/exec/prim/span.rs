use super::super::value::Val;
use super::super::{Error, Fault};
use super::mistyped;

#[derive(Clone, Debug)]
pub(crate) enum SpanOp {
    New,
    Start,
    End,
    Overlaps,
    /// `covers` of a span, or of a point when `point`.
    Covers {
        point: bool,
    },
}

impl SpanOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let v = match self {
            SpanOp::New => {
                if xs[0] > xs[1] {
                    return Ok(Err(Fault::InvalidSpan));
                }
                Val::ctor(0, vec![xs[0].clone(), xs[1].clone()])
            }
            SpanOp::Start => fields(xs[0])?[0].clone(),
            SpanOp::End => fields(xs[0])?[1].clone(),
            SpanOp::Overlaps => {
                let (a, b) = (fields(xs[0])?, fields(xs[1])?);
                Val::bool(a[0] < b[1] && b[0] < a[1])
            }
            SpanOp::Covers { point } => {
                let a = fields(xs[0])?;
                if *point {
                    Val::bool(a[0] <= *xs[1] && *xs[1] < a[1])
                } else {
                    let b = fields(xs[1])?;
                    Val::bool(a[0] <= b[0] && b[1] <= a[1])
                }
            }
        };
        Ok(Ok(v))
    }
}

fn fields(v: &Val) -> Result<&[Val], Error> {
    match v {
        Val::Ctor(_, fs) | Val::Record(fs) => Ok(fs),
        other => Err(mistyped("values with fields", other)),
    }
}
