use super::*;
use crate::evolve::SourceDecl;
use crate::schema;

/// A declaration being printed, with the range each term of it takes.
#[derive(Default)]
pub(super) struct Printed {
    text: String,
    /// The range of the text each term takes, in the order [`Model::decl_terms_mut`] gives
    /// the terms, then the value of each default in declaration order; a value several defaults
    /// share takes one range for each.
    terms: Vec<std::ops::Range<usize>>,
    /// The range of the text each arm held as written takes, by its key.
    arms: Vec<(u64, std::ops::Range<usize>)>,
    /// Each range of the text that copies the migration's text, with the range it copies.
    origins: Vec<Origin>,
    /// Each range of the text a piece of a term copying the migration's text prints.
    fine: Vec<Fine>,
    /// Whether a scope naming a set the migration dropped prints that set's name, as a refusal
    /// shows it. Otherwise it prints the constructors the set reached, as a build reads them.
    named: bool,
    /// Why the text misprints the model, when it does.
    broken: Option<&'static str>,
}

impl Printed {
    /// Record that the text misprints the model, for `why`.
    pub(super) fn broken(&mut self, why: &'static str) {
        self.broken.get_or_insert(why);
    }

    /// Returns whether a scope naming a set the migration dropped prints that set's name.
    pub(super) fn named(&self) -> bool {
        self.named
    }

    /// Returns the range of the text each term takes, in the order [`Model::decl_terms_mut`]
    /// gives the terms, then the value of each default in declaration order.
    pub(super) fn terms(&self) -> &[std::ops::Range<usize>] {
        &self.terms
    }

    /// Returns the range of the text each arm held as written takes, by its key.
    pub(super) fn arms(&self) -> &[(u64, std::ops::Range<usize>)] {
        &self.arms
    }

    /// Returns each range of the text that copies the migration's text, with the range it
    /// copies.
    pub(super) fn origins(&self) -> &[Origin] {
        &self.origins
    }

    /// Returns each range of the text a piece of a term copying the migration's text prints,
    /// with the range it copies.
    pub(super) fn fine(&self) -> &[Fine] {
        &self.fine
    }

    pub(super) fn push(&mut self, s: &str) {
        self.text.push_str(s);
    }

    /// Append name `s`, a copy of name `from` of the migration's text when it is `Some`.
    pub(super) fn name(&mut self, s: &str, from: Option<std::ops::Range<usize>>) {
        let start = self.text.len();
        self.text.push_str(s);
        (self.fine).extend(from.map(|f| Fine {
            printed: start..self.text.len(),
            copied: f,
            pun: Some(false),
        }));
    }

    /// Record that the text from `start` on copies each of `from`, ranges of the migration's
    /// text.
    fn copies(&mut self, start: usize, from: &[std::ops::Range<usize>]) {
        let end = self.text.len();
        self.origins.extend(from.iter().map(|f| Origin {
            printed: start..end,
            copied: f.clone(),
        }));
    }

    pub(super) fn term(&mut self, t: &Term, model: &Model) {
        let start = self.text.len();
        self.text.push_str(&t.print(model));
        self.fine.extend(t.fine(model, start));
        self.terms.push(start..self.text.len());
        self.arms.extend(
            t.arm_ranges(model)
                .into_iter()
                .map(|(k, r)| (k, start + r.start..start + r.end)),
        );
    }

    /// Take the range of the last term printed again for each of `terms`, as copies of the
    /// migration's text where they are.
    pub(super) fn alias(&mut self, terms: &[&Term], model: &Model) {
        let last = self.terms.last().cloned().expect("a term printed");
        for t in terms {
            self.terms.push(last.clone());
            self.fine.extend(t.fine(model, last.start));
        }
    }

    fn list(&mut self, ts: &[Term], model: &Model, sep: &str) {
        for (k, t) in ts.iter().enumerate() {
            if k > 0 {
                self.push(sep);
            }
            self.term(t, model);
        }
    }
}

impl Model {
    /// Returns the text of declaration `i`, without its module header.
    pub(super) fn print(&self, i: usize) -> String {
        self.print_mapped(i).text
    }

    /// Returns the text of declaration `i`, without its module header, with the range each of
    /// its terms takes.
    pub(super) fn print_mapped(&self, i: usize) -> Printed {
        let mut out = Printed::default();
        match self.decls[i].item {
            Item::Type(t) => self.print_type(t, &mut out),
            Item::Relation(r) => self.print_relation(r, &mut out),
            Item::Set(s) => {
                let set = &self.sets[&s];
                out.push(&format!(
                    "set {} of {} = ",
                    set.name, self.relations[&set.relation].name
                ));
                out.list(&set.members, self, " | ");
            }
            Item::Fn(f) => self.print_body("fn", &self.functions[&f], &mut out),
            Item::Aggregate(f) => self.print_body("aggregate", &self.functions[&f], &mut out),
            Item::Constraint(c) => self.print_body("constraint", &self.denials[&c], &mut out),
            Item::Check(c) => self.print_body("check", &self.denials[&c], &mut out),
            Item::Store(v) => {
                out.push(&format!("store {}", self.store_name(v)));
                out.term(&self.stores[&v].rest, self);
            }
            Item::Held(_, k) => out.push(&self.held[&k].text),
        }
        let from = self.naming.origins(Holder::Decl(self.decls[i].item));
        if let Item::Held(..) = self.decls[i].item {
            out.fine.extend(from.iter().map(|f| Fine {
                printed: 0..f.len(),
                copied: f.clone(),
                pun: None,
            }));
        }
        out.copies(0, from);
        out
    }

    /// Returns the terms of declaration `i`, in the order [`Model::print_mapped`] prints them,
    /// the values of a relation variable's defaults aside: their printed ranges come last.
    pub(super) fn decl_terms_mut(&mut self, i: usize) -> Vec<&mut Term> {
        let mut out: Vec<&mut Term> = Vec::new();
        match self.decls[i].item {
            Item::Type(t) => {
                let ty = &self.types[&t];
                let header: Vec<u64> = ty.header.clone().unwrap_or_default();
                let ctors = match &ty.body {
                    TypeBody::Record { ctor } => vec![*ctor],
                    TypeBody::Ctors(cs) => cs.clone(),
                    TypeBody::New { .. } => Vec::new(),
                };
                let own: Vec<u64> = ctors
                    .iter()
                    .flat_map(|c| self.ctors[c].fields.iter().flatten().copied())
                    .collect();
                let printed: Vec<u64> = header.iter().chain(&own).copied().collect();
                let mut held: BTreeMap<u64, &mut FieldM> = self
                    .fields
                    .where_mut(move |f, _| printed.contains(&f))
                    .collect();
                let mut new_terms: Vec<&mut Term> = Vec::new();
                if let TypeBody::New { base, domain, .. } =
                    &mut self.types.get_mut(&t).expect("the type").body
                {
                    new_terms.push(base);
                    new_terms.extend(domain.iter_mut());
                }
                for (k, f) in header.iter().chain(&own).enumerate() {
                    if k == header.len() {
                        out.append(&mut new_terms);
                    }
                    let x = held.remove(f).expect("a printed field");
                    out.push(&mut x.ty);
                    if let Some(a) = &mut x.action {
                        out.push(a);
                    }
                }
                out.append(&mut new_terms);
            }
            Item::Relation(r) => {
                let rel = self.relations.get_mut(&r).expect("the relation variable");
                out.push(&mut rel.ty);
                rel.clauses.lend_terms(&mut |t| out.push(t));
            }
            Item::Set(s) => out.extend(self.sets.get_mut(&s).expect("the set").members.iter_mut()),
            Item::Fn(f) | Item::Aggregate(f) => {
                out.push(&mut self.functions.get_mut(&f).expect("the function").rest);
            }
            Item::Constraint(c) | Item::Check(c) => {
                out.push(&mut self.denials.get_mut(&c).expect("the constraint").rest);
            }
            Item::Store(v) => out.push(&mut self.stores.get_mut(&v).expect("the view").rest),
            Item::Held(..) => {}
        }
        out
    }

    fn print_body(&self, kw: &str, b: &Body, out: &mut Printed) {
        out.push(&format!("{kw} {}", b.name));
        out.term(&b.rest, self);
    }

    fn print_field(&self, id: u64, out: &mut Printed) {
        let (f, start) = (&self.fields[&id], out.text.len());
        out.push(&format!("{}: ", f.name));
        out.term(&f.ty, self);
        if let Some(a) = &f.action {
            out.push(" on delete ");
            out.term(a, self);
        }
        out.copies(start, self.naming.origins(Holder::Field(id)));
    }

    fn print_record(&self, fields: &[u64], out: &mut Printed) {
        if fields.is_empty() {
            out.push("{}");
            return;
        }
        out.push("{ ");
        for (k, &f) in fields.iter().enumerate() {
            if k > 0 {
                out.push(", ");
            }
            self.print_field(f, out);
        }
        out.push(" }");
    }

    fn print_type(&self, t: u64, out: &mut Printed) {
        let ty = &self.types[&t];
        out.push(&format!("type {}", ty.name));
        for p in &ty.params {
            out.push(" ");
            out.push(p);
        }
        if ty.ordered {
            out.push(" ordered");
        }
        if let Some(h) = &ty.header {
            out.push(" ");
            self.print_record(h, out);
        }
        out.push(" = ");
        match &ty.body {
            TypeBody::New { base, domain, .. } => {
                out.push("new ");
                out.term(base, self);
                if let Some(d) = domain {
                    out.push(" where ");
                    out.term(d, self);
                }
            }
            TypeBody::Record { ctor } => {
                let fs = self.ctors[ctor].fields.clone().unwrap_or_default();
                self.print_record(&fs, out);
            }
            TypeBody::Ctors(cs) => {
                for (k, c) in cs.iter().enumerate() {
                    if k > 0 {
                        out.push(" | ");
                    }
                    let (start, from) = (out.text.len(), self.naming.origins(Holder::Ctor(*c)));
                    let c = &self.ctors[c];
                    out.push(&c.name);
                    if let Some(fs) = &c.fields {
                        out.push(" ");
                        self.print_record(fs, out);
                    }
                    out.copies(start, from);
                }
            }
        }
    }

    fn print_relation(&self, r: u64, out: &mut Printed) {
        let rel = &self.relations[&r];
        out.push(&format!("relation {}: ", rel.name));
        out.term(&rel.ty, self);
        for c in &rel.clauses {
            out.push("\n  ");
            self.print_clause(rel, c, out);
        }
        self.print_defaults(r, out);
    }

    /// Returns clause `c` as written.
    pub(super) fn clause_text(&self, rel: &RelM, c: &ClauseM) -> String {
        let mut out = Printed {
            named: true,
            ..Printed::default()
        };
        self.print_clause(rel, c, &mut out);
        out.text
    }

    fn print_clause(&self, rel: &RelM, c: &ClauseM, out: &mut Printed) {
        match c {
            ClauseM::Key {
                fields,
                listed,
                generate,
                ..
            } => {
                out.push(if *listed { "key (" } else { "key " });
                out.list(fields, self, ", ");
                if *listed {
                    out.push(")");
                }
                if let Some((g, _)) = generate {
                    out.push(" generate ");
                    out.push(g);
                }
            }
            ClauseM::Volatile => out.push("volatile"),
            ClauseM::Index(x) => self.print_index(rel, x, out),
            ClauseM::Computed { name, ty, expr, .. } => {
                out.push(&format!("computed {name}: "));
                out.term(ty, self);
                out.push(" = ");
                out.term(expr, self);
            }
        }
    }

    /// Returns the declarations as [`Model::source_decls`] does, a name of dropped objects as
    /// written, for a build while a migration applies.
    ///
    /// Errors: why a declaration's text misprints the model.
    pub(super) fn printed(&self) -> Result<Vec<SourceDecl>, String> {
        (0..self.decls.len()).map(|i| self.printed_at(i)).collect()
    }

    /// Returns declaration `i` as [`Model::printed`] does.
    pub(super) fn printed_at(&self, i: usize) -> Result<SourceDecl, String> {
        let printed = self.print_mapped(i);
        match printed.broken {
            Some(why) => Err(why.to_string()),
            None => Ok(SourceDecl {
                module: self.decls[i].module.clone(),
                text: printed.text,
            }),
        }
    }

    /// Returns the write states as a schema takes them, those of enabled constructors left out.
    pub(super) fn schema_states(&self) -> schema::States {
        let mut states = schema::States::default();
        let held = |s: &State| s.stage != schema::Stage::Enabled;
        for (
            &CtorOf {
                relation: r,
                ctor: c,
            },
            s,
        ) in self.states.iter().filter(|(_, s)| held(s))
        {
            states.set_relation(cat_rel(r), cat_ctor(c), s.stage);
        }
        for (&c, s) in self.value_states.iter().filter(|(_, s)| held(s)) {
            states.set_value(cat_ctor(c), s.stage);
        }
        states.deprecate(&self.deprecated);
        states
    }
}
