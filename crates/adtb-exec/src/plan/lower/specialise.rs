use super::*;

/// Variables, in order, each with its constructor.
type Fixed = Box<[(Var, u32)]>;

/// What [`Planner::here`] has found of the planner's terms, shared by every pipeline planned.
#[derive(Default)]
pub(super) struct Specialised {
    /// The variables a term matches on, at any depth, in order.
    matched: HashMap<Tm, Rc<[Var]>>,
    /// A term under the constructors of the variables it matches on.
    under: HashMap<(Tm, Fixed), Tm>,
}

impl Planner<'_> {
    /// Returns scalar `t` with every arm but the fixed constructor's unreachable in each case over a variable of fixed constructor, when static routing is on.
    pub(super) fn here(&mut self, t: Tm, sc: &Scope) -> Result<Tm, Error> {
        if !self.rw.static_route || sc.known.is_empty() {
            return Ok(t);
        }
        self.specialise(t, &sc.known)
    }

    /// Returns the variables `t` matches on, at any depth, in order.
    fn matched(&mut self, t: Tm) -> Result<Rc<[Var]>, Error> {
        if let Some(vars) = self.specialised.matched.get(&t) {
            return Ok(vars.clone());
        }
        let below = (self.t.children(t).into_iter())
            .map(|c| self.matched(c))
            .collect::<Result<Vec<_>, _>>()?;
        let own = match self.kind(t).form() {
            Form::Case(scrutinee, _) => self.t.kind(scrutinee).as_var(),
            _ => None,
        };
        let one = below.iter().find(|vars| !vars.is_empty());
        let same = own.is_none()
            && (below.iter()).all(|vars| vars.is_empty() || one.is_some_and(|one| vars == one));
        let vars = match one {
            Some(one) if same => one.clone(),
            None if same => Rc::default(),
            _ => {
                let below = below.iter().flat_map(|vars| vars.iter().copied());
                let all: BTreeSet<Var> = below.chain(own).collect();
                all.into_iter().collect()
            }
        };
        let read: usize = below.iter().map(|vars| 1 + vars.len()).sum();
        limit::charge(Pass::Plan, 1 + read).map_err(Error::Spent)?;
        self.specialised.matched.insert(t, vars.clone());
        Ok(vars)
    }

    fn specialise(&mut self, t: Tm, known: &BTreeMap<Var, u32>) -> Result<Tm, Error> {
        let matched = self.matched(t)?;
        let fixed: Fixed = (matched.iter())
            .filter_map(|v| known.get(v).map(|c| (*v, *c)))
            .collect();
        if fixed.is_empty() {
            return Ok(t);
        }
        self.decided.extend(fixed.iter().map(|(v, _)| *v));
        let key = (t, fixed);
        if let Some(n) = self.specialised.under.get(&key) {
            return Ok(*n);
        }
        let cs = self.t.children(t);
        limit::charge(Pass::Plan, cs.len() + matched.len()).map_err(Error::Spent)?;
        let out = match self.kind(t).form() {
            Form::Case(scrutinee, arms)
                if let Some(v) = self.t.kind(scrutinee).as_var()
                    && let Some(c) = known.get(&v) =>
            {
                let ty = self.ty(t);
                let CaseArm {
                    var: x, body: arm, ..
                } = arms
                    .iter()
                    .find(|CaseArm { ctor: d, .. }| d == c)
                    .copied()
                    .ok_or(Broken::KnownArmMissing)?;
                let mut inner = known.clone();
                inner.insert(x, *c);
                let live = self.specialise(arm, &inner)?;
                let dead = self.b().unreachable(ty.clone());
                let arms = arms
                    .iter()
                    .map(
                        |&CaseArm {
                             ctor: d, var: v, ..
                         }| CaseArm {
                            ctor: d,
                            var: v,
                            body: if d == *c { live } else { dead },
                        },
                    )
                    .collect();
                self.b().case(scrutinee, arms, ty)
            }
            Form::Case(..)
            | Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::If(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => {
                let new: Vec<Tm> = cs
                    .iter()
                    .map(|c| self.specialise(*c, known))
                    .collect::<Result<_, _>>()?;
                if new == cs {
                    t
                } else {
                    self.b().rebuild_kept(t, &new)
                }
            }
        };
        self.specialised.under.insert(key, out);
        Ok(out)
    }
}
