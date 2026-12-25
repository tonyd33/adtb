use super::field::{Applied, FillReads, Filled, Filling, Maps};
use super::op::{Fail, Res, Resolving, broken, refuse, refuse_at};
use super::run::Run;
use super::*;
use crate::ast::{self, CtorSel, Fill};
use crate::canon::{Names, canonical_term};
use crate::evolve::ctor::{deciding, fill_image};
use crate::evolve::field::{CarriedField, carried_fields, path_text};
use crate::evolve::model::op::RecordPart;
use crate::evolve::{Clause, CopiedField, Granted, Resolved, ResolvedField, RowMap};

use crate::schema::Schema;
use crate::types::Ty;

impl Model {
    pub(super) fn move_field(
        &mut self,
        run: &mut Run,
        f: u64,
        part: RecordPart,
        path: &ast::FieldPath,
        sel: Option<&CtorSel>,
        fill: Option<&Fill>,
    ) -> Res<Applied> {
        let RecordPart { ty: t, ctor } = part;
        let tname = self.types[&t].name.clone();
        let TypeBody::Ctors(ctors) = self.types[&t].body.clone() else {
            return refuse_at(
                path.ty.span(),
                format!("record `{tname}` has no header to move a field to or from"),
            );
        };
        match (ctor, sel) {
            (Some(c), None) => self.move_up(run, t, c, f, fill),
            (None, Some(sel)) => {
                if fill.is_some() {
                    return refuse("a move from the header down to constructors takes no fill");
                }
                let mut targets = Vec::new();
                for x in sel.idents() {
                    let Some(c) = ctors.iter().copied().find(|c| self.ctors[c].name == x.text)
                    else {
                        return refuse_at(
                            x.span,
                            format!("`{}` is not a constructor of `{tname}`", x.text),
                        );
                    };
                    targets.push(c);
                }
                self.move_down(run, t, f, &targets)
            }
            (Some(_), Some(_)) => refuse(
                "a constructor's field moves to the header: `move field T.C.f to T fill match ...`",
            ),
            (None, None) => {
                refuse("a header field moves down to constructors: `move field T.f to T.(C | D)`")
            }
        }
    }

    /// Put field `f` of `t` into the record of `c`, at its end.
    pub(super) fn place_field(&mut self, t: u64, c: Option<u64>, f: u64) {
        self.fields.get_mut(&f).expect("the field").owner = c.unwrap_or(t);
        let held = match c {
            Some(c) => &mut self.ctors.get_mut(&c).expect("the constructor").fields,
            None => &mut self.types.get_mut(&t).expect("the type").header,
        };
        held.get_or_insert_with(Vec::new).push(f);
    }

    /// Take field `f` out of the part of `t` that holds it.
    pub(super) fn unplace_field(&mut self, f: u64) {
        let owner = self.fields[&f].owner;
        let held = match self.types.get_mut(&owner) {
            Some(t) => &mut t.header,
            None => &mut self.ctors.get_mut(&owner).expect("the constructor").fields,
        };
        if let Some(fs) = held {
            fs.retain(|x| *x != f);
        }
    }

    /// Move header field `f` of `t` down to each of `targets`, the first by declaration order
    /// keeping its id.
    fn move_down(&mut self, run: &mut Run, t: u64, f: u64, targets: &[u64]) -> Res<Applied> {
        let before = self.clone();
        let schema = self.schema_now(run)?.into_schema();
        let def = self.def_in(&schema, t).expect("the type");
        let order = self.ctors_of(t);
        let mut placed: Vec<u64> = targets.to_vec();
        placed.sort_by_key(|c| order.iter().position(|x| x == c));
        placed.dedup();
        let held = self.fields[&f].clone();
        self.unplace_field(f);
        let mut given = BTreeMap::new();
        for (k, &c) in placed.iter().enumerate() {
            let id = if k == 0 {
                f
            } else {
                let id = self.fresh(Space::Field);
                self.fields.insert(id, held.clone());
                id
            };
            self.place_field(t, Some(c), id);
            given.insert(c, id);
        }
        let copies: Vec<u64> = given.values().copied().filter(|&x| x != f).collect();
        self.copy_default(f, &copies);
        let built = self.built_for(run)?;
        let after = built.schema();
        for g in &mut self.grants {
            if let Granted::Read(target, fs) | Granted::Update(target, fs) = &mut g.privilege
                && fs.ids.contains(&f)
            {
                let covered = target.ctors(after);
                fs.ids.retain(|&x| x != f);
                fs.ids.extend(
                    given
                        .iter()
                        .filter(|(c, _)| covered.contains(c))
                        .map(|(_, x)| *x),
                );
            }
        }
        let copied = targets
            .iter()
            .filter_map(|&c| {
                let k = before.ctor_index(&schema, c)?;
                Some(CopiedField {
                    ctor: k,
                    from: cat_field(f),
                    to: cat_field(given[&c]),
                })
            })
            .collect();
        let maps = Ok(vec![RowMap::Copy { def, copied }]);
        Ok(Applied {
            resolved: Resolved::Field(ResolvedField::Move {
                field: given[&targets[0]],
                header: false,
                fill: None,
            }),
            clauses: targets
                .iter()
                .map(|&ctor| Clause::Member { ctor })
                .collect(),
            maps,
        })
    }

    /// Move field `f` of constructor `c` of `t` to the header, the other constructors taking
    /// `fill`.
    fn move_up(
        &mut self,
        run: &mut Run,
        t: u64,
        c: u64,
        f: u64,
        fill: Option<&Fill>,
    ) -> Res<Applied> {
        let before = self.clone();
        let name = self.fields[&f].name.clone();
        let tname = self.types[&t].name.clone();
        let others: Vec<u64> = self.ctors_of(t).into_iter().filter(|&o| o != c).collect();
        if let Some(&o) = others
            .iter()
            .find(|&&o| self.field_of(t, Some(o), &name).is_some())
        {
            return refuse(format!(
                "`{tname}.{}` already has a field `{name}`; the header cannot take it",
                self.ctors[&o].name
            ));
        }
        self.unplace_field(f);
        if self.ctors[&c].fields.as_ref().is_some_and(Vec::is_empty) {
            self.ctors.get_mut(&c).expect("the constructor").fields = None;
        }
        self.place_field(t, None, f);
        if others.is_empty() {
            self.built_for(run)?;
            let maps = before.up_maps(run, t, &[(c, f)], f, &[], None);
            return Ok(Applied {
                resolved: Resolved::Field(ResolvedField::Move {
                    field: f,
                    header: true,
                    fill: None,
                }),
                clauses: Vec::new(),
                maps,
            });
        }
        let Some(fill) = fill else {
            return refuse(
                "a move to the header takes `fill match` with an arm for each constructor that lacks the field",
            );
        };
        if matches!(fill, Fill::Expr(_)) {
            return refuse(
                "the fill of a move to the header is a `match` whose arms are the constructors that lack the field",
            );
        }
        let built = self.built_for(run)?;
        let (ks, fty) = self.header_target(built.schema(), t, &others, &name)?;
        let filling = Filling {
            t,
            ctors: Some(ks),
            ty: &fty,
            fill,
        };
        let Filled {
            fun: filled,
            text,
            reads,
        } = self.fill(run, &filling)?;
        self.lift_grants(built.schema(), &filled.schema, t, c, f, fill, &reads);
        let maps = before.up_maps(run, t, &[(c, f)], f, &others, Some(fill));
        Ok(Applied {
            resolved: Resolved::Field(ResolvedField::Move {
                field: f,
                header: true,
                fill: Some(text),
            }),
            clauses: Vec::new(),
            maps,
        })
    }

    /// Returns the positions in `schema` of the constructors `others` of `t` and the type of its
    /// header field `name`. Refuse when the field does not resolve.
    pub(super) fn header_target(
        &self,
        schema: &Schema,
        t: u64,
        others: &[u64],
        name: &str,
    ) -> Res<(Vec<u32>, Ty)> {
        let def = self.def_in(schema, t).expect("the type");
        let ks: Vec<u32> = others
            .iter()
            .filter_map(|&o| self.ctor_index(schema, o))
            .collect();
        let fty = schema.ty(def).header().iter().find(|x| x.name == name);
        match fty {
            Some(x) => Ok((ks, x.ty.clone())),
            None => refuse("the moved field does not resolve"),
        }
    }

    /// Returns the maps of a move of field `f` of each `(c, f)` of `moved`, a constructor of `t`
    /// and its field, to header field `holder` over the declarations now, the constructors
    /// `others` taking `fill`.
    pub(super) fn up_maps(
        &self,
        run: &mut Run,
        t: u64,
        moved: &[(u64, u64)],
        holder: u64,
        others: &[u64],
        fill: Option<&Fill>,
    ) -> Maps {
        let refused = Fail::reason;
        let built = self.schema_now(run).map_err(refused)?;
        let schema = built.schema();
        let def = self.def_in(schema, t).expect("the type");
        let copied: Vec<CopiedField> = moved
            .iter()
            .map(|&(c, f)| {
                let k = self.ctor_index(schema, c).expect("the constructor");
                CopiedField {
                    ctor: k,
                    from: cat_field(f),
                    to: cat_field(holder),
                }
            })
            .collect();
        let Some(fty) = moved
            .first()
            .and_then(|&(_, f)| schema.ids().field_of(cat_field(f)))
            .map(|x| schema.ty(x.def()).field_def(x).ty.clone())
        else {
            return Err("a moved field the schema does not hold".to_string());
        };
        let mut maps = vec![RowMap::Copy { def, copied }];
        if let Some(fill) = fill
            && !others.is_empty()
        {
            let at: Vec<u32> = others
                .iter()
                .filter_map(|&o| self.ctor_index(schema, o))
                .collect();
            let filling = Filling {
                t,
                ctors: Some(at),
                ty: &fty,
                fill,
            };
            maps.push(self.fill_map(run, filling, holder).map_err(refused)?);
        }
        Ok(maps)
    }

    /// Take header field `f`, moved up from constructor `c` of `t`, from each grant covering a
    /// constructor other than `c` whose value `fill` does not carry whole from a field the
    /// grant covers, or carries where a field the grant does not cover decides between outcomes
    /// that differ for that constructor's rows, as `reads` gives them, or is read by a guard.
    /// `schema` resolves the grants and `filled` the fields of `reads`.
    fn lift_grants(
        &mut self,
        schema: &Schema,
        filled: &Schema,
        t: u64,
        c: u64,
        f: u64,
        fill: &Fill,
        reads: &FillReads,
    ) {
        let names = |fs: Vec<u64>| -> Vec<String> {
            fs.iter().map(|x| self.fields[x].name.clone()).collect()
        };
        let header = names(self.own_fields(t, None));
        let field_id = |d: u64, g: &str| {
            self.field_of(t, Some(d), g)
                .or_else(|| self.field_of(t, None, g))
        };
        let def = self.def_in(filled, t);
        let reaching = |d: u64| -> Vec<Option<Vec<u64>>> {
            let Fill::Match(arms) = fill else {
                return vec![None];
            };
            let (dn, source) = (&self.ctors[&d].name, names(self.own_fields(t, Some(d))));
            let k = self.ctor_index(filled, d);
            let decided = match (def, k.and_then(|k| Some((k, reads.get(&k)?)))) {
                (Some(def), Some((k, read))) => deciding(filled, def, &[k], read),
                _ => header.iter().chain(&source).cloned().collect(),
            };
            arms.iter()
                .filter(|a| fill_image(a).from.as_ref().is_none_or(|x| x == dn))
                .map(|a| {
                    let mut covered = vec![fill_image(a).field?];
                    covered.extend(decided.iter().cloned());
                    if a.guard.is_some() {
                        covered.extend(header.iter().chain(&source).cloned());
                    }
                    covered.iter().map(|g| field_id(d, g)).collect()
                })
                .collect()
        };
        let mut lost = Vec::new();
        for (k, g) in self.grants.iter().enumerate() {
            let (Granted::Read(target, fs) | Granted::Update(target, fs)) = &g.privilege else {
                continue;
            };
            if !fs.ids.contains(&f) {
                continue;
            }
            let carried = target
                .ctors(schema)
                .into_iter()
                .filter(|&d| d != c && self.ctors.contains_key(&d))
                .all(|d| {
                    let reaching = reaching(d);
                    !reaching.is_empty()
                        && reaching.iter().all(|covered| {
                            covered
                                .as_ref()
                                .is_some_and(|xs| xs.iter().all(|x| fs.ids.contains(x)))
                        })
                });
            if !carried {
                lost.push(k);
            }
        }
        for k in lost {
            if let Granted::Read(_, fs) | Granted::Update(_, fs) = &mut self.grants[k].privilege {
                fs.ids.retain(|&x| x != f);
            }
        }
    }

    pub(super) fn rekey(
        &mut self,
        run: &mut Run,
        r: u64,
        key: &[ast::Ident],
        carry: &[ast::FieldPath],
    ) -> Res<Applied> {
        let built = self.schema_now(run)?;
        let schema = built.schema();
        let resolving = Resolving::new(self, run.module());
        let rel = schema
            .ids()
            .relation_of(cat_rel(r))
            .expect("a held relation variable");
        let rname = schema.relation(rel).name.clone();
        let needed = carried_fields(schema, rel);
        let mut listed = Vec::new();
        let mut fields = Vec::new();
        for p in carry {
            let def = self
                .def_in(schema, resolving.ty(&p.ty)?)
                .expect("a held type");
            let entry = CarriedField {
                def,
                ctor: p.ctor.as_ref().map(|c| c.text.clone()),
                name: p.field.text.clone(),
            };
            if !needed.contains(&entry) {
                return refuse_at(
                    p.field.span,
                    format!(
                        "`{}` is not a field that references `{rname}`",
                        path_text(p)
                    ),
                );
            }
            let RecordPart { ty: t, ctor: c } = resolving.part(p)?;
            fields.push(self.field_of(t, c, &p.field.text).expect("a carried field"));
            listed.push(entry);
        }
        if let Some(CarriedField { def, ctor, name: f }) =
            needed.iter().find(|e| !listed.contains(e))
        {
            let t = &schema.ty(*def).name;
            let p = match ctor {
                Some(c) => format!("{t}.{c}.{f}"),
                None => format!("{t}.{f}"),
            };
            return refuse(format!(
                "`rekey relation {rname}` is refused: field `{p}` references `{rname}` and is not carried"
            ));
        }
        let maps = Ok(vec![RowMap::Rekey { relation: rel }]);
        let names: Vec<String> = key.iter().map(|x| x.text.clone()).collect();
        let printed = |ts: &[Term]| ts.iter().map(|t| t.print(self)).collect::<Vec<_>>();
        let same = self.relations[&r].clauses.iter().find_map(|c| match c {
            ClauseM::Key { id, fields, .. } if printed(fields) == names => *id,
            _ => None,
        });
        let key_id = same.unwrap_or_else(|| self.fresh(Space::Index));
        let held = self.relations.get_mut(&r).expect("the relation variable");
        let written = key.iter().map(|x| Term::text(&x.text)).collect();
        if !held.rekey(key_id, written, key.len() > 1) {
            return refuse(format!("`{rname}` declares no key"));
        }
        let (Some(first), Some(last)) = (key.first(), key.last()) else {
            return broken("a rekey to no key");
        };
        match self.build_adopting(&[], &run.ahead(self)) {
            Ok(after) => {
                self.relift(&after, Item::Relation(r))?;
            }
            Err(_) => {
                if !self.unlifted.contains(&Item::Relation(r)) {
                    self.unlifted.push(Item::Relation(r));
                }
            }
        }
        Ok(Applied {
            resolved: Resolved::Rekey {
                relation: r,
                key: key_id,
                fields: canonical_term(run.text(), first.span.to(last.span), &Names::default())
                    .map_err(|u| Fail::Broken(format!("a key does not resolve: {u:?}")))?,
            },
            clauses: fields
                .into_iter()
                .map(|field| Clause::Carry { field })
                .collect(),
            maps,
        })
    }
}
