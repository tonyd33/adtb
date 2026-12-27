use super::*;
use crate::kernel::{CaseArm, Extent, Typed};
use crate::limit::{self, Pass};
use crate::schema::{sum_sel, sum_selected};
use crate::types::{Ctors, Fields, SumClass};

/// The anonymous sums of the statement being checked: one class per constructor occurrence,
/// united by each join the statement makes.
#[derive(Default)]
pub(super) struct Sums {
    /// Each class's parent, a class its own root.
    parents: Vec<SumClass>,
    classes: Vec<Class>,
    /// Each class a join under way changed, with the parent and the class it had before.
    before: Vec<(SumClass, SumClass, Class)>,
    /// By class, what a union of it into another changes: each term and variable of the statement
    /// before `scanned` whose type holds a sum of it.
    holders: Vec<Vec<Typed>>,
    scanned: Extent,
    /// The first term and variable of the statement.
    start: Extent,
}

#[derive(Clone)]
struct Class {
    ctors: Ctors,
    /// Whether the class is a sum written in a type, to which no join adds a constructor.
    fixed: bool,
}

/// The times a union of two classes copies what they hold.
const UNITE_COPIES: usize = 8;

impl Sums {
    /// Begin a statement whose first term and variable are `tm` and `var`.
    pub(super) fn begin(&mut self, tm: usize, var: usize) {
        self.start = Extent {
            terms: tm,
            vars: var,
        };
        self.scanned = Extent {
            terms: tm,
            vars: var,
        };
    }

    pub(super) fn parents(&self) -> &[SumClass] {
        &self.parents
    }

    fn find(&self, c: SumClass) -> SumClass {
        class_root(&self.parents, c)
    }

    /// Record what `c` is before a join changes it.
    fn keep(&mut self, c: SumClass) {
        let (parent, class) = (self.parents[c.index()], self.classes[c.index()].clone());
        self.before.push((c, parent, class));
    }

    /// Returns the classes the join under way united with another, that each had been a root.
    fn united(&self) -> Vec<SumClass> {
        let gone =
            |(c, parent, _): &&(SumClass, SumClass, Class)| self.parents[c.index()] != *parent;
        self.before.iter().filter(gone).map(|b| b.0).collect()
    }

    /// Give each class the join under way changed what it had before.
    fn restore(&mut self) {
        while let Some((c, parent, class)) = self.before.pop() {
            self.parents[c.index()] = parent;
            self.classes[c.index()] = class;
        }
    }

    fn class(&self, c: SumClass) -> &Class {
        &self.classes[self.find(c).index()]
    }
}

/// Returns the form of `ctors`'s class at `into` that selects the constructors `ctors` and `sel`
/// select.
fn view(ctors: &Ctors, sel: &Option<CtorSet>, into: Ctors) -> Ty {
    let names = sum_selected(ctors, sel);
    Ty::Sum {
        sel: sum_sel(&into, &names),
        ctors: into,
    }
}

impl Checker<'_> {
    /// Returns a constructor `name` with `fields` written at `span`, the one constructor of a new
    /// class.
    pub(super) fn open_sum(&mut self, name: &str, fields: Fields, span: Span) -> Ty {
        let c = SumClass::new(self.sums.classes.len() as u32);
        let ctors = Ctors::open([(name.to_string(), fields)], Some(c)).written_at(span.start);
        self.sums.parents.push(c);
        self.sums.holders.push(Vec::new());
        self.sums.classes.push(Class {
            ctors: ctors.clone(),
            fixed: false,
        });
        Ty::Sum { ctors, sel: None }
    }

    /// Returns `ty` with each sum still being inferred at the constructors its class holds now, or
    /// as it is where the spend of the text runs out.
    pub(super) fn current(&self, ty: &Ty) -> Ty {
        if !mentions_open(ty) {
            return ty.clone();
        }
        map_sums(ty, &mut |ctors, sel| {
            let into = match ctors.class() {
                Some(c) => {
                    if !self.pays_for(c) {
                        return Ty::Sum {
                            ctors: ctors.clone(),
                            sel: sel.clone(),
                        };
                    }
                    let r = self.sums.find(c);
                    (self.sums.class(r).ctors.map(|t| self.current(t))).of_class(Some(r))
                }
                None => ctors.map(|t| self.current(t)),
            };
            view(ctors, sel, into)
        })
    }

    /// Charge writing out the constructors of class `c`, whose fields may hold sums themselves, so
    /// that a type is written out only as far as the text pays for. Returns whether it pays; the
    /// checker meets the refusal at its next charge.
    fn pays_for(&self, c: SumClass) -> bool {
        let ctors = &self.sums.class(c).ctors;
        let fields: usize = ctors.iter().map(|(_, fs)| fs.len()).sum();
        limit::charge(Pass::Check, 1 + ctors.len() + fields).is_ok()
    }

    /// Returns `ty` with each sum still being inferred at the constructors its class holds, as a
    /// sum no longer inferred, or as it is where the spend of the text runs out.
    pub(super) fn closed(&self, ty: &Ty) -> Ty {
        map_sums(ty, &mut |ctors, sel| {
            let all = match ctors.class() {
                Some(c) if self.pays_for(c) => &self.sums.class(c).ctors,
                Some(_) => {
                    return Ty::Sum {
                        ctors: ctors.clone(),
                        sel: sel.clone(),
                    };
                }
                None => ctors,
            };
            view(ctors, sel, all.map(|t| self.closed(t)).of_class(None))
        })
    }

    pub(super) fn subtype(&self, a: &Ty, b: &Ty) -> bool {
        subtype(self.schema, &self.current(a), &self.current(b))
    }

    /// Returns the join of `a` and `b`, where one exists, uniting the classes of the sums still
    /// being inferred at each position the two share.
    pub(super) fn join(&mut self, a: &Ty, b: &Ty, span: Span) -> R<Option<Ty>> {
        if !mentions_open(a) && !mentions_open(b) {
            return Ok(join(self.schema, a, b));
        }
        self.find_holders().map_err(|s| s.at(span))?;
        let joined = self.joined(a, b, span);
        let gone = match joined {
            Ok(Some(_)) => self.sums.united(),
            _ => Vec::new(),
        };
        if gone.is_empty() {
            self.sums.restore();
        }
        self.sums.before.clear();
        for q in gone {
            let held = std::mem::take(&mut self.sums.holders[q.index()]);
            for &at in &held {
                let nodes: usize = self.terms.types_of(at).map(Ty::nodes).sum();
                limit::charge(Pass::Check, nodes).map_err(|s| s.at(span))?;
                let parents = &self.sums.parents;
                self.terms.map_types_of(at, |t| root_classes(t, parents));
            }
            let root = self.sums.find(q);
            self.sums.holders[root.index()].extend(held);
        }
        joined
    }

    /// Record in the holders of its class each term and variable added since the last call.
    fn find_holders(&mut self) -> Result<(), limit::Spent> {
        let Extent { terms, vars } = self.sums.scanned;
        self.sums.scanned = Extent {
            terms: self.terms.len(),
            vars: self.terms.var_count(),
        };
        let terms = (terms..self.terms.len()).map(|t| Typed::Term(Tm(t as u32)));
        let vars = (vars..self.terms.var_count()).map(|x| Typed::Var(Var(x as u32)));
        for at in terms.chain(vars) {
            let mut classes = BTreeSet::new();
            for ty in self.terms.types_of(at) {
                limit::charge(Pass::Check, ty.nodes())?;
                ty.each_class(&mut |c| {
                    classes.insert(self.sums.find(c).index());
                });
            }
            for c in classes {
                self.sums.holders[c].push(at);
            }
        }
        Ok(())
    }

    fn joined(&mut self, a: &Ty, b: &Ty, span: Span) -> R<Option<Ty>> {
        let (a, b) = (self.current(a), self.current(b));
        if !mentions_open(&a) && !mentions_open(&b) {
            return Ok(join(self.schema, &a, &b));
        }
        let joined = match (&a, &b) {
            (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 }) => {
                let c = match (x.class(), y.class()) {
                    (Some(p), Some(q)) => self.unite(p, q, span)?,
                    (Some(p), None) => self.fix_class(p, y),
                    (None, Some(q)) => self.fix_class(q, x),
                    (None, None) => None,
                };
                c.map(|c| {
                    let mut names = sum_selected(x, s1);
                    names.extend(sum_selected(y, s2));
                    let into = self.current(&Ty::Sum {
                        ctors: Ctors::open([], Some(c)),
                        sel: None,
                    });
                    let Ty::Sum { ctors, .. } = into else {
                        unreachable!("a class resolves to a sum")
                    };
                    Ty::Sum {
                        sel: sum_sel(&ctors, &names),
                        ctors,
                    }
                })
            }
            (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => {
                self.joined(x, y, span)?.map(|t| match (&a, &b) {
                    (Ty::NonEmpty(_), Ty::NonEmpty(_)) => Ty::NonEmpty(Box::new(t)),
                    _ => Ty::Set(Box::new(t)),
                })
            }
            (Ty::Record(xs), Ty::Record(ys)) if xs.len() == ys.len() => {
                let mut fields = Vec::new();
                for ((n, x), (m, y)) in xs.iter().zip(ys) {
                    if n != m {
                        return Ok(None);
                    }
                    match self.same_or_united(x, y, span)? {
                        Some(t) => fields.push((n.clone(), t)),
                        None => return Ok(None),
                    }
                }
                Some(Ty::Record(Fields::new(fields).written_as(xs)))
            }
            (
                Ty::Data {
                    def: d1,
                    args: a1,
                    ctors: c1,
                },
                Ty::Data {
                    def: d2,
                    args: a2,
                    ctors: c2,
                },
            ) if d1 == d2 => {
                let mut args = Vec::new();
                for (i, (x, y)) in a1.iter().zip(a2).enumerate() {
                    if !occurs_in_field(self.schema, *d1, i as u32) {
                        args.push(x.clone());
                        continue;
                    }
                    match self.joined(x, y, span)? {
                        Some(t) => args.push(t),
                        None => return Ok(None),
                    }
                }
                let ctors = match (c1, c2) {
                    (Some(x), Some(y)) => {
                        let mut u: CtorSet = x.iter().chain(y).copied().collect();
                        u.sort_unstable();
                        u.dedup();
                        self.schema.normalize_ctors(*d1, u)
                    }
                    _ => None,
                };
                Some(Ty::Data {
                    def: *d1,
                    args,
                    ctors,
                })
            }
            (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => {
                match (
                    self.same_or_united(p1, p2, span)?,
                    self.joined(r1, r2, span)?,
                ) {
                    (Some(p), Some(r)) => Some(Ty::Fn(Box::new(p), Box::new(r))),
                    _ => return Ok(None),
                }
            }
            (Ty::Group(k1, v1), Ty::Group(k2, v2)) => {
                match (self.joined(k1, k2, span)?, self.joined(v1, v2, span)?) {
                    (Some(k), Some(v)) => Some(Ty::Group(Box::new(k), Box::new(v))),
                    _ => return Ok(None),
                }
            }
            (Ty::Tag(x), Ty::Tag(y)) => self
                .same_or_united(x, y, span)?
                .map(|t| Ty::Tag(Box::new(t))),
            _ => join(self.schema, &a, &b),
        };
        Ok(joined.map(|t| self.current(&t)))
    }

    /// Returns the type of a position that holds `a` and `b`, which must be equal but for the
    /// classes of the sums still being inferred, which are united.
    fn same_or_united(&mut self, a: &Ty, b: &Ty, span: Span) -> R<Option<Ty>> {
        if !mentions_open(a) && !mentions_open(b) {
            let equal = subtype(self.schema, a, b) && subtype(self.schema, b, a);
            return Ok(equal.then(|| a.first_written(b)));
        }
        self.joined(a, b, span)
    }

    /// Unite classes `p` and `q`, joining the fields of each constructor both hold. Returns the
    /// united class, `None` when a constructor's fields have no join or a fixed class would grow.
    fn unite(&mut self, p: SumClass, q: SumClass, span: Span) -> R<Option<SumClass>> {
        let (p, q) = (self.sums.find(p), self.sums.find(q));
        if p == q {
            return Ok(Some(p));
        }
        let (mine, theirs) = (
            self.sums.class(p).ctors.clone(),
            self.sums.class(q).ctors.clone(),
        );
        let fixed = self.sums.class(p).fixed || self.sums.class(q).fixed;
        let nodes = |ctors: &Ctors| {
            let fields =
                |(_, fs): &(String, Fields)| fs.iter().map(|(_, t)| t.nodes()).sum::<usize>();
            ctors.len() + ctors.iter().map(fields).sum::<usize>()
        };
        limit::charge(Pass::Check, UNITE_COPIES * (nodes(&mine) + nodes(&theirs)))
            .map_err(|s| s.at(span))?;
        // The class more terms hold stays, so that fewer types change.
        let held = |c: SumClass| self.sums.holders[c.index()].len();
        let (p, q) = if held(q) > held(p) { (q, p) } else { (p, q) };
        self.sums.keep(p);
        self.sums.keep(q);
        self.sums.parents[q.index()] = p;
        let first = mine.first_written(&theirs);
        if fixed && (first.len() != mine.len() || first.len() != theirs.len()) {
            return Ok(None);
        }
        let mut united: Vec<Fields> = Vec::new();
        for (c, fs) in &first {
            let (Some(xs), Some(ys)) = (mine.named(c), theirs.named(c)) else {
                united.push(fs.clone());
                continue;
            };
            if xs.len() != ys.len() {
                return Ok(None);
            }
            let mut merged = Vec::new();
            for ((n, x), (m, y)) in xs.iter().zip(ys) {
                if n != m {
                    return Ok(None);
                }
                match self.same_or_united(x, y, span)? {
                    Some(t) => merged.push((n.clone(), t)),
                    None => return Ok(None),
                }
            }
            united.push(Fields::new(merged).written_as(fs));
        }
        let ctors = first.with_fields(united).of_class(Some(p));
        self.sums.classes[p.index()].ctors = ctors.clone();
        self.sums.classes[p.index()].fixed = fixed;
        for (c, fs) in &ctors {
            for (f, t) in fs {
                if self.reaches(t, p) {
                    let names: Vec<String> = ctors.iter().map(|(c, _)| format!("`{c}`")).collect();
                    return Err(diag(
                        span,
                        format!(
                            "the anonymous sum of {} holds itself in field `{f}` of `{c}`",
                            names.join(" and ")
                        ),
                    ));
                }
            }
        }
        Ok(Some(p))
    }

    /// Fix class `p` at the written sum `to`, which holds each of its constructors at equal
    /// fields. Returns `p`, `None` when `to` does not hold one of them or `p` is fixed elsewhere.
    fn fix_class(&mut self, p: SumClass, to: &Ctors) -> Option<SumClass> {
        let p = self.sums.find(p);
        let class = self.sums.class(p);
        let held = class.ctors.iter().all(|(c, fs)| {
            to.iter().any(|(d, gs)| {
                c == d
                    && fs.len() == gs.len()
                    && fs.iter().zip(gs).all(|((n, x), (m, y))| {
                        let x = self.current(x);
                        n == m && subtype(self.schema, &x, y) && subtype(self.schema, y, &x)
                    })
            })
        });
        if !held || class.fixed && class.ctors.len() != to.len() {
            return None;
        }
        let to = to.first_written(&class.ctors).of_class(Some(p));
        self.sums.keep(p);
        self.sums.classes[p.index()].ctors = to;
        self.sums.classes[p.index()].fixed = true;
        Some(p)
    }

    /// Returns whether a value of `ty` can hold a value of class `p`, looking into each class once.
    fn reaches(&self, ty: &Ty, p: SumClass) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo = vec![ty];
        while let Some(t) = todo.pop() {
            if let Ty::Sum { ctors, .. } = t
                && let Some(c) = ctors.class().map(|c| self.sums.find(c))
            {
                if c == p {
                    return true;
                }
                if seen.insert(c.index()) {
                    let held = self.sums.class(c).ctors.iter();
                    todo.extend(held.flat_map(|(_, fs)| fs.iter().map(|(_, t)| t)));
                }
            }
            todo.extend(t.children());
        }
        false
    }

    /// Give every term and variable of the statement its type with each sum still being inferred
    /// closed, each constructor and case arm renumbered in it, and forget the classes.
    pub(super) fn close_sums(&mut self) {
        if self.sums.parents.is_empty() {
            return;
        }
        let Extent {
            terms: tm,
            vars: var,
        } = self.sums.start;
        let closed = |terms: &Terms, t: Tm| -> (Kind, Ty) {
            let old = terms.ty(t);
            let ty = self.closed(old);
            let index = |of: &Ty, into: &Ty, c: u32| -> u32 {
                let (Ty::Sum { ctors: from, .. }, Ty::Sum { ctors: to, .. }) = (of, into) else {
                    return c;
                };
                to.iter()
                    .position(|(d, _)| *d == from[c as usize].0)
                    .expect("a class holds every constructor of its forms") as u32
            };
            let kind = match terms.kind(t) {
                Kind::Ctor { ctor, fields } => Kind::Ctor {
                    ctor: index(old, &ty, *ctor),
                    fields: fields.clone(),
                },
                Kind::Case { scrutinee, arms } => {
                    let of = terms.ty(*scrutinee);
                    let into = self.closed(of);
                    let mut arms: Vec<CaseArm<Tm>> = arms
                        .iter()
                        .map(
                            |&CaseArm {
                                 ctor: c,
                                 var: x,
                                 body: b,
                             }| CaseArm {
                                ctor: index(of, &into, c),
                                var: x,
                                body: b,
                            },
                        )
                        .collect();
                    arms.sort_by_key(|a| a.ctor);
                    Kind::Case {
                        scrutinee: *scrutinee,
                        arms,
                    }
                }
                Kind::Call {
                    func,
                    type_args,
                    args,
                    site,
                } => Kind::Call {
                    func: *func,
                    type_args: type_args.iter().map(|t| self.closed(t)).collect(),
                    args: args.clone(),
                    site: *site,
                },
                Kind::Restrict(e, set) => {
                    let of = elem(terms.ty(*e)).cloned().unwrap_or(Ty::Unit);
                    let into = self.closed(&of);
                    let mut set: CtorSet = set.iter().map(|&c| index(&of, &into, c)).collect();
                    set.sort_unstable();
                    Kind::Restrict(*e, set)
                }
                k => k.clone(),
            };
            (kind, ty)
        };
        let (kinds, vars) = (
            (tm..self.terms.len())
                .map(|t| closed(&self.terms, Tm(t as u32)))
                .collect::<Vec<_>>(),
            self.terms
                .vars()
                .skip(var)
                .map(|v| self.closed(&v.ty))
                .collect::<Vec<_>>(),
        );
        self.terms.retype(tm, var, kinds, vars);
        self.sums.classes.clear();
        self.sums.parents.clear();
        self.sums.holders.clear();
    }
}
