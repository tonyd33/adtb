//! The shape of a schema as the generator's model writes it, read from a schema and a database.

use super::*;

/// Returns the text of a literal, a name, a sum, a negation or an addition `e` writes, as
/// [`schemas::Case::shape`] writes it; `query` for a comprehension.
fn expr_text(e: &Expr) -> String {
    match &e.kind {
        ExprKind::Lit(Lit::Int(n)) => n.clone(),
        ExprKind::Lit(Lit::Text(t)) => format!("{t:?}"),
        ExprKind::Lit(Lit::Bool(b)) => b.to_string(),
        ExprKind::Name(q) => q.name.text.clone(),
        ExprKind::Ctor { path, .. } => path.name.text.clone(),
        ExprKind::Unary(UnOp::Neg, x) => format!("-{}", expr_text(x)),
        ExprKind::Binary(BinOp::Add, a, b) => format!("{} + {}", expr_text(a), expr_text(b)),
        ExprKind::Comprehension(_) => "query".into(),
        other => format!("{other:?}"),
    }
}

/// Returns each line of the shape of module `app` on `db`, as [`schemas::Case::shape`] writes
/// it.
pub(super) fn shape(db: &Database<SimRuntime>) -> Vec<String> {
    let mut out = schema_shape(&db.schema());
    let marks = "from c in catalog::constraints where c.stage == Deprecated and c.dropped == None select c.name";
    let Got::Rows(marks) = engine_eval(db, marks) else {
        panic!("the marks do not read");
    };
    out.extend(marks.iter().map(|name| format!("{name:?}")));
    let grants = engine_eval(
        db,
        &format!(
            "from g in catalog::grants where g.grantee == \"{}\" select {{ p: g.privilege, t: g.target }}",
            schemas::ROLE
        ),
    );
    match grants {
        Got::Rows(rows) => out.extend(rows.iter().map(grant_line)),
        other => out.push(format!("grants do not read: {other:?}")),
    }
    out.sort();
    out
}

/// Returns each line of the shape of module `app` of `schema` but its grants, as
/// [`schemas::Case::shape`] writes it, in line order.
pub(in super::super) fn schema_shape(schema: &Schema) -> Vec<String> {
    let Some(app) = schema.module_named("app") else {
        return vec!["no module `app`".into()];
    };
    let mut out = relations_shape(schema, app);
    for t in schema.types.iter().filter(|t| t.module == app) {
        if let TypeDefKind::Sum { .. } = t.kind {
            let names: Vec<&str> = t.ctors().iter().map(|c| c.name.as_str()).collect();
            out.push(format!("type {} = {}", t.name, names.join(" | ")));
        }
    }
    for c in schema.checks.iter().filter(|c| c.module == app) {
        out.push(format!("check {}", c.name));
    }
    for c in schema.constraints.iter().filter(|c| c.module == app) {
        out.push(format!("constraint {}", c.name));
    }
    for f in schema.functions.iter().filter(|f| f.module == app) {
        let body = match &f.body {
            FnBody::Expr(e) => expr_text(e),
            other => format!("{other:?}"),
        };
        out.push(format!("fn {} = {body}", f.name));
        if f.stored.is_some() {
            out.push(format!("stored {}", f.name));
        }
    }
    for f in schema.aggregates.iter().filter(|f| f.module == app) {
        out.push(format!("aggregate {}", f.name));
    }
    for m in &schema.modules {
        if !m.engine && m.name != "app" {
            out.push(format!("module {}", m.name));
        }
    }
    out.sort();
    out
}

/// Returns `grant P T` for a row `{ p, t }` of the grants relation, `T` the target up to its
/// first space.
fn grant_line(row: &Value) -> String {
    fn text(v: &Value) -> Option<&str> {
        match v {
            Value::Text(t) => Some(t),
            Value::Ctor(_, fs) | Value::Record(fs) => fs.iter().find_map(|(_, v)| text(v)),
            _ => None,
        }
    }
    let Value::Record(fs) = row else {
        return format!("grant {row:?}");
    };
    let field = |n: &str| fs.iter().find(|(f, _)| f == n).and_then(|(_, v)| text(v));
    let target = field("t").and_then(|t| t.split(' ').next()).unwrap_or("-");
    format!("grant {} {target}", field("p").unwrap_or("-"))
}

/// Returns the lines of the shape of the relations of module `app` of `schema`.
fn relations_shape(schema: &Schema, app: ModuleId) -> Vec<String> {
    let mut out = Vec::new();
    for (k, r) in schema.relations.iter().enumerate() {
        if r.module != app {
            continue;
        }
        let t = schema.ty(r.elem_def);
        out.push(format!(
            "relation {} : {} key ({})",
            r.name,
            t.name,
            r.key.join(", ")
        ));
        let ctors = t.ctors();
        let field = |f: &adtb_lang::schema::FieldDef| {
            let ty = schema.show_ty(&f.ty);
            let action = match &f.on_delete {
                _ if !ty.starts_with("Key ") && !ty.starts_with("Option (Key ") => String::new(),
                OnDelete::Restrict => " on delete restrict".into(),
                OnDelete::Cascade => " on delete cascade".into(),
                OnDelete::Clear => " on delete clear".into(),
                OnDelete::Retag(c, _) => format!(" on delete retag {}", ctors[*c as usize].name),
            };
            format!("{}: {ty}{action}", f.name)
        };
        let header: Vec<String> = t.header().iter().map(field).collect();
        let record = matches!(t.kind, TypeDefKind::Sum { record: true, .. });
        if !record {
            out.push(format!("header {}: {}", r.name, header.join(", ")));
        }
        for (c, ctor) in ctors.iter().enumerate() {
            let mut fs: Vec<String> = if record { header.clone() } else { Vec::new() };
            fs.extend(ctor.fields.iter().map(field));
            let stage = match schema.stage(RelId(k as u32), c as u32) {
                Stage::Enabled => "Enabled",
                Stage::Declared => "Declared",
                Stage::Deprecated => "Deprecated",
            };
            out.push(format!(
                "constructor {}.{} {stage}: {}",
                r.name,
                ctor.name,
                fs.join(", ")
            ));
        }
        let names = |cs: &Option<Vec<u32>>| match cs {
            Some(cs) if !record => {
                let mut ns: Vec<&str> = cs
                    .iter()
                    .map(|c| ctors[*c as usize].name.as_str())
                    .collect();
                ns.sort_unstable();
                format!(" in {}", ns.join(" | "))
            }
            _ => String::new(),
        };
        for x in &r.indexes {
            let verb = if x.unique != Uniqueness::Plain {
                "unique"
            } else {
                "index"
            };
            out.push(format!(
                "{verb} {} ({}){}",
                r.name,
                x.text(0),
                names(&x.scope)
            ));
        }
        for s in &r.sets {
            out.push(format!(
                "set {} of {}{}",
                s.name,
                r.name,
                names(&Some(s.ctors.clone()))
            ));
        }
        for d in &r.defaults {
            let DefaultValue::Expr(e) = &d.value else {
                continue;
            };
            let at = match d.field.ctor() {
                Some(c) if !record => format!("{}.{}", r.name, ctors[c as usize].name),
                _ => r.name.clone(),
            };
            let name = &t.field_def(d.field).name;
            out.push(format!("default {at}.{name} = {}", expr_text(e)));
        }
        for c in &r.computed {
            out.push(format!(
                "computed {}.{}: {} = {}",
                r.name,
                c.name,
                schema.show_ty(&c.ty),
                expr_text(&c.expr)
            ));
        }
    }
    out
}
