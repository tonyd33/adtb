//! The normal forms `norm` returns, each built only by validating its terms.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{Error, FNS, MAIN, Normaliser, Root, RootBody};
use crate::elab::{AdhocCommand, AsSchema, Compiled, ProgramBody};
use crate::kernel::{self, Body, IndexField, IndexFieldAt, Invalid, Terms, Tm, Valid, Var};
use crate::schema::Schema;
use crate::types::*;

/// The normal forms of a schema's bodies, in one arena.
#[derive(Debug)]
pub struct NormalProgram {
    terms: Arc<Terms>,
    functions: Vec<Option<(Vec<Var>, Tm)>>,
    constraints: BTreeMap<ConstraintIdx, Tm>,
    checks: BTreeMap<CheckIdx, Tm>,
    domains: BTreeMap<TypeId, (Var, Tm)>,
    retags: BTreeMap<RelId, (Var, Tm)>,
    defaults: BTreeMap<(RelId, usize), Tm>,
    computed: BTreeMap<(RelId, usize), (Var, Tm)>,
    index_fields: BTreeMap<IndexFieldAt<RelId>, (Var, IndexField)>,
    aggregates: Vec<Option<NormalAggregate>>,
    /// Every body, by the object it belongs to, with the variables free in it; the parts of an
    /// aggregate under one root.
    bodies: Vec<RootBody>,
}

impl NormalProgram {
    /// Returns the normal form of every body of `p`, refused with the first term that breaks a
    /// typing invariant, is not closed over its body's variables, is not in normal form or sits
    /// where its kind may not, or with the first broken node of `p`'s arena or of the normal
    /// forms', charged to the first body.
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    pub(super) fn normalised(c: &Compiled<impl AsSchema>) -> Result<NormalProgram, Error> {
        let (schema, p) = (c.schema(), c.program());
        let mut n = Normaliser::new(c, p.terms());
        let mut functions = vec![None; p.functions().len()];
        let mut constraints = BTreeMap::new();
        let mut checks = BTreeMap::new();
        let mut domains = BTreeMap::new();
        let mut retags = BTreeMap::new();
        let mut defaults = BTreeMap::new();
        let mut computed = BTreeMap::new();
        let mut index_fields = BTreeMap::new();
        let mut aggregates: Vec<Option<NormalAggregate>> = std::iter::repeat_with(|| None)
            .take(p.aggregates().len())
            .collect();
        let mut bodies = Vec::new();
        for body in p.roots() {
            let root = body.root();
            match body {
                ProgramBody::Function(f, t) => {
                    let arity = schema.function(f).params.len().max(1);
                    let normal = n.function(root, FNS, t, arity)?;
                    if let Some((ps, t)) = &normal {
                        bodies.push(RootBody {
                            root,
                            body: *t,
                            free: ps.clone(),
                        });
                    }
                    functions[f.0 as usize] = normal;
                }
                ProgramBody::Constraint(c, t) => {
                    let t = n.root(root, t)?;
                    bodies.push(RootBody {
                        root,
                        body: t,
                        free: vec![],
                    });
                    constraints.insert(c, t);
                }
                ProgramBody::Check(c, t) => {
                    let t = n.root(root, t)?;
                    bodies.push(RootBody {
                        root,
                        body: t,
                        free: vec![],
                    });
                    checks.insert(c, t);
                }
                ProgramBody::Domain(d, v, t) => {
                    let x = n.free_var(MAIN, v);
                    let t = n.root(root, t)?;
                    bodies.push(RootBody {
                        root,
                        body: t,
                        free: vec![x],
                    });
                    domains.insert(d, (x, t));
                }
                ProgramBody::Retag(r, t) => {
                    let (x, t) = n.row_function(root, t)?;
                    bodies.push(RootBody {
                        root,
                        body: t,
                        free: vec![x],
                    });
                    retags.insert(r, (x, t));
                }
                ProgramBody::Default(r, i, t) => {
                    let t = n.root(root, t)?;
                    bodies.push(RootBody {
                        root,
                        body: t,
                        free: vec![],
                    });
                    defaults.insert((r, i), t);
                }
                ProgramBody::Computed(r, i, v, t) => {
                    let x = n.free_var(MAIN, v);
                    let t = n.root(root, t)?;
                    bodies.push(RootBody {
                        root,
                        body: t,
                        free: vec![x],
                    });
                    computed.insert((r, i), (x, t));
                }
                ProgramBody::IndexField(r, i, j, f) => {
                    let (x, value) = n.row_function(root, f.value)?;
                    bodies.push(RootBody {
                        root,
                        body: value,
                        free: vec![x],
                    });
                    let path = f.path.clone();
                    index_fields.insert(
                        IndexFieldAt {
                            of: r,
                            index: i,
                            field: j,
                        },
                        (x, IndexField { value, path }),
                    );
                }
                ProgramBody::ViewIndexField(_, _, _, f) => {
                    let (x, value) = n.row_function(root, f.value)?;
                    bodies.push(RootBody {
                        root,
                        body: value,
                        free: vec![x],
                    });
                }
                ProgramBody::Aggregate(i, a) => {
                    let init = n.root(root, a.init)?;
                    let step = n.function(root, MAIN, a.step, 2)?;
                    let merge = n.function(root, MAIN, a.merge, 2)?;
                    let finish = n.function(root, MAIN, a.finish, 1)?;
                    if let (Some(step), Some(merge), Some(finish)) = (step, merge, finish) {
                        bodies.push(RootBody {
                            root,
                            body: init,
                            free: vec![],
                        });
                        for (vs, t) in [&step, &merge, &finish] {
                            bodies.push(RootBody {
                                root,
                                body: *t,
                                free: vs.clone(),
                            });
                        }
                        aggregates[i] = Some(NormalAggregate {
                            init,
                            step,
                            merge,
                            finish,
                        });
                    }
                }
            }
        }
        let program = NormalProgram {
            terms: Arc::new(n.out),
            functions,
            constraints,
            checks,
            domains,
            retags,
            defaults,
            computed,
            index_fields,
            aggregates,
            bodies,
        };
        for RootBody {
            root,
            body: t,
            free,
        } in &program.bodies
        {
            normal(schema, &program.terms, *root, &[(*t, free.clone())])?;
        }
        if let Some(RootBody { root, .. }) = program.bodies.first() {
            unbroken(schema, *root, &[p.terms(), &program.terms])?;
        }
        Ok(program)
    }

    pub fn terms(&self) -> &Terms {
        &self.terms
    }

    pub fn valid(&self) -> Valid<'_> {
        Valid::trusted(&self.terms)
    }

    /// Returns each function's parameters and normalised body; `None` for Wasm and host
    /// functions and for a function that takes or returns a function.
    pub fn functions(&self) -> &[Option<(Vec<Var>, Tm)>] {
        &self.functions
    }

    pub fn domains(&self) -> &BTreeMap<TypeId, (Var, Tm)> {
        &self.domains
    }

    /// Returns each `on delete retag` new value over the referrer's row.
    pub fn retags(&self) -> &BTreeMap<RelId, (Var, Tm)> {
        &self.retags
    }

    pub fn defaults(&self) -> &BTreeMap<(RelId, usize), Tm> {
        &self.defaults
    }

    pub fn computed(&self) -> &BTreeMap<(RelId, usize), (Var, Tm)> {
        &self.computed
    }

    /// Returns each index field, its value a body over the row's variable.
    pub fn index_fields(&self) -> &BTreeMap<IndexFieldAt<RelId>, (Var, IndexField)> {
        &self.index_fields
    }

    /// Returns each user-defined aggregate's parts; `None` for one that did not check or whose
    /// parts are not first-order.
    pub fn aggregates(&self) -> &[Option<NormalAggregate>] {
        &self.aggregates
    }

    /// Returns the normal form of constraint `c`; `None` when it has none.
    pub fn constraint(&self, c: ConstraintIdx) -> Option<Tm> {
        self.constraints.get(&c).copied()
    }

    /// Returns the normal form of row check `c`; `None` when it has none.
    pub fn check(&self, c: CheckIdx) -> Option<Tm> {
        self.checks.get(&c).copied()
    }

    pub fn constraints(&self) -> impl Iterator<Item = (ConstraintIdx, Tm)> + '_ {
        self.constraints.iter().map(|(&c, &t)| (c, t))
    }

    pub fn checks(&self) -> impl Iterator<Item = (CheckIdx, Tm)> + '_ {
        self.checks.iter().map(|(&c, &t)| (c, t))
    }

    /// Returns each user-defined aggregate's init, step, merge and finish bodies; `None` for one
    /// with none.
    pub fn aggregate_parts(&self) -> impl Iterator<Item = Option<[Tm; 4]>> + '_ {
        self.aggregates.iter().map(|a| {
            a.as_ref()
                .map(|a| [a.init, a.step.1, a.merge.1, a.finish.1])
        })
    }

    /// Returns every body of the program with the variables free in it.
    pub fn roots(&self) -> Vec<(Tm, Vec<Var>)> {
        self.bodies()
            .into_iter()
            .map(|RootBody { body: t, free, .. }| (t, free))
            .collect()
    }

    /// Returns every body of the program with the object it belongs to and the variables free in it.
    pub fn bodies(&self) -> Vec<RootBody> {
        self.bodies.clone()
    }
}

/// The normal forms of a user-defined aggregate's parts, each over its variables.
#[derive(Debug)]
pub struct NormalAggregate {
    init: Tm,
    step: (Vec<Var>, Tm),
    merge: (Vec<Var>, Tm),
    finish: (Vec<Var>, Tm),
}

impl NormalAggregate {
    pub fn init(&self) -> Tm {
        self.init
    }

    pub fn step(&self) -> &(Vec<Var>, Tm) {
        &self.step
    }

    pub fn merge(&self) -> &(Vec<Var>, Tm) {
        &self.merge
    }

    pub fn finish(&self) -> &(Vec<Var>, Tm) {
        &self.finish
    }
}

/// The normal forms of the items of ad hoc text.
#[derive(Debug)]
pub struct NormalAdhoc {
    terms: Arc<Terms>,
    items: Vec<Tm>,
    commands: Vec<AdhocCommand>,
    params: BTreeMap<String, Var>,
}

/// The parts of a [`NormalAdhoc`].
#[derive(Debug)]
pub struct AdhocParts {
    pub terms: Terms,
    pub items: Vec<Tm>,
    pub commands: Vec<AdhocCommand>,
    pub params: BTreeMap<String, Var>,
}

impl NormalAdhoc {
    /// Returns the text of `parts`, refused with the first term that breaks a typing invariant,
    /// is not closed over the text's parameters, is not in normal form or sits where its kind
    /// may not, charged to its item or command, or, for a text with an item or a command, with
    /// the first broken node of `inputs` or of the normal forms' arena.
    pub(super) fn validated(
        schema: &Schema,
        inputs: &[&Terms],
        parts: AdhocParts,
    ) -> Result<NormalAdhoc, Error> {
        let AdhocParts {
            terms,
            items,
            commands,
            params,
        } = parts;
        let adhoc = NormalAdhoc {
            terms: Arc::new(terms),
            items,
            commands,
            params,
        };
        let first = match (adhoc.items.is_empty(), adhoc.commands.is_empty()) {
            (false, _) => Some(Root::Item(0)),
            (true, false) => Some(Root::Command(0)),
            (true, true) => None,
        };
        if let Some(root) = first {
            let mut arenas = inputs.to_vec();
            arenas.push(&adhoc.terms);
            unbroken(schema, root, &arenas)?;
        }
        let free: Vec<Var> = adhoc.params.values().copied().collect();
        for (i, t) in adhoc.items.iter().enumerate() {
            normal(schema, &adhoc.terms, Root::Item(i), &[(*t, free.clone())])?;
        }
        for (i, c) in adhoc.commands.iter().enumerate() {
            let roots: Vec<(Tm, Vec<Var>)> = c
                .command
                .terms()
                .into_iter()
                .map(|t| (t, free.clone()))
                .collect();
            normal(schema, &adhoc.terms, Root::Command(i), &roots)?;
        }
        Ok(adhoc)
    }

    pub fn terms(&self) -> &Terms {
        &self.terms
    }

    pub fn valid(&self) -> Valid<'_> {
        Valid::trusted(&self.terms)
    }

    pub fn items(&self) -> &[Tm] {
        &self.items
    }

    /// Returns each command, its terms normalised.
    pub fn commands(&self) -> &[AdhocCommand] {
        &self.commands
    }

    pub fn params(&self) -> &BTreeMap<String, Var> {
        &self.params
    }

    pub fn into_parts(self) -> AdhocParts {
        AdhocParts {
            terms: Arc::unwrap_or_clone(self.terms),
            items: self.items,
            commands: self.commands,
            params: self.params,
        }
    }

    /// Returns each item and each term of a command, its parameters free in it.
    pub fn roots(&self) -> Vec<(Tm, Vec<Var>)> {
        let free: Vec<Var> = self.params.values().copied().collect();
        self.items
            .iter()
            .copied()
            .chain(self.commands.iter().flat_map(|c| c.command.terms()))
            .map(|t| (t, free.clone()))
            .collect()
    }
}

/// The normal form of a registered query's or transaction's body over its parameters.
#[derive(Debug)]
pub struct NormalQuery {
    terms: Arc<Terms>,
    params: Vec<Var>,
    body: Tm,
}

/// The parts of a normal query.
#[derive(Debug)]
pub struct QueryParts {
    pub terms: Terms,
    pub params: Vec<Var>,
    pub body: Tm,
}

impl NormalQuery {
    /// Returns `body` of `terms` over `params` as a normal form, refused with the first term
    /// that breaks a typing invariant, is not closed over `params`, is not in normal form or
    /// sits where its kind may not, with the first broken node of `terms`, or when `body`
    /// expands past this build's limits.
    pub fn validated(
        schema: &Schema,
        terms: Terms,
        params: Vec<Var>,
        body: Tm,
    ) -> Result<NormalQuery, Error> {
        unbroken(schema, Root::Query, &[&terms])?;
        normal(schema, &terms, Root::Query, &[(body, params.clone())])?;
        super::limit::within_run_bound(&terms, [(Root::Query, body)])?;
        Ok(NormalQuery {
            terms: Arc::new(terms),
            params,
            body,
        })
    }

    pub fn terms(&self) -> &Terms {
        &self.terms
    }

    pub fn valid(&self) -> Valid<'_> {
        Valid::trusted(&self.terms)
    }

    pub fn params(&self) -> &[Var] {
        &self.params
    }

    pub fn body(&self) -> Tm {
        self.body
    }

    pub fn into_parts(self) -> QueryParts {
        QueryParts {
            terms: Arc::unwrap_or_clone(self.terms),
            params: self.params,
            body: self.body,
        }
    }
}

/// Fail with the first broken node any of `arenas` records, charged to `root`.
fn unbroken(schema: &Schema, root: Root, arenas: &[&Terms]) -> Result<(), Error> {
    for terms in arenas {
        if let Some(e) = terms.broken() {
            return Err(Error::invalid(schema, root, terms, e.clone()));
        }
    }
    Ok(())
}

/// Fail, charged to `root`, on a function's body whose type is not within the function's declared
/// result, or on the first term reachable from `roots` that breaks a typing invariant, reads a
/// variable nothing binds, is not in normal form, or sits where its kind may not in a body of
/// `root`.
fn normal(
    schema: &Schema,
    terms: &Terms,
    root: Root,
    roots: &[(Tm, Vec<Var>)],
) -> Result<(), Error> {
    let at = match root {
        Root::Constraint(_) => Body::Constraint,
        Root::Function(f) => Body::Generic(schema.functions[f.0 as usize].type_params.len() as u32),
        Root::Domain(d) => Body::Generic(schema.ty(d).params.len() as u32),
        Root::Aggregate(i) => {
            let a = &schema.aggregates[i];
            let tys = a.params.iter().map(|(_, t)| t).chain([&a.result, &a.state]);
            Body::Generic(tys.map(Ty::params_named).max().unwrap_or(0))
        }
        Root::Query => Body::Generic(
            roots
                .iter()
                .flat_map(|(_, free)| free.iter().map(|v| terms.var_info(*v).ty.params_named()))
                .max()
                .unwrap_or(0),
        ),
        Root::Check(_)
        | Root::Retag(_)
        | Root::Default(..)
        | Root::Computed(..)
        | Root::IndexField(..)
        | Root::ViewIndexField(..)
        | Root::Item(_)
        | Root::Command(_) => Body::Plain,
    };
    let tops: Vec<Tm> = roots.iter().map(|(t, _)| *t).collect();
    if let Root::Function(f) = root
        && !crate::schema::subtype(schema, terms.ty(tops[0]), &schema.function(f).result)
    {
        let e = Invalid::new(
            tops[0],
            "its type is not within its function's result".into(),
        );
        return Err(Error::invalid(schema, root, terms, e));
    }
    kernel::validate_bounded(schema, terms, roots, root.bounds(schema))
        .and_then(|()| kernel::validate_normal(schema, terms, roots))
        .and_then(|()| kernel::validate_placed(terms, &tops, at))
        .map_err(|e: Invalid| Error::invalid(schema, root, terms, e))
}
