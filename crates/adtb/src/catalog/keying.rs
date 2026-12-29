use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::kernel::{IndexFieldAt, PathStep, Terms, Tm, Valid, Var};
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::Schema;
use adtb_lang::types::{RelId, Ty};

use crate::exec::{self, Conv, Val, conv, from_stored_row, to_key};
use crate::key::{KeySchema, KeyType, Value};
use crate::plan::Element;

use super::hosts::classify;
use super::rows::{IndexSpec, at_path, path_steps};
use super::{Broken, Error};
use crate::exec::RowStep;

/// How the rows of a relation's constructors are keyed in one index.
#[derive(Clone, Debug)]
pub(crate) struct IndexKeys {
    /// The parts of the key of a row, by constructor position.
    ctors: BTreeMap<u32, Ctor>,
}

#[derive(Clone, Debug)]
struct Ctor {
    parts: Vec<Part>,
    /// How each stored field of a row becomes a value an expression reads; empty when no part is
    /// one.
    convs: Vec<Conv>,
    /// The positions of the fields the key reads.
    reads: BTreeSet<usize>,
}

#[derive(Clone, Debug)]
enum Part {
    /// The value the steps reach, when every value on the way holds the constructor a step
    /// names.
    At(Vec<RowStep>),
    Expr(exec::Scalar),
}

impl IndexKeys {
    /// Returns the keying of an index of `rel` over `ctors` whose key is `elements`.
    ///
    /// Errors:
    /// - The executor cannot compile an expression element.
    /// - `exec::Error::Internal` if an element is derived and `normal`, the normal program of
    ///   `schema`, is `None` or a path names no field or constructor.
    pub(crate) fn new(
        schema: &Schema,
        normal: Option<&NormalProgram>,
        rel: RelId,
        ctors: &[u32],
        elements: &[Element],
    ) -> Result<IndexKeys, exec::Error> {
        let mut out = BTreeMap::new();
        for &c in ctors {
            let row = exec::row(schema, rel, c);
            let mut parts = Vec::new();
            let mut reads = BTreeSet::new();
            for e in elements {
                match derived(normal, rel, e)? {
                    Derived::Path(path) => {
                        let (steps, _) = path_steps(schema, &row, &path)?;
                        if let Some(RowStep::Field(i)) = steps.first() {
                            reads.insert(*i);
                        }
                        parts.push(Part::At(steps));
                    }
                    Derived::Expr(terms, x, body) => {
                        match fields_read(terms.terms(), body, x) {
                            Some(names) => reads.extend(
                                row.iter()
                                    .enumerate()
                                    .filter(|(_, (n, _))| names.contains(n))
                                    .map(|(i, _)| i),
                            ),
                            None => reads.extend(0..row.len()),
                        }
                        parts.push(Part::Expr(exec::Scalar::new(schema, terms, x, body)?));
                    }
                }
            }
            let evaluates = parts.iter().any(|part| matches!(part, Part::Expr(_)));
            let convs = match evaluates {
                true => row.iter().map(|(_, t)| conv(schema, t)).collect(),
                false => Vec::new(),
            };
            out.insert(
                c,
                Ctor {
                    parts,
                    convs,
                    reads,
                },
            );
        }
        Ok(IndexKeys { ctors: out })
    }

    /// Bind the host function bodies of `hosts` to the calls its expression elements make.
    pub(crate) fn set_hosts(&mut self, hosts: &Arc<exec::Hosts>) {
        for ctor in self.ctors.values_mut() {
            for part in &mut ctor.parts {
                if let Part::Expr(scalar) = part {
                    scalar.set_hosts(hosts.clone());
                }
            }
        }
    }

    /// Returns the key of stored row `row` of constructor `c`, its components of types `types`,
    /// or `None` when the index holds no entry for it: it is not over `c`, or a value on a path
    /// holds another constructor than the path names.
    ///
    /// Errors:
    /// - An expression element faults on the row.
    /// - `exec::Error::Corrupt` if the row does not have the shape a path gives it.
    pub(crate) fn key(
        &self,
        c: u32,
        row: &[Value],
        types: &[KeyType],
    ) -> Result<Option<Vec<Value>>, exec::Error> {
        let Some(ctor) = self.ctors.get(&c) else {
            return Ok(None);
        };
        let mut value = None;
        let mut out = Vec::with_capacity(ctor.parts.len());
        for (part, t) in ctor.parts.iter().zip(types) {
            match part {
                Part::At(steps) => match at_path(row, steps)? {
                    Some(v) => out.push(v.clone()),
                    None => return Ok(None),
                },
                Part::Expr(scalar) => {
                    let v = match &value {
                        Some(v) => v,
                        None => value.insert(Val::ctor(c, from_stored_row(&ctor.convs, row)?)),
                    };
                    out.push(to_key(t, &scalar.eval(v.clone())?)?);
                }
            }
        }
        Ok(Some(out))
    }

    /// Returns whether an expression computes an element of it, which may run the program's code.
    pub(crate) fn evaluates(&self) -> bool {
        let mut parts = self.ctors.values().flat_map(|ctor| &ctor.parts);
        parts.any(|part| matches!(part, Part::Expr(_)))
    }

    /// Returns the positions of the fields of a row of constructor `c` its key reads.
    pub(crate) fn reads(&self, c: u32) -> impl Iterator<Item = usize> + '_ {
        self.ctors
            .get(&c)
            .into_iter()
            .flat_map(|k| k.reads.iter().copied())
    }
}

/// Returns the type of each of `elements`, the key of an index of `rel` over a set holding
/// constructor `c`.
///
/// Errors:
/// - `exec::Error::Internal` if an element is derived and `normal`, the normal program
///   of `schema`, is `None`, or a path names no field or constructor.
pub(crate) fn element_types(
    schema: &Schema,
    normal: Option<&NormalProgram>,
    rel: RelId,
    c: u32,
    elements: &[Element],
) -> Result<Vec<Ty>, exec::Error> {
    let row = exec::row(schema, rel, c);
    elements
        .iter()
        .map(|e| match derived(normal, rel, e)? {
            Derived::Path(path) => Ok(path_steps(schema, &row, &path)?.1),
            Derived::Expr(terms, _, body) => Ok(terms.terms().ty(body).clone()),
        })
        .collect()
}

enum Derived<'n> {
    Path(Vec<PathStep>),
    Expr(Valid<'n>, Var, Tm),
}

fn derived<'n>(
    normal: Option<&'n NormalProgram>,
    rel: RelId,
    e: &Element,
) -> Result<Derived<'n>, exec::Error> {
    match e {
        Element::Field(f) => Ok(Derived::Path(vec![PathStep::Field(f.clone())])),
        Element::Derived { index, element } | Element::Through { index, element } => {
            let missing = || exec::Broken::NoNormal {
                index: *index,
                element: *element,
            };
            let normal = normal.ok_or_else(missing)?;
            let (x, f) = normal
                .index_fields()
                .get(&IndexFieldAt {
                    of: rel,
                    index: *index,
                    field: *element,
                })
                .ok_or_else(missing)?;
            Ok(if f.path.is_empty() {
                Derived::Expr(normal.valid(), *x, f.value)
            } else {
                Derived::Path(f.path.clone())
            })
        }
    }
}

/// Returns the names of the fields of `x` that `t` reads, or `None` when it reads `x` otherwise
/// than by a field.
fn fields_read(terms: &Terms, t: Tm, x: Var) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    let mut todo = vec![t];
    while let Some(t) = todo.pop() {
        let k = terms.kind(t);
        if let Some((row, f)) = k.as_field()
            && terms.kind(row).as_var() == Some(x)
        {
            out.insert(f.to_owned());
        } else if k.as_var() == Some(x) {
            return None;
        } else {
            todo.extend(k.children());
        }
    }
    Some(out)
}

/// Returns the keying of index `spec` of `schema`, whose normal program is `normal`, its
/// expression elements calling the host function bodies of `hosts`.
///
/// Fail with [`Error::Refused`] if the executor cannot compile an expression element, or with
/// [`Error::Internal`] or [`Error::Corrupt`] on a guarantee of the checker or of a stored row.
pub(super) fn index_keys(
    schema: &Schema,
    normal: Option<&NormalProgram>,
    spec: &IndexSpec,
    hosts: &Arc<exec::Hosts>,
) -> Result<Arc<IndexKeys>, Error> {
    let mut keys = IndexKeys::new(schema, normal, spec.relation, &spec.ctors, &spec.elements)
        .map_err(|e| classify(&format!("index `{}`", spec.clause), e, Broken::IndexKey))?;
    keys.set_hosts(hosts);
    Ok(Arc::new(keys))
}

/// Returns the key stored row `row` of constructor `c` has in an index keyed by `keys` whose key
/// schema is `schema`, or `None` when the index holds no entry for it.
///
/// Fail with [`Error::Refused`] when an expression element faults on the row.
pub(super) fn row_key(
    keys: &IndexKeys,
    schema: &KeySchema,
    c: u32,
    row: &[Value],
) -> Result<Option<Vec<Value>>, Error> {
    let types: Vec<KeyType> = schema.components().iter().map(|(t, _)| t.clone()).collect();
    keys.key(c, row, &types).map_err(|e| match e {
        exec::Error::Fault(f) => Error::Refused(vec![format!(
            "an index expression faults with {} on a row",
            f.name()
        )]),
        other => classify("an index key", other, Broken::IndexKey),
    })
}

impl exec::RowKeys for IndexKeys {
    fn key(
        &self,
        c: u32,
        row: &[Value],
        types: &[KeyType],
    ) -> Result<Option<Vec<Value>>, exec::Error> {
        IndexKeys::key(self, c, row, types)
    }
}
