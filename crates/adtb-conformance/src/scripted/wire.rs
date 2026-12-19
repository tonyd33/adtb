//! The `probe wire` step: the ResultType describing a query's result, read back through the wire
//! codec and shown one line per part.

use adtb::{CallOptions, Database};
use adtb_sim::SimRuntime;
use adtb_wire::wire::{Ctor, Field, Limits, Reader, ResultType, Type};

use super::Step;
use super::session::Differs;

const LIMITS: Limits = Limits {
    bytes: 1 << 20,
    items: 1 << 16,
};

/// Compare the ResultType of the one result of the step's body with the step's rows: `ordered
/// 1` or `ordered 0`, then the element type.
pub(super) fn result_type(db: &Database<SimRuntime>, step: &Step) -> Result<(), Differs> {
    let at = |m: String| Differs::at(step, m);
    let mut got = db
        .query_text(&step.body, &[], &CallOptions::default())
        .map_err(|e| at(format!("refused with {}", crate::refusal_text(&e))))?;
    let (Some(rows), true) = (got.items.pop(), got.items.is_empty()) else {
        return Err(at("the body has no one result".into()));
    };
    let bytes = (rows.result_type()).ok_or_else(|| at("the result has no wire type".into()))?;
    let mut r = Reader::new(&bytes, LIMITS);
    let read = ResultType::read(&mut r).and_then(|t| r.finish().map(|()| t));
    let t = read.map_err(|e| at(format!("the ResultType does not read back: {e}")))?;
    let got = vec![format!("ordered {}", u8::from(t.ordered)), shown(&t.ty)];
    if got == step.rows {
        return Ok(());
    }
    Err(at("the ResultType differs".into()).rows(&step.rows, &got))
}

/// Returns `ty` on one line: a declared type by its qualified name, a record's fields in braces,
/// a sum's constructors each after its tag, a key's constructor ids in brackets.
fn shown(ty: &Type) -> String {
    match ty {
        Type::Decimal(s) => format!("Decimal {s}"),
        Type::Record { name, fields } => format!("{name}{}", record(fields)).trim().to_owned(),
        Type::Sum { name, ctors } => {
            let cs: Vec<String> = ctors.iter().map(ctor).collect();
            format!("{name} ({})", cs.join(" | ")).trim().to_owned()
        }
        Type::Set(t) => format!("Set {}", shown(t)),
        Type::Key {
            relation,
            ctors,
            value,
        } => format!("Key {relation} {ctors:?} {}", shown(value)),
        Type::Newtype { name, inner } => format!("{name}({})", shown(inner)),
        base => format!("{base:?}"),
    }
}

fn record(fields: &[Field]) -> String {
    if fields.is_empty() {
        return " {}".to_owned();
    }
    let fs: Vec<String> = (fields.iter())
        .map(|f| format!("{}: {}", f.name, shown(&f.ty)))
        .collect();
    format!(" {{ {} }}", fs.join(", "))
}

fn ctor(c: &Ctor) -> String {
    match c.fields.as_slice() {
        [] => format!("{} {}", c.tag, c.name),
        fs => format!("{} {}{}", c.tag, c.name, record(fs)),
    }
}
