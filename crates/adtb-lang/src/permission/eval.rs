use super::value::Shape;
use super::*;
use crate::kernel::{Kind, Prim};

impl Analyzer<'_> {
    pub(super) fn eval(&mut self, arena: Arena, tm: Tm, env: &Env) -> Result<Value, Error> {
        crate::limit::charge(crate::limit::Pass::Analysis, 1)?;
        if self.depth > MAX_EVAL_DEPTH {
            return Err(Error::TooLarge(None));
        }
        self.depth += 1;
        let value = self.eval_step(arena, tm, env);
        self.depth -= 1;
        value
    }

    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    fn eval_step(&mut self, arena: Arena, tm: Tm, env: &Env) -> Result<Value, Error> {
        let node = self.terms(arena).node(tm).clone();
        match node.kind {
            Kind::Var(v) => provenance(env, v),
            Kind::Const(_) | Kind::Caller | Kind::Fresh(..) | Kind::Skip => {
                Ok(self.unknown(&node.ty))
            }
            Kind::EmptySet => Ok(Value::set(Value::default())),
            Kind::Unreachable => Ok(Value::default()),
            Kind::Record(fields) => self.record(arena, None, &fields, env),
            Kind::Ctor { ctor, fields } => self.record(arena, Some(ctor), &fields, env),
            Kind::Field(row, name) => Ok(self.eval(arena, row, env)?.field(&name)),
            Kind::Prim(prim, args) => self.opaque(arena, Some(prim), &args, &node.ty, env),
            Kind::Case { scrutinee, arms } => self.case(arena, scrutinee, &arms, env),
            Kind::If(condition, a, b) => self.branch(arena, (condition, a, b), env),
            Kind::Let(var, value, body) => {
                let value = self.eval(arena, value, env)?;
                self.bind_eval(arena, var, value, body, env)
            }
            Kind::LetBang(var, write, body) => {
                let value = self
                    .eval(arena, write, env)?
                    .binding
                    .ok_or(Error::InvalidKernel(
                        "bound write supplies its result provenance",
                    ))?;
                self.bind_eval(arena, var, *value, body, env)
            }
            Kind::Block(mut write, mut body) => loop {
                self.eval(arena, write, env)?;
                match self.terms(arena).kind(body) {
                    Kind::Block(w, b) => (write, body) = (*w, *b),
                    _ => break self.eval(arena, body, env),
                }
            },
            Kind::Lam(..) | Kind::App(..) => Err(Error::InvalidKernel(
                "normal expression contains no function value",
            )),
            Kind::Call { args, .. } | Kind::Placeholder { scope: args, .. } => {
                self.opaque(arena, None, &args, &node.ty, env)
            }
            Kind::Key(row) | Kind::KeyOf(_, row) => {
                self.eval(arena, row, env)?;
                Ok(Value::scalar())
            }
            Kind::Deref { key, admits, .. } => self.dereference(arena, key, admits.as_deref(), env),
            Kind::Tag(row) => self.tag(arena, row, &node.ty, env),
            Kind::Try(body) => self.try_value(arena, body, &node.ty, env),
            Kind::Rel(rel, ctors) | Kind::Transition(_, rel, ctors) => {
                self.relation(rel, ctors.as_deref())
            }
            Kind::Restrict(source, ctors) => {
                let mut value = self.eval(arena, source, env)?;
                value.restrict(&ctors);
                Ok(value)
            }
            Kind::Singleton(value) => Ok(Value::singleton(self.eval(arena, value, env)?)),
            Kind::Union(a, b) => {
                let mut value = self.eval(arena, a, env)?;
                let other = self.eval(arena, b, env)?;
                let empty = value.may_empty && other.may_empty;
                value.join(other);
                value.may_empty = empty;
                Ok(value)
            }
            Kind::For(var, source, body) => self.for_each(arena, var, source, body, env),
            Kind::IsEmpty(source) | Kind::Exists(source) => {
                self.eval(arena, source, env)?;
                Ok(self.unknown(&node.ty))
            }
            Kind::Agg {
                op,
                var,
                source,
                body,
            } => self.aggregate(arena, op, (var, source, body), env),
            Kind::Group { var, source, by } => self.group(arena, var, source, by, env),
            Kind::Top { count, source, .. } => {
                self.eval(arena, count, env)?;
                self.eval(arena, source, env)
            }
            Kind::Present {
                source,
                take,
                after,
                ..
            } => {
                for arg in take.into_iter().chain(after) {
                    self.eval(arena, arg, env)?;
                }
                self.eval(arena, source, env)
            }
            Kind::Fix(binds, body) => self.fix(arena, &binds, body, env),
            Kind::Only(source) => Ok(self.eval(arena, source, env)?.elements()),
            Kind::At { point, body, .. } => {
                self.eval(arena, point, env)?;
                self.eval(arena, body, env)
            }
            Kind::Reject(message) | Kind::Fail(message) => {
                self.eval(arena, message, env)?;
                Ok(Value::default())
            }
            Kind::Insert(rel, rows) => self.insert(arena, rel, rows, env),
            Kind::Delete(rel, rows) => self.delete(arena, rel, rows, env),
            Kind::Replace(rel, rows, function) => self.replace(arena, rel, rows, function, env),
            Kind::Upsert {
                rel,
                rows,
                on: _,
                old,
                new,
                otherwise,
                single,
            } => self.upsert(arena, (rel, rows, old, new, otherwise, single), env),
            Kind::Rejects { into, insert } => self.rejects(arena, into, insert, env),
            Kind::Par(writes) => self.parallel(arena, &writes, env),
            Kind::Transact(body, _) => self.eval(arena, body, env),
        }
    }

    fn opaque(
        &mut self,
        arena: Arena,
        prim: Option<Prim>,
        args: &[Tm],
        ty: &Ty,
        env: &Env,
    ) -> Result<Value, Error> {
        for &arg in args {
            self.eval(arena, arg, env)?;
        }
        if matches!(prim, Some(Prim::ReadFile { .. })) {
            self.requirements.required.insert(Requirement::ReadFiles);
        }
        Ok(self.unknown(ty))
    }

    fn branch(&mut self, arena: Arena, branches: (Tm, Tm, Tm), env: &Env) -> Result<Value, Error> {
        let (condition, a, b) = branches;
        self.eval(arena, condition, env)?;
        let mut out = self.eval(arena, a, env)?;
        out.join(self.eval(arena, b, env)?);
        Ok(out)
    }

    fn dereference(
        &mut self,
        arena: Arena,
        key: Tm,
        admits: Option<&[u32]>,
        env: &Env,
    ) -> Result<Value, Error> {
        self.eval(arena, key, env)?;
        let Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } = self.terms(arena).ty(key)
        else {
            return Err(Error::InvalidKernel("dereference has a key operand"));
        };
        Ok(self.relation(*rel, admits)?.elements())
    }

    fn tag(&mut self, arena: Arena, row: Tm, ty: &Ty, env: &Env) -> Result<Value, Error> {
        let value = self.eval(arena, row, env)?;
        let mut out = self.unknown(ty);
        if let (Shape::Rows(source), Shape::Rows(result)) = (&value.shape, &mut out.shape) {
            result.retain(|c, _| source.contains_key(c));
        }
        Ok(out)
    }

    fn try_value(&mut self, arena: Arena, body: Tm, ty: &Ty, env: &Env) -> Result<Value, Error> {
        let value = self.eval(arena, body, env)?;
        let mut out = self.unknown(ty);
        if let Shape::Rows(rows) = &mut out.shape
            && let Some(ok) = rows.get_mut(&Some(0))
        {
            ok.insert("value".to_string(), value);
        }
        Ok(out)
    }

    fn rejects(
        &mut self,
        arena: Arena,
        into: RelId,
        insert: Tm,
        env: &Env,
    ) -> Result<Value, Error> {
        let value = self.eval(arena, insert, env)?;
        let count = self
            .schema
            .ty(self.schema.relation(into).elem_def)
            .ctors()
            .len();
        for c in 0..count as u32 {
            if let Some(target) = self.target(into, c)? {
                self.requirements
                    .required
                    .insert(Requirement::Insert(target));
            }
        }
        Ok(value)
    }

    fn record(
        &mut self,
        arena: Arena,
        ctor: Option<u32>,
        fields: &[(String, Tm)],
        env: &Env,
    ) -> Result<Value, Error> {
        let mut values = BTreeMap::new();
        for (name, tm) in fields {
            values.insert(name.clone(), self.eval(arena, *tm, env)?);
        }
        Ok(Value::row(ctor, values))
    }

    fn case(
        &mut self,
        arena: Arena,
        scrutinee: Tm,
        arms: &[(u32, Var, Tm)],
        env: &Env,
    ) -> Result<Value, Error> {
        let value = self.eval(arena, scrutinee, env)?;
        let mut out = Value::default();
        for row in value.alternatives() {
            let Shape::Rows(rows) = &row.shape else {
                return Err(Error::InvalidKernel("case scrutinizes a sum"));
            };
            for (c, v, b) in arms {
                if rows.contains_key(&Some(*c)) {
                    out.join(self.bind_eval(arena, *v, row.clone(), *b, env)?);
                }
            }
        }
        Ok(out)
    }

    /// Returns the union of `body` over `source`.
    fn for_each(
        &mut self,
        arena: Arena,
        var: Var,
        source: Tm,
        body: Tm,
        env: &Env,
    ) -> Result<Value, Error> {
        let value = self.eval(arena, source, env)?.elements();
        let mut out = Value::set(Value::default());
        for element in value.alternatives() {
            out.join(self.bind_eval(arena, var, element, body, env)?);
        }
        Ok(out)
    }
}

fn provenance(env: &Env, v: Var) -> Result<Value, Error> {
    env.get(&v)
        .cloned()
        .ok_or(Error::InvalidKernel("every free variable has provenance"))
}
