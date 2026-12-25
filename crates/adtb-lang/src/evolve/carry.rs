use super::grant::{CtorPair, IdKind};
use super::*;

/// How a structural operator carries the grants on the constructors it replaces to the
/// constructors it makes.
#[derive(Clone, Debug)]
pub(super) struct Carry {
    what: Structural,
    span: Span,
    /// The relation variables over the type, by id, with their names.
    relations: Vec<(u64, String)>,
    /// The sources each named set of a relation over the type holds, by set id.
    sets: BTreeMap<u64, BTreeSet<u64>>,
    /// The replaced constructors, by id, with their names.
    sources: Vec<(u64, String)>,
    products: Vec<u64>,
    reaches: Reaches,
    given: Given,
    /// The fields of the products that tell which source a row came from.
    discriminators: Vec<u64>,
    /// The fields of the sources whose values the routing reads to choose a row's product.
    matched: BTreeSet<u64>,
    grants: Vec<Planned>,
}

/// A grant before a structural operator, with the revoke statement that removes it there when it
/// is dormant.
pub(super) type Planned = (LogGrant, Option<String>);

/// A product by id and name, with the pairs a grant must state for it.
struct AskedOf {
    product: (u64, String),
    pairs: Vec<CtorPair>,
}

/// A structural operator that carries grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Structural {
    Split,
    Merge,
    Nest,
    Unnest,
}

impl Structural {
    /// Returns how a refusal names the operator.
    pub(super) fn the(self) -> &'static str {
        match self {
            Structural::Split => "the split",
            Structural::Merge => "the merge",
            Structural::Nest => "the nest",
            Structural::Unnest => "the unnest",
        }
    }
}

/// The kind of a privilege.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Read,
    Insert,
    Update,
    Delete,
    Retag,
    Call,
}

impl Kind {
    fn of(p: &Granted) -> Kind {
        match p {
            Granted::Read(..) => Kind::Read,
            Granted::Insert(_) => Kind::Insert,
            Granted::Update(..) => Kind::Update,
            Granted::Delete(_) => Kind::Delete,
            Granted::Retag(..) => Kind::Retag,
            Granted::CallFn(_) => Kind::Call,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Read => "read",
            Kind::Insert => "insert",
            Kind::Update => "update",
            Kind::Delete => "delete",
            Kind::Retag => "retag",
            Kind::Call => "call",
        }
    }
}

/// A field of a product as a source's rows give it, by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct GivenField {
    pub(super) source: u64,
    pub(super) product: u64,
    pub(super) field: u64,
}

/// For each source, product and field of the product, by id, how each routing of the source's
/// rows gives the field: the source's field it carries whole, `None` when it computes it.
pub(super) type Given = BTreeMap<GivenField, Vec<Option<u64>>>;

/// A source with a product its rows go to, by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Reach {
    pub(super) source: u64,
    pub(super) product: u64,
}

/// Each source with a product its rows go to, by id.
pub(super) type Reaches = BTreeSet<Reach>;

/// A retag between the constructors of two targets.
#[derive(Clone, Debug)]
pub(super) struct TargetPair {
    pub(super) from: GrantTarget,
    pub(super) to: GrantTarget,
}

/// A grant a structural operator of the migration being applied could not carry to a
/// constructor it made, which a grant operator later in the migration must state.
#[derive(Clone, Debug)]
pub(super) struct Unstated {
    role: String,
    relation: u64,
    kind: Kind,
    product: u64,
    /// For a `retag`, the pairs of targets between whose constructors a grant must state it.
    pairs: Vec<TargetPair>,
    /// Each pair of `pairs` as a `retag` grant writes it.
    shown: Vec<String>,
    /// The ordered pairs of constructors grants of the migration have stated since.
    stated: BTreeSet<CtorPair>,
    pub(super) span: Span,
    /// The refusal up to its remedy.
    refusal: String,
    /// The product as a grant's target writes it.
    on: String,
    /// The revoke that removes the grant before the operator, when it is dormant.
    revoke: Option<String>,
}

fn targets(p: &Granted) -> Vec<&GrantTarget> {
    match p {
        Granted::Read(t, _) | Granted::Update(t, _) | Granted::Insert(t) | Granted::Delete(t) => {
            vec![t]
        }
        Granted::Retag(a, b, _) => vec![a, b],
        Granted::CallFn(_) => Vec::new(),
    }
}

impl Unstated {
    fn same(&self, o: &Unstated) -> bool {
        self.role == o.role
            && self.relation == o.relation
            && self.kind == o.kind
            && self.product == o.product
    }

    fn asking(
        mut self,
        pairs: Vec<TargetPair>,
        named: &dyn Fn(&GrantTarget) -> Option<String>,
    ) -> Unstated {
        self.shown = pairs
            .iter()
            .filter_map(|TargetPair { from: a, to: b }| {
                Some(format!("{} -> {}", named(a)?, named(b)?))
            })
            .collect();
        self.pairs = pairs;
        self
    }

    /// Returns the refusal, naming the grant that states what the operator could not carry.
    pub(super) fn message(&self) -> String {
        let k = self.kind.name();
        let grant = if self.shown.is_empty() {
            format!("`{k}` on `{}`", self.on)
        } else {
            let each: Vec<String> = self.shown.iter().map(|p| format!("`{k} {p}`")).collect();
            each.join(", ")
        };
        let role = &self.role;
        let remedy = match &self.revoke {
            Some(revoke) => format!(
                "the grant is dormant: `{revoke}` before this operator in the same migration, or grant {grant} to `{role}` there once role `{role}` exists"
            ),
            None => format!("grant {grant} to `{role}` in the same migration"),
        };
        format!("{}; {remedy}", self.refusal)
    }

    /// Note privilege `p` granted to `role`, covering constructors `covered` in `schema`.
    /// Returns whether the grants noted so far state the grant this one lacks: for a `retag`,
    /// they cover each ordered pair of two constructors the refusal asks about, else one covers
    /// the product.
    pub(super) fn stated_by(
        &mut self,
        schema: &Schema,
        role: &str,
        p: &Granted,
        covered: &BTreeSet<u64>,
    ) -> bool {
        if role != self.role || Kind::of(p) != self.kind {
            return false;
        }
        let asked: BTreeSet<CtorPair> = self
            .pairs
            .iter()
            .flat_map(|TargetPair { from: a, to: b }| {
                let to = b.ctors(schema);
                a.ctors(schema).into_iter().flat_map(move |x| {
                    to.clone()
                        .into_iter()
                        .map(move |y| CtorPair { from: x, to: y })
                })
            })
            .filter(|CtorPair { from: x, to: y }| x != y)
            .collect();
        if asked.is_empty() {
            return covered.contains(&self.product)
                && targets(p).iter().any(|t| t.relation == self.relation);
        }
        if let Granted::Retag(a, b, _) = p {
            let (from, to) = (a.ctors(schema), b.ctors(schema));
            self.stated.extend(
                asked
                    .iter()
                    .filter(|CtorPair { from: x, to: y }| from.contains(x) && to.contains(y)),
            );
        }
        asked.is_subset(&self.stated)
    }
}

/// Add `u` to `unstated`, joined with the one of the same role, relation, privilege and product.
pub(super) fn note(unstated: &mut Vec<Unstated>, u: Unstated) {
    match unstated.iter_mut().find(|x| x.same(&u)) {
        Some(x) => {
            x.pairs.extend(u.pairs);
            for p in u.shown {
                if !x.shown.contains(&p) {
                    x.shown.push(p);
                }
            }
        }
        None => unstated.push(u),
    }
}

/// What carrying one grant target gives: the products it now covers, the product fields it
/// now covers, and the products it could not be carried to.
#[derive(Default)]
struct Carried {
    ctors: Vec<u64>,
    fields: Vec<u64>,
    unstated: Vec<(u64, String)>,
}

/// What a structural operator replaces and makes, by id, for [`Carry::new`].
pub(super) struct Plan {
    what: Structural,
    span: Span,
    /// The relation variables over the type, by id, with their names.
    relations: Vec<(u64, String)>,
    /// The sources each named set of a relation over the type holds, by set id.
    sets: BTreeMap<u64, BTreeSet<u64>>,
    /// The replaced constructors, by id, with their names.
    sources: Vec<(u64, String)>,
    products: Vec<u64>,
    /// The grants before the operator.
    grants: Vec<Planned>,
}

/// The relation variables over a type.
pub(super) struct Over {
    /// Each by id, with its name.
    pub(super) relations: Vec<(u64, String)>,
    /// The sources each named set of them holds, by set id.
    pub(super) sets: BTreeMap<u64, BTreeSet<u64>>,
}

/// What a structural operator replaces, and with what.
pub(super) struct Replacing {
    /// The replaced constructors by id, with their names.
    pub(super) sources: Vec<(u64, String)>,
    /// The products by id.
    pub(super) products: Vec<u64>,
}

impl Plan {
    /// Returns the plan of structural operator `what` at `span`, over the relation variables
    /// `over`, replacing as `replacing` states, carrying `grants`, the grants before the operator.
    pub(super) fn new(
        what: Structural,
        span: Span,
        over: Over,
        replacing: Replacing,
        grants: Vec<Planned>,
    ) -> Plan {
        let Over { relations, sets } = over;
        let Replacing { sources, products } = replacing;
        Plan {
            what,
            span,
            relations,
            sets,
            sources,
            products,
            grants,
        }
    }

    pub(super) fn products(&self) -> &[u64] {
        &self.products
    }

    /// Returns whether `grants` are the grants the plan carries.
    pub(super) fn carries(&self, grants: &[LogGrant]) -> bool {
        grants.len() == self.grants.len()
            && grants.iter().zip(&self.grants).all(|(g, (p, _))| g == p)
    }
}

impl Carry {
    /// Returns how operator `plan` carries grants, given what its routing reaches and gives, its
    /// discriminators and the source fields its routing matches on.
    pub(super) fn new(
        plan: &Plan,
        reaches: Reaches,
        given: Given,
        discriminators: &[u64],
        matched: BTreeSet<u64>,
    ) -> Carry {
        Carry {
            what: plan.what,
            span: plan.span,
            relations: plan.relations.clone(),
            sets: plan.sets.clone(),
            sources: plan.sources.clone(),
            products: plan.products.clone(),
            reaches,
            given,
            discriminators: discriminators.to_vec(),
            matched,
            grants: plan.grants.clone(),
        }
    }

    /// Returns what target `t`, with fields `fields` for a `read` or `update` and whether it
    /// may cover a field that tells the sources apart, is carried to: a merge's discriminator
    /// or a nesting field of several sources.
    ///
    /// A product receives the grant when the target covers every source whose rows go to it,
    /// and every such source the same fields of it: those the routing gives only by carrying
    /// whole a covered field. When the target covers some of those sources but not all, or
    /// them with different fields, or for a nest some but not all of a source's fields, the
    /// product is unstated.
    fn target(
        &self,
        t: &GrantTarget,
        fields: Option<(&GrantFields, bool)>,
        products: &[(String, u64)],
    ) -> Carried {
        let mut out = Carried::default();
        let covered = self.covered(t);
        if covered.is_empty() {
            return out;
        }
        for (p, pid) in products {
            let reach: BTreeSet<u64> = self
                .reaches
                .iter()
                .filter(|Reach { product: q, .. }| q == pid)
                .map(|r| r.source)
                .collect();
            let cov: BTreeSet<u64> = reach.intersection(&covered).copied().collect();
            if cov.is_empty() {
                continue;
            }
            if cov != reach {
                out.unstated.push((*pid, p.clone()));
                continue;
            }
            if let Some((fs, moves)) = fields {
                if self.what == Structural::Nest && self.partly(&cov, *pid, fs) {
                    out.unstated.push((*pid, p.clone()));
                    continue;
                }
                let image = |s: u64| -> BTreeSet<u64> {
                    self.given
                        .iter()
                        .filter(
                            |(
                                GivenField {
                                    source: x,
                                    product: q,
                                    ..
                                },
                                from,
                            )| {
                                *x == s
                                    && q == pid
                                    && from.iter().all(|f| f.is_some_and(|f| fs.ids.contains(&f)))
                            },
                        )
                        .map(|(GivenField { field: g, .. }, _)| *g)
                        .collect()
                };
                let mut images = cov.iter().map(|&s| image(s));
                let first = images.next().unwrap_or_default();
                if images.any(|i| i != first) {
                    out.unstated.push((*pid, p.clone()));
                    continue;
                }
                let nested = moves || self.what != Structural::Nest;
                out.fields.extend(
                    first
                        .iter()
                        .copied()
                        .filter(|_| nested)
                        .chain(self.discriminators.iter().copied().filter(|_| moves)),
                );
            }
            out.ctors.push(*pid);
        }
        out
    }

    /// Returns the sources target `t` covers.
    fn covered(&self, t: &GrantTarget) -> BTreeSet<u64> {
        if !self.relations.iter().any(|(r, _)| *r == t.relation) {
            return BTreeSet::new();
        }
        match &t.sel {
            GrantSel::Whole => self.sources.iter().map(|(s, _)| *s).collect(),
            GrantSel::Ctors(cs) => self
                .sources
                .iter()
                .map(|(s, _)| *s)
                .filter(|s| cs.contains(s))
                .collect(),
            GrantSel::Set(set) => self.sets.get(set).cloned().unwrap_or_default(),
        }
    }

    /// Returns whether fields `fs` cover some but not all of the fields a field of product `p`
    /// is given from, for a source of `sources`.
    fn partly(&self, sources: &BTreeSet<u64>, p: u64, fs: &GrantFields) -> bool {
        self.given.iter().any(
            |(
                GivenField {
                    source: s,
                    product: q,
                    ..
                },
                from,
            )| {
                let n = from
                    .iter()
                    .filter(|f| f.is_some_and(|f| fs.ids.contains(&f)))
                    .count();
                sources.contains(s) && *q == p && n > 0 && n < from.len()
            },
        )
    }

    /// Returns whether `grants` give `role` a `retag` between every ordered pair of distinct
    /// sources in relation `relation`.
    fn retags(&self, grants: &[LogGrant], role: &str, relation: u64) -> bool {
        let mut pairs = BTreeSet::new();
        for g in grants.iter().filter(|g| g.role == role) {
            if let Granted::Retag(a, b, except) = &g.privilege
                && a.relation == relation
                && b.relation == relation
            {
                let to = self.covered(b);
                for &x in &self.covered(a) {
                    pairs.extend(
                        to.iter()
                            .filter(|&&y| y != x && !except.contains(&CtorPair { from: x, to: y }))
                            .map(|&y| (x, y)),
                    );
                }
            }
        }
        let n = self.sources.len();
        pairs.len() == n * n.saturating_sub(1)
    }

    /// Returns the ids of the products the rows of constructor `x` go to, or `x` when it is no
    /// source.
    fn images(&self, x: u64, products: &[(String, u64)]) -> Vec<u64> {
        if !self.sources.iter().any(|(s, _)| *s == x) {
            return vec![x];
        }
        products
            .iter()
            .filter(|(_, p)| {
                self.reaches.contains(&Reach {
                    source: x,
                    product: *p,
                })
            })
            .map(|&(_, id)| id)
            .collect()
    }

    /// Returns excepted pairs `except` with each source replaced by every product it reaches,
    /// without a pair of a constructor with itself.
    fn excepted(&self, except: &[CtorPair], products: &[(String, u64)]) -> Ascending<CtorPair> {
        except
            .iter()
            .flat_map(|&CtorPair { from: x, to: y }| {
                let to = self.images(y, products);
                self.images(x, products).into_iter().flat_map(move |x| {
                    to.clone()
                        .into_iter()
                        .map(move |y| CtorPair { from: x, to: y })
                })
            })
            .filter(|CtorPair { from: x, to: y }| x != y)
            .collect()
    }

    /// Returns, for each product of a merge or nest whose sources excepted pairs `except` tell
    /// apart, the ordered pairs a grant must state: the product with each constructor outside the
    /// sources that is excepted with some of them but not all, in that direction.
    fn told_apart(&self, except: &[CtorPair], products: &[(String, u64)]) -> Vec<AskedOf> {
        if !matches!(self.what, Structural::Merge | Structural::Nest) {
            return Vec::new();
        }
        let sources: BTreeSet<u64> = self.sources.iter().map(|(s, _)| *s).collect();
        let outside: BTreeSet<u64> = except
            .iter()
            .flat_map(|&CtorPair { from: x, to: y }| [x, y])
            .filter(|z| !sources.contains(z))
            .collect();
        let partly = |n: usize| n != 0 && n != sources.len();
        let mut out = Vec::new();
        for (name, p) in products {
            let mut pairs = Vec::new();
            for &z in &outside {
                let from = sources
                    .iter()
                    .filter(|&&s| except.contains(&CtorPair { from: s, to: z }))
                    .count();
                let to = sources
                    .iter()
                    .filter(|&&s| except.contains(&CtorPair { from: z, to: s }))
                    .count();
                if partly(from) {
                    pairs.push(CtorPair { from: *p, to: z });
                }
                if partly(to) {
                    pairs.push(CtorPair { from: z, to: *p });
                }
            }
            if !pairs.is_empty() {
                out.push(AskedOf {
                    product: (*p, name.clone()),
                    pairs,
                });
            }
        }
        out
    }

    /// Returns whether a split or unnest would carry retag `a -> b` to pairs between two of its
    /// products, the source being on both sides.
    fn divides(&self, a: &GrantTarget, b: &GrantTarget) -> bool {
        matches!(self.what, Structural::Split | Structural::Unnest)
            && self.products.len() > 1
            && self
                .covered(a)
                .intersection(&self.covered(b))
                .next()
                .is_some()
    }

    /// Returns whether `grants` give `role` `update` on every field the routing reads of each
    /// source both sides of retag `a -> b` cover.
    fn updates_routing(
        &self,
        grants: &[LogGrant],
        role: &str,
        a: &GrantTarget,
        b: &GrantTarget,
    ) -> bool {
        let both: BTreeSet<u64> = self
            .covered(a)
            .intersection(&self.covered(b))
            .copied()
            .collect();
        let mut fields = BTreeSet::new();
        for g in grants.iter().filter(|g| g.role == role) {
            if let Granted::Update(t, fs) = &g.privilege
                && t.relation == a.relation
                && both.is_subset(&self.covered(t))
            {
                fields.extend(fs.ids.iter().copied());
            }
        }
        self.matched.is_subset(&fields)
    }

    /// Returns the plan's grants carried across the operator, whose products are `products` by
    /// name and id, with the grants it could not carry to a product, a dormant one naming its revoke, and each target
    /// it asks a grant of written by `named`, `None` for a target of no constructor.
    pub(super) fn carry(
        &self,
        products: &[(String, u64)],
        named: &dyn Fn(&GrantTarget) -> Option<String>,
    ) -> (Vec<LogGrant>, Vec<Unstated>) {
        let mut unstated: Vec<Unstated> = Vec::new();
        let held: Vec<LogGrant> = self.grants.iter().map(|(g, _)| g.clone()).collect();
        let mut grants = Vec::with_capacity(held.len());
        for (g, revoke) in &self.grants {
            let mut g = g.clone();
            let kind = Kind::of(&g.privilege);
            let role = g.role.clone();
            let unstated_of = |relation, (p, name): (u64, String)| {
                self.unstated(&role, revoke.as_deref(), relation, kind, p, &name)
            };
            let carry = |t: &mut GrantTarget, fields: Option<&mut GrantFields>| {
                let moves = kind == Kind::Read
                    || (kind == Kind::Update && self.retags(&held, &role, t.relation));
                let out = self.target(t, fields.as_deref().map(|fs| (fs, moves)), products);
                if let GrantSel::Ctors(cs) = &mut t.sel {
                    cs.extend(out.ctors);
                }
                if let Some(fs) = fields {
                    fs.ids.extend(out.fields);
                }
                out.unstated
            };
            match &mut g.privilege {
                Granted::Read(t, fs) | Granted::Update(t, fs) => {
                    for p in carry(t, Some(fs)) {
                        note(&mut unstated, unstated_of(t.relation, p));
                    }
                }
                Granted::Insert(t) | Granted::Delete(t) => {
                    for p in carry(t, None) {
                        note(&mut unstated, unstated_of(t.relation, p));
                    }
                }
                Granted::Retag(a, b, except) => {
                    let divided = self.divides(a, b) && !self.updates_routing(&held, &role, a, b);
                    let apart = self.told_apart(except, products);
                    let from = carry(a, None);
                    let to = carry(b, None);
                    *except = self.excepted(except, products);
                    let one = |c: u64| GrantTarget {
                        relation: a.relation,
                        sel: GrantSel::Ctors([c].into_iter().collect()),
                    };
                    for p in from {
                        let pairs = vec![TargetPair {
                            from: one(p.0),
                            to: b.clone(),
                        }];
                        note(
                            &mut unstated,
                            unstated_of(a.relation, p).asking(pairs, named),
                        );
                    }
                    for p in to {
                        let pairs = vec![TargetPair {
                            from: a.clone(),
                            to: one(p.0),
                        }];
                        note(
                            &mut unstated,
                            unstated_of(a.relation, p).asking(pairs, named),
                        );
                    }
                    for AskedOf { product: p, pairs } in apart {
                        let pairs = pairs
                            .into_iter()
                            .map(|CtorPair { from: x, to: y }| TargetPair {
                                from: one(x),
                                to: one(y),
                            })
                            .collect();
                        note(
                            &mut unstated,
                            unstated_of(a.relation, p).asking(pairs, named),
                        );
                    }
                    if divided {
                        for (_, x) in products {
                            except.extend(
                                products
                                    .iter()
                                    .filter(|(_, y)| y != x)
                                    .map(|&(_, y)| CtorPair { from: *x, to: y }),
                            );
                        }
                    }
                }
                Granted::CallFn(_) => {}
            }
            grants.push(g);
        }
        (grants, unstated)
    }

    /// Returns the refusal of the `kind` grant of `role` on `relation` that cannot reach
    /// `product`, named `name`; for a dormant grant it names its `revoke` first.
    fn unstated(
        &self,
        role: &str,
        revoke: Option<&str>,
        relation: u64,
        kind: Kind,
        product: u64,
        name: &str,
    ) -> Unstated {
        let sources: Vec<String> = self.sources.iter().map(|(_, s)| format!("`{s}`")).collect();
        let rel = self
            .relations
            .iter()
            .find(|(r, _)| *r == relation)
            .map_or("", |(_, n)| n.as_str());
        let k = kind.name();
        Unstated {
            role: role.to_string(),
            relation,
            kind,
            product,
            pairs: Vec::new(),
            shown: Vec::new(),
            stated: BTreeSet::new(),
            span: self.span,
            refusal: format!(
                "{} of {} into `{}` cannot carry the `{k}` grant of `{role}` on `{rel}`, which does not cover each of them alike",
                self.what.the(),
                sources.join(", "),
                name,
            ),
            on: format!("{rel}.{name}"),
            revoke: revoke.map(str::to_owned),
        }
    }
}

/// Returns `grants` without each id `live` refuses, each grant left naming no relation, set or
/// function, no constructor of a list, or no field of a `read` or `update` that covered some,
/// gone, and grants of one role and privilege joined.
pub(super) fn pruned(grants: &[LogGrant], live: &dyn Fn(IdKind, u64) -> bool) -> Vec<LogGrant> {
    let mut kept: Vec<LogGrant> = Vec::new();
    for g in grants {
        let Some(privilege) = g.privilege.mapped(&mut |k, x| live(k, x).then_some(x)) else {
            continue;
        };
        match kept
            .iter_mut()
            .find(|x| x.role == g.role && x.privilege == privilege)
        {
            Some(x) => match (x.dormant, g.dormant) {
                (true, false) => {
                    x.grant_option = g.grant_option;
                    x.row = g.row;
                    x.dormant = false;
                }
                (false, true) => {}
                _ => x.grant_option |= g.grant_option,
            },
            None => kept.push(LogGrant {
                role: g.role.clone(),
                privilege,
                grant_option: g.grant_option,
                row: g.row,
                dormant: g.dormant,
            }),
        }
    }
    kept
}
