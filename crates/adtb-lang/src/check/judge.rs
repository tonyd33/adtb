use std::collections::HashMap;

use super::*;
use crate::ast::FnBody;
use crate::capability::{Reach, Refusal, Root, admit, scan};

/// The reaches of every function and aggregate of a checked program, each through everything it
/// calls, cycles included.
#[derive(Debug)]
pub(crate) struct Judge<'a> {
    schema: &'a Schema,
    closed: HashMap<Root, BTreeSet<Reach>>,
}

impl<'a> Judge<'a> {
    pub(crate) fn new(c: &'a Compiled<impl AsSchema>) -> Self {
        let (schema, program) = (c.schema(), c.program());
        let mut scans = HashMap::new();
        for (i, def) in schema.functions.iter().enumerate() {
            let scan = match &def.body {
                FnBody::Host {
                    deterministic: false,
                    ..
                } => (BTreeSet::from([Reach::Nondeterministic]), BTreeSet::new()),
                _ => Default::default(),
            };
            scans.insert(Root::Function(FnId(i as u32)), scan);
        }
        for i in 0..schema.aggregates.len() {
            scans.insert(Root::Aggregate(i), Default::default());
        }
        for body in program.roots() {
            let callee = match body {
                ProgramBody::Function(f, _) => Root::Function(f),
                ProgramBody::Aggregate(i, _) => Root::Aggregate(i),
                _ => continue,
            };
            let terms: Vec<Tm> = body.terms().into_iter().map(|(t, _)| t).collect();
            scans.insert(callee, scan(schema, program.terms(), &terms));
        }
        let mut closed: HashMap<_, _> = scans.iter().map(|(c, s)| (*c, s.0.clone())).collect();
        let mut changed = true;
        while changed {
            changed = false;
            for (c, s) in &scans {
                let mut r = closed[c].clone();
                for d in &s.1 {
                    r.extend(closed.get(d).into_iter().flatten().copied());
                }
                if r.len() != closed[c].len() {
                    closed.insert(*c, r);
                    changed = true;
                }
            }
        }
        Judge { schema, closed }
    }

    /// Refuse `t` of `terms`, a body of kind `root`, when it reaches what the entry of `root`
    /// forbids, through every function and aggregate it calls, dead terms included.
    pub(crate) fn judge(&self, root: RootKind, terms: &Terms, t: Tm) -> Result<(), Refusal> {
        admit(root, &self.reaches(terms, t))
    }

    /// Returns whether function `f` reaches nothing nondeterministic through everything it calls.
    pub(crate) fn deterministic_function(&self, f: FnId) -> bool {
        self.deterministic(Root::Function(f))
    }

    /// Returns whether the aggregate at position `i` reaches nothing nondeterministic through
    /// everything it calls.
    pub(crate) fn deterministic_aggregate(&self, i: usize) -> bool {
        self.deterministic(Root::Aggregate(i))
    }

    fn deterministic(&self, c: Root) -> bool {
        !self
            .closed
            .get(&c)
            .is_some_and(|r| r.contains(&Reach::Nondeterministic))
    }

    /// Returns everything `t` of `terms` reaches.
    pub(crate) fn reaches(&self, terms: &Terms, t: Tm) -> BTreeSet<Reach> {
        let (mut reaches, calls) = scan(self.schema, terms, &[t]);
        for c in calls {
            reaches.extend(self.closed.get(&c).into_iter().flatten().copied());
        }
        reaches
    }
}
