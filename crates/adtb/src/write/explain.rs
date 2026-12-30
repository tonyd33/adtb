//! The operators of a statement for `explain`: one per write form, over the plan of each query
//! the statement evaluates.

use std::cell::RefCell;
use std::sync::Arc;

use adtb_lang::kernel::{CaseArm, Form, Kind, Tm};
use adtb_lang::types::{RelId, Ty};

use crate::exec::{self, Describe, Exceeded};
use crate::plan::{Actual, Arm, Node, Unnamed, ctor_of};
use crate::runtime::Runtime;

use super::eval::Stmt;
use super::{Broken, Database, Error};
use crate::delta::CheckPlan;

impl<R: Runtime> Database<R> {
    /// Returns each incremental check the constraint or check `name`, by qualified name, is
    /// admitted with, or `None` when the schema has no constraint or check `name`.
    pub(crate) fn checks(&self, name: &str) -> Option<Result<Vec<CheckPlan>, Error>> {
        let d = self.denials.iter().find(|d| d.name == name)?;
        let from_heaps = self.quarantined_indexes();
        let plans = d.deltas.iter().map(|(delta, program)| {
            delta
                .explain(program, &self.schema, &self.catalog, &from_heaps)
                .map_err(unexplained)
        });
        Some(plans.collect())
    }
}

fn unexplained(e: Unnamed) -> Error {
    Broken::Unexplained(e).into()
}

impl<R: Runtime> Stmt<'_, R> {
    /// Returns the operators of the statement, each with what it did when the statement is
    /// metered, taken from `grant` as they are made.
    pub(super) fn explain(&self, grant: &Arc<exec::Grant>) -> Result<Node, Error> {
        let held = RefCell::new(grant.arena());
        let from_heaps = self.db.quarantined_indexes();
        let mut d = Describe::new(self.schema(), &self.db.catalog, from_heaps);
        d.held = Some(&held);
        let root = self.root();
        match self.terms().kind(root).as_transact() {
            Some((b, _)) => {
                let n = Node::new("Transact", "", vec![self.block_node(&d, b)?]);
                Ok(self.ran(n, root))
            }
            None => self.write_node(&d, root),
        }
    }

    fn is_write(&self, t: Tm) -> bool {
        *self.terms().ty(t) == Ty::Change
    }

    fn rel_name(&self, r: RelId) -> String {
        self.schema().relation(r).name.clone()
    }

    fn query_node(&self, d: &Describe<'_>, t: Tm) -> Result<Node, Error> {
        let program = self.program_of(t)?;
        let ran = self.metered().then(|| program.tallies(&self.db.rt));
        let estimates = self.db.estimates(&program.reads().heaps);
        (d.clone().estimating(&estimates))
            .program(&program, ran.flatten().as_ref())
            .map_err(|e| match e {
                Unnamed::Unheld => {
                    let bytes = self.grant().limit();
                    exec::Error::StatementLimit(Exceeded::Memory { limit: bytes }).into()
                }
                e => unexplained(e),
            })
    }

    fn block_node(&self, d: &Describe<'_>, t: Tm) -> Result<Node, Error> {
        match self.terms().kind(t).form() {
            Form::Block(w, mut k) => {
                let mut steps = vec![self.write_node(d, w)?];
                while let Kind::Block(w, next) = self.terms().kind(k).clone() {
                    steps.push(self.write_node(d, w)?);
                    k = next;
                }
                steps.push(self.block_node(d, k)?);
                Ok(self.summed(Node::new("Then", "", steps), 0))
            }
            Form::LetBang(_, w, k) => {
                let bound = self.write_node(d, w)?;
                let rest = self.block_node(d, k);
                Ok(self.summed(Node::new("Let", "", vec![bound, rest?]), 0))
            }
            Form::Let(_, e, k) => {
                let bound = self.query_node(d, e)?;
                let rest = self.block_node(d, k);
                Ok(self.summed(Node::new("Let", "", vec![bound, rest?]), 1))
            }
            Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::If(..)
            | Form::Case(..)
            | Form::Whole => self.write_node(d, t),
        }
    }

    /// Returns `n`, a block's node, with what its children from the `skip`th on did when the
    /// statement is metered: the effects and time of them all, over the most runs of any.
    fn summed(&self, mut n: Node, skip: usize) -> Node {
        if self.metered() {
            let ran = n
                .children
                .iter()
                .skip(skip)
                .filter_map(|c| c.actual.as_ref());
            n.actual = Some(ran.fold(Actual::default(), |a, c| Actual {
                rows: a.rows + c.rows,
                loops: a.loops.max(c.loops),
                time_us: a.time_us + c.time_us,
                storage: String::new(),
            }));
        }
        n
    }

    /// Returns the operators of `t`, a write or, outside a write, a query.
    fn write_node(&self, d: &Describe<'_>, t: Tm) -> Result<Node, Error> {
        match self.written_node(d, t)? {
            Some(n) => Ok(self.ran(n, t)),
            None => self.query_node(d, t),
        }
    }

    /// Returns the operators of `t` when it is a write.
    fn written_node(&self, d: &Describe<'_>, t: Tm) -> Result<Option<Node>, Error> {
        let kind = self.terms().kind(t).clone();
        let leaf = |kind: &str, r: RelId, rows: Tm| -> Result<Node, Error> {
            Ok(Node::new(
                kind,
                self.rel_name(r),
                vec![self.query_node(d, rows)?],
            ))
        };
        let n = match kind {
            Kind::Skip => Node::new("Skip", "", Vec::new()),
            Kind::Insert(r, rows) => leaf("Insert", r, rows)?,
            Kind::Delete(r, rows) => leaf("Delete", r, rows)?,
            Kind::Replace(r, rows, _) => leaf("Replace", r, rows)?,
            Kind::Upsert { rel, rows, .. } => leaf("Upsert", rel, rows)?,
            Kind::Rejects { into, insert } => Node::new(
                "Rejects into",
                self.rel_name(into),
                vec![self.write_node(d, insert)?],
            ),
            Kind::Par(ws) => {
                let mut children = Vec::with_capacity(ws.len());
                for w in ws {
                    children.push(self.write_node(d, w)?);
                }
                Node::new("Together", "", children)
            }
            Kind::Fail(_) => Node::new("Fail", "", Vec::new()),
            Kind::If(_, a, b) if self.is_write(t) => {
                let a = self.write_node(d, a)?;
                let b = self.write_node(d, b)?;
                Node::new("If", "", vec![a, b])
            }
            Kind::Case { scrutinee, arms } if self.is_write(t) => {
                let ty = self.terms().ty(scrutinee).clone();
                let mut n = Node::new("Route by constructor", "", Vec::new());
                for CaseArm {
                    ctor: c, body: w, ..
                } in arms
                {
                    let child = self.write_node(d, w);
                    let (ctor, name) = ctor_of(self.schema(), &ty, c).map_err(unexplained)?;
                    n.arms.push(Arm {
                        ctor,
                        name,
                        child: child?,
                    });
                }
                n
            }
            Kind::Let(_, e, w) if self.is_write(t) => {
                let bound = self.query_node(d, e)?;
                let rest = self.write_node(d, w);
                Node::new("Let", "", vec![bound, rest?])
            }
            Kind::If(..)
            | Kind::Case { .. }
            | Kind::Let(..)
            | Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => return Ok(None),
        };
        Ok(Some(n))
    }
}
