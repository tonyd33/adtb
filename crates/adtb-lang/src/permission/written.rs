use super::*;
use crate::capability::{Reach, scan};
use crate::kernel::{Search, Write};

/// Returns the requirements of what `root`, a normal term of `terms` over `schema`, writes and
/// whether it reads files.
pub(super) fn writes(schema: &Committed, terms: &Terms, root: Tm) -> Result<Requirements, Error> {
    let mut w = Written {
        schema,
        terms,
        bound: terms.values_bound(root),
        out: Requirements::default(),
    };
    let mut writes = Vec::new();
    terms.search(root, |t| {
        writes.extend(terms.write(t));
        Search::Into(terms.children(t))
    });
    for write in writes {
        w.write(write)?;
    }
    if scan(schema, terms, &[root]).0.contains(&Reach::File) {
        w.out.required.insert(Requirement::ReadFiles);
    }
    Ok(w.out)
}

struct Written<'a> {
    schema: &'a Committed,
    terms: &'a Terms,
    bound: BTreeMap<Var, Vec<Tm>>,
    out: Requirements,
}

impl Written<'_> {
    fn charge(&mut self, rel: RelId, c: u32, r: impl FnOnce(Target) -> Requirement) {
        if let Some(target) = target_of(self.schema, rel, c) {
            self.out.required.insert(r(target));
        }
    }

    fn write(&mut self, write: Write) -> Result<(), Error> {
        match write {
            Write::Insert { rel, rows } => {
                for c in self.produced(rows)? {
                    self.charge(rel, c, Requirement::Insert);
                }
            }
            Write::Delete { rel, rows } => {
                for c in self.produced(rows)? {
                    self.charge(rel, c, Requirement::Delete);
                }
            }
            Write::Rejects { into } => {
                let def = self.schema.relation(into).elem_def;
                for c in 0..self.schema.ty(def).ctors().len() as u32 {
                    self.charge(into, c, Requirement::Insert);
                }
            }
            Write::Replace { rel, rows, by } => {
                let (var, body) = self
                    .terms
                    .lambda(by)
                    .ok_or(Error::InvalidKernel("replace retains its row lambda"))?;
                for from in self.produced(rows)? {
                    self.replace(rel, from, var, body)?;
                }
            }
        }
        Ok(())
    }

    /// Returns the constructors of the rows `t` can produce: of each constructor it ends in
    /// building and of the type of each other term it ends in.
    fn produced(&self, t: Tm) -> Result<BTreeSet<u32>, Error> {
        let mut out = BTreeSet::new();
        for (end, kept) in self.terms.row_ends(t, &self.bound) {
            let cs = match self.terms.kind(end).as_ctor() {
                Some((c, _)) => vec![c],
                None => self.of_type(self.terms.ty(end))?,
            };
            out.extend(
                cs.into_iter()
                    .filter(|c| kept.as_ref().is_none_or(|k| k.contains(c))),
            );
        }
        Ok(out)
    }

    /// Returns the constructors of the row type `ty`, or of its elements.
    fn of_type(&self, ty: &Ty) -> Result<Vec<u32>, Error> {
        match ty {
            Ty::Set(t) | Ty::NonEmpty(t) => self.of_type(t),
            Ty::Data { def, ctors, .. } => Ok(ctors
                .clone()
                .unwrap_or_else(|| (0..self.schema.ty(*def).ctors().len() as u32).collect())),
            _ => Err(Error::InvalidKernel(
                "a written row has a declared row type",
            )),
        }
    }

    /// Charge replacing a row of constructor `from` of `rel`, bound to `var`, by `body`: a retag
    /// to each other constructor it can produce, and an update of each non-key field of a row of
    /// `from` it produces that does not read the same field of the old row.
    fn replace(&mut self, rel: RelId, from: u32, var: Var, body: Tm) -> Result<(), Error> {
        let mut old = BTreeSet::from([var]);
        for (end, kept) in self
            .terms
            .replacement_ends(body, from, &self.bound, &mut old)
        {
            let kept = |c: &u32| kept.as_ref().is_none_or(|k| k.contains(c));
            if let Some((to, fields)) = self.terms.kind(end).as_ctor() {
                if !kept(&to) {
                    continue;
                }
                if to != from {
                    self.retag(rel, from, to);
                    continue;
                }
                for (name, value) in fields {
                    if !self.terms.copies_field(*value, name, &mut old) {
                        self.update(rel, from, name)?;
                    }
                }
                continue;
            }
            for to in self.of_type(self.terms.ty(end))?.into_iter().filter(kept) {
                if to == from {
                    self.update_every(rel, from)?;
                } else {
                    self.retag(rel, from, to);
                }
            }
        }
        Ok(())
    }

    fn retag(&mut self, rel: RelId, from: u32, to: u32) {
        if let (Some(from), Some(to)) = (
            target_of(self.schema, rel, from),
            target_of(self.schema, rel, to),
        ) {
            self.out.required.insert(Requirement::Retag {
                relation: from.relation,
                from: from.constructor,
                to: to.constructor,
            });
        }
    }

    /// Charge updating field `name` of rows of constructor `c` of `rel`, unless it is a key field.
    fn update(&mut self, rel: RelId, c: u32, name: &str) -> Result<(), Error> {
        if self.schema.relation(rel).key.iter().any(|k| k == name) {
            return Ok(());
        }
        let td = self.schema.ty(self.schema.relation(rel).elem_def);
        let f = td
            .field(td.ctor_at(c), name)
            .ok_or(Error::InvalidKernel("a field of the relation's type"))?;
        let id = held_id(self.schema.ids().field_id(f));
        self.charge(rel, c, |t| Requirement::UpdateField(t, id));
        Ok(())
    }

    /// Charge updating every non-key field of rows of constructor `c` of `rel`.
    fn update_every(&mut self, rel: RelId, c: u32) -> Result<(), Error> {
        let td = self.schema.ty(self.schema.relation(rel).elem_def);
        let names: Vec<String> = td
            .header()
            .iter()
            .chain(
                td.ctors()
                    .get(c as usize)
                    .into_iter()
                    .flat_map(|d| &d.fields),
            )
            .map(|f| f.name.clone())
            .collect();
        for name in names {
            self.update(rel, c, &name)?;
        }
        Ok(())
    }
}
