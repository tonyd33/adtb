use crate::kernel::{Build, Prim, Terms, Tm};
use crate::schema::Schema;
use crate::textual::key_names;
use crate::types::*;

use super::super::R;
use super::super::map::Loss;
use super::Walk;

impl Walk<'_, '_> {
    /// Returns the key of `rel` built from `x`, a record of the key's fields at the pin.
    pub(super) fn key_of(&mut self, out: &mut Terms, rel: RelId, x: Tm) -> R<Tm> {
        let to = self.relation(rel)?;
        let mut x = self.tm(out, x, None)?;
        let renamed = self.renamed(rel);
        if let Some(renamed) = renamed.map_err(|l| self.p.lost(&l, "builds a key of"))? {
            let fields = typed(&out.ty(x).clone(), renamed, |(f, n)| (f.clone(), f, n));
            x = relaid(self.map.to, out, x, &fields);
        }
        Ok(self.b(out).key_of(to, x))
    }

    /// Returns the value of key `k`, a record of the key's fields at the pin.
    pub(super) fn key_value(&mut self, out: &mut Terms, src_ty: &Ty, k: Tm) -> R<Tm> {
        let ty = self.ty(src_ty)?;
        let Ty::Key { rel, .. } = *self.src.ty(k) else {
            panic!("the operand of a key's value is a key");
        };
        let k = self.tm(out, k, None)?;
        let renamed = self.renamed(self.map.read_through(rel));
        let renamed = renamed.map_err(|l| self.p.lost(&l, "reads a key of"))?;
        let v = self.b(out).prim_typed(Prim::KeyValue, vec![k], None);
        let Some(renamed) = renamed else {
            return Ok(v);
        };
        let fields = typed(&ty, renamed, |(f, n)| (f.clone(), n, f));
        Ok(relaid(self.map.to, out, v, &fields))
    }

    /// Returns the name at the pin and the later one of each field of the composite key of `rel`,
    /// `None` when none was renamed.
    fn renamed(&self, rel: RelId) -> Result<Option<Vec<(String, String)>>, Loss> {
        let pinned = key_names(self.map.from, rel);
        let names = self.map.key_layout(rel)?.unwrap_or_default().into_iter();
        let names: Vec<_> = names.map(|(p, n)| (pinned[p].clone(), n)).collect();
        Ok((names.len() > 1 && names.iter().any(|(f, n)| f != n)).then_some(names))
    }
}

/// Returns, for each pair of `names`, the two names `turn` gives after the one its field has in
/// `record`, a record type, with the field's type.
fn typed(
    record: &Ty,
    names: Vec<(String, String)>,
    turn: impl Fn((String, String)) -> (String, String, String),
) -> Vec<(String, String, Ty)> {
    let Ty::Record(fs) = record else {
        panic!("the value of a key with a renamed field is a record or that field's");
    };
    (names.into_iter().map(turn))
        .map(|(at, from, to)| {
            let found = fs.iter().find(|(n, _)| *n == at);
            (
                from,
                to,
                found.expect("the record has the key's fields").1.clone(),
            )
        })
        .collect()
}

/// Returns a record holding, for each `(from, name, ty)` of `fields`, field `from` of record `x`
/// as its field `name`.
pub(super) fn relaid(
    schema: &Schema,
    out: &mut Terms,
    x: Tm,
    fields: &[(String, String, Ty)],
) -> Tm {
    let mut parts = Vec::with_capacity(fields.len());
    for (f, n, _) in fields {
        let given = (out.kind(x).as_record())
            .and_then(|vs| vs.iter().find(|(m, _)| m == f).map(|&(_, v)| v));
        let v = given.unwrap_or_else(|| Build::new(schema, out).field(x, f.clone()));
        parts.push((n.clone(), v));
    }
    let ty: Fields = fields
        .iter()
        .map(|(_, n, t)| (n.clone(), t.clone()))
        .collect();
    Build::new(schema, out).record(parts, Ty::Record(ty))
}
