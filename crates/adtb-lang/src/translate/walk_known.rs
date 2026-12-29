use crate::kernel::{Terms, Tm};
use crate::types::*;

use super::super::R;
use super::{Compared, Walk};

impl<'a> Walk<'_, 'a> {
    /// Returns `x`, the value of `of` at the later version, as [`Walk::known`] gives it.
    pub(super) fn compared_as(&mut self, out: &mut Terms, of: &Compared, x: Tm) -> R<Tm> {
        self.ordering = of.ordered;
        let known = self.known(out, self.src.ty(of.t), x);
        self.ordering = false;
        known
    }

    /// Returns `x`, the value at the later version of a term of type `ty` at the pin, with each
    /// field the pin does not know, at any depth, given as its fill gives it: two such values are
    /// equal exactly when the pin knows them as one, and are ordered as at the pin.
    ///
    /// Fail, when the values are ordered, for such a field that would decide their order, and for a key whose value reaches such a field: it names a row.
    pub(super) fn known(&mut self, out: &mut Terms, ty: &Ty, x: Tm) -> R<Tm> {
        let Err(loss) = self.map.whole(ty, true, false) else {
            return Ok(x);
        };
        let to_ty = out.ty(x).clone();
        match ty {
            Ty::Tag(_) => Ok(x),
            Ty::Set(e) | Ty::NonEmpty(e) => self.each(out, x, |w, out, one| w.known(out, e, one)),
            Ty::Data { .. } => self.whole_row(out, ty, x, None),
            Ty::Record(fields) => {
                let v = out.var("known", to_ty.clone());
                let mut parts = Vec::with_capacity(fields.len());
                for (n, t) in fields {
                    let mut b = self.b(out);
                    let row = b.var(v);
                    let value = b.field(row, n.clone());
                    parts.push((n.clone(), self.known(out, t, value)?));
                }
                let mut b = self.b(out);
                let record = b.record(parts, to_ty.clone());
                Ok(b.let_(v, x, record, to_ty))
            }
            _ => Err(self.p.lost(&loss, "compares")),
        }
    }

    /// Returns the set of what `f` returns for each element of the set `x`.
    pub(super) fn each(
        &mut self,
        out: &mut Terms,
        x: Tm,
        f: impl FnOnce(&mut Self, &mut Terms, Tm) -> R<Tm>,
    ) -> R<Tm> {
        let set = out.ty(x).clone();
        let v = out.var("row", super::elem(&set).clone());
        let row = self.b(out).var(v);
        let one = f(self, out, row)?;
        let mut b = self.b(out);
        let body = b.singleton(one, set.clone());
        Ok(b.for_(v, x, body, set))
    }
}
