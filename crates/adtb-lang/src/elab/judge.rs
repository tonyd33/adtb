use std::collections::HashMap;

use super::*;
use crate::ast::FnBody;
use crate::capability::{Reach, Refusal, Root, admit, scan};

/// The reaches of every function and aggregate of a checked program that reaches anything or calls
/// another, and what each calls, each through everything it calls, cycles included.
#[derive(Debug)]
pub(crate) struct Judge<'a> {
    schema: &'a Schema,
    closed: HashMap<Root, (BTreeSet<Reach>, BTreeSet<Root>)>,
}

impl<'a> Judge<'a> {
    pub(crate) fn new(c: &'a Compiled<impl AsSchema>) -> Self {
        let (schema, program) = (c.schema(), c.program());
        let mut scans = HashMap::new();
        for (i, def) in schema.functions.iter().enumerate() {
            if let FnBody::Host {
                deterministic: false,
                ..
            } = &def.body
            {
                let scan = (BTreeSet::from([Reach::Nondeterministic]), BTreeSet::new());
                scans.insert(Root::Function(FnId(i as u32)), scan);
            }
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
        let closed = scans
            .iter()
            .map(|(&root, (_, calls))| {
                let (mut reaches, mut seen) = (BTreeSet::new(), BTreeSet::new());
                let mut todo: Vec<Root> = calls.iter().copied().collect();
                while let Some(r) = todo.pop() {
                    if seen.insert(r)
                        && let Some((rs, cs)) = scans.get(&r)
                    {
                        reaches.extend(rs);
                        todo.extend(cs);
                    }
                }
                reaches.extend(&scans[&root].0);
                (root, (reaches, seen))
            })
            .collect();
        Judge { schema, closed }
    }

    /// Refuse `t` of `terms`, a body of kind `root`, when it reaches what the entry of `root`
    /// forbids, through every function and aggregate it calls, dead terms included. A check is
    /// judged by what it reads for each row it ranges over.
    pub(crate) fn judge(&self, root: RootKind, terms: &Terms, t: Tm) -> Result<(), Refusal> {
        let t = match *terms.kind(t) {
            Kind::For(_, rows, each)
                if root == RootKind::Check && matches!(terms.kind(rows), Kind::Rel(..)) =>
            {
                each
            }
            _ => t,
        };
        admit(root, &self.closure(terms, &[t]).0)
    }

    /// Returns whether function or aggregate `c` reaches nothing nondeterministic through
    /// everything it calls.
    pub(crate) fn deterministic(&self, c: Root) -> bool {
        !self
            .closed
            .get(&c)
            .is_some_and(|r| r.0.contains(&Reach::Nondeterministic))
    }

    /// Returns everything the terms `ts` of `terms` reach, and every function and aggregate they
    /// call, directly or through what they call.
    pub(crate) fn closure(&self, terms: &Terms, ts: &[Tm]) -> (BTreeSet<Reach>, BTreeSet<Root>) {
        let (mut reaches, mut calls) = scan(self.schema, terms, ts);
        for (rs, cs) in calls.clone().iter().filter_map(|c| self.closed.get(c)) {
            reaches.extend(rs);
            calls.extend(cs);
        }
        (reaches, calls)
    }
}
