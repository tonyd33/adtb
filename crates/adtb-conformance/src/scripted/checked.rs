//! The `probe type`, `probe kernel` and `probe normal` steps: text checked against the open
//! database's schema.

use std::collections::BTreeMap;

use adtb::Database;

use adtb_lang::ast::SchemaFile;
use adtb_lang::check::{Checker, Compiled, check_adhoc, check_schema};
use adtb_lang::kernel::{IndexFieldAt, Terms, Tm, Var};
use adtb_lang::limit::{self, Spend};
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_adhoc, parse_type};
use adtb_lang::resolve::Visible;
use adtb_lang::schema::{Committed, FnTypes, build};
use adtb_lang::span::FileId;
use adtb_lang::types::Ty;
use adtb_sim::SimRuntime;

use super::Step;
use super::session::{Differs, text};

/// A parameter by its name and its type as written.
#[derive(Clone, Debug)]
pub(super) struct WrittenParam {
    pub(super) name: String,
    pub(super) ty: String,
}

/// What a `probe type`, `probe kernel` or `probe normal` step prints.
#[derive(Clone, Debug)]
pub(super) enum Checked {
    /// Each item of the body, ad hoc text, as the form prints it, each parameter by name and
    /// written type.
    Adhoc(Form, Vec<WrittenParam>),
    /// The term of the function of this name.
    Function(String),
    /// The path and term of each index field of the relation of this name.
    Index(String),
}

/// What is printed of an item of ad hoc text.
#[derive(Clone, Debug)]
pub(super) enum Form {
    Type,
    Kernel,
    Normal,
}

/// Returns the probe `rest` states after `word`, `type`, `kernel` or `normal`.
pub(super) fn probed(word: &str, rest: &str) -> Option<Checked> {
    let params = |rest: &str| -> Option<Vec<WrittenParam>> {
        if rest.is_empty() {
            return Some(Vec::new());
        }
        let pairs = rest.strip_prefix("with ")?.split("; ").map(|p| {
            let (name, ty) = p.split_once(": ")?;
            Some(WrittenParam {
                name: name.to_owned(),
                ty: ty.to_owned(),
            })
        });
        pairs.collect()
    };
    let named = |name: &str| (!name.is_empty() && !name.contains(' ')).then(|| name.to_owned());
    Some(match (word, rest.split_once(' ')) {
        ("kernel", Some(("fn", name))) => Checked::Function(named(name)?),
        ("kernel", Some(("index", name))) => Checked::Index(named(name)?),
        ("kernel", _) => Checked::Adhoc(Form::Kernel, params(rest)?),
        ("normal", _) => Checked::Adhoc(Form::Normal, params(rest)?),
        _ => Checked::Adhoc(Form::Type, params(rest)?),
    })
}

/// Returns the compiled schema `db` holds.
pub(super) fn held(db: &Database<SimRuntime>) -> Result<Compiled, String> {
    let committed = db.testing().source().committed();
    let committed = committed.map_err(|e| format!("the schema is not committed: {e}"))?;
    check_schema(committed).map_err(|_| "the open database's schema does not check".into())
}

/// Returns the compiled schema module `files` declare.
pub(super) fn built(files: Vec<SchemaFile>) -> Result<Compiled, String> {
    let files: Vec<(FileId, SchemaFile)> = (0..).map(FileId::at).zip(files).collect();
    let built = build(&files).map_err(|_| "the schema does not build")?;
    check_schema(built).map_err(|_| "the schema does not check".into())
}

/// Returns why compiled schema `c` does not normalise, if it does not.
pub(super) fn sound(c: &Compiled) -> Result<(), String> {
    norm::new_program(c)
        .map(drop)
        .map_err(|e| format!("the schema does not normalise: {e:?}"))
}

/// Compare what `probe` prints of schema `c` with the step's rows.
pub(super) fn compare(c: &Compiled, step: &Step, probe: &Checked) -> Result<(), Differs> {
    let at = |e: String| Differs::at(step, e);
    let got = match probe {
        Checked::Adhoc(form, params) => adhoc(c, &step.body, params, form).map_err(at)?,
        Checked::Function(name) => function(c, name).map_err(at)?,
        Checked::Index(name) => index(c, name).map_err(at)?,
    };
    if got == step.rows {
        return Ok(());
    }
    Err(at("the probe differs".into()).rows(&step.rows, &got))
}

/// Returns the type, the term or the normal form of each item of ad hoc `body`, or one row
/// `Invalid { detail: D }` when it does not parse or check, D its diagnostics one per line, or an
/// error when it checks and does not normalise.
fn adhoc(
    c: &Compiled,
    body: &str,
    params: &[WrittenParam],
    form: &Form,
) -> Result<Vec<String>, String> {
    let s = c.committed();
    let checker = Checker::of_adhoc(s, Visible::all(s));
    let mut tys = BTreeMap::new();
    for WrittenParam { name, ty } in params {
        let resolved = parse_type(ty, Options::default())
            .ok()
            .ok()
            .and_then(|t| checker.resolve_type(&t, FnTypes::Allowed).ok())
            .ok_or_else(|| format!("`{ty}` is no type"))?;
        tys.insert(name.clone(), resolved);
    }
    let checked = parse_adhoc(body, Options::default())
        .ok()
        .and_then(|items| {
            let _spend = Spend::of_tokens(limit::tokens(body));
            check_adhoc(c, &items, &tys)
        });
    let a = match checked {
        Ok(a) => a,
        Err(ds) => {
            let ms: Vec<String> = ds.into_iter().map(|d| d.message).collect();
            return Ok(vec![format!(
                "Invalid {{ detail: {} }}",
                text(&ms.join("\n"))
            )]);
        }
    };
    let n = norm::adhoc(c, &a).map_err(|e| format!("the text does not normalise: {e:?}"))?;
    let (terms, items) = match form {
        Form::Normal => (n.terms(), n.items()),
        Form::Type | Form::Kernel => (a.terms(), a.items()),
    };
    let s = a.schema(s);
    let mut out = Vec::new();
    for &item in items {
        if let Form::Type = form {
            out.push(s.show_ty(terms.ty(item)));
        } else {
            printed(s, terms, item, &mut out);
        }
    }
    Ok(out)
}

/// Returns the term of function `name`.
fn function(c: &Compiled, name: &str) -> Result<Vec<String>, String> {
    let s = c.committed();
    let i = s
        .functions
        .iter()
        .position(|f| f.name == name)
        .ok_or_else(|| format!("no function `{name}`"))?;
    let t = c.program().functions()[i].ok_or_else(|| format!("`{name}` has no term"))?;
    let mut out = Vec::new();
    printed(s, c.program().terms(), t, &mut out);
    Ok(out)
}

/// Returns, for each index field of relation `name`, a row `index I field J path P` and its term.
fn index(c: &Compiled, name: &str) -> Result<Vec<String>, String> {
    let s = c.committed();
    let rel = s
        .relations
        .iter()
        .position(|r| r.name == name)
        .ok_or_else(|| format!("no relation `{name}`"))?;
    let mut out = Vec::new();
    for (
        IndexFieldAt {
            of: r,
            index: i,
            field: j,
        },
        f,
    ) in c.program().index_fields()
    {
        if r.0 as usize == rel {
            out.push(format!("index {i} field {j} path {:?}", f.path));
            printed(s, c.program().terms(), f.value, &mut out);
        }
    }
    Ok(out)
}

/// Push a row for each node of term `t` in preorder: its kind without the site of a call, each
/// child written `Tm(I)` for the Ith row below it at one more depth, each variable as its name
/// and the order of its first occurrence and each relation and function of `s` by its name, then
/// `: ` and its type, `NonEmpty` in place of `Set` for a nonempty set. Each row starts with `. `
/// once per depth. A node with children met again is one row `row N`, N the row it was first
/// printed at, counted from 1 at `t`.
fn printed(s: &Committed, terms: &Terms, t: Tm, out: &mut Vec<String>) {
    let mut names: BTreeMap<Var, u32> = BTreeMap::new();
    let mut rows: BTreeMap<Tm, usize> = BTreeMap::new();
    let base = out.len();
    let mut stack = vec![(t, 0)];
    while let Some((t, depth)) = stack.pop() {
        let kind = terms.kind(t);
        let children = kind.children();
        if let (Some(row), false) = (rows.get(&t), children.is_empty()) {
            out.push(format!("{}row {row}", ". ".repeat(depth)));
            continue;
        }
        rows.insert(t, out.len() - base + 1);
        let placed: Vec<Tm> = (0..children.len()).map(|i| Tm(i as u32)).collect();
        let mut vars = Vec::new();
        let kind = kind.with_children(&placed).with_vars(&mut |v| {
            let next = names.len() as u32;
            let n = *names.entry(v).or_insert(next);
            vars.push((n, terms.var_info(v).name.clone()));
            Var(n)
        });
        let mut line = format!("{kind:?}");
        for (n, name) in vars {
            line = line.replace(&format!("Var({n})"), &format!("{name}{n}"));
        }
        let mut line = match line.split_once(", site: Site(") {
            Some((head, tail)) => head.to_owned() + tail.split_once(')').map_or("", |(_, t)| t),
            None => line,
        };
        for (i, r) in s.relations.iter().enumerate() {
            line = line.replace(&format!("RelId({i})"), &r.name);
        }
        for (i, f) in s.functions.iter().enumerate() {
            line = line.replace(&format!("FnId({i})"), &f.name);
        }
        let ty = match terms.ty(t) {
            ty @ Ty::NonEmpty(_) => s.show_ty(ty).replacen("Set", "NonEmpty", 1),
            ty => s.show_ty(ty),
        };
        out.push(format!("{}{line}: {ty}", ". ".repeat(depth)));
        stack.extend(children.into_iter().rev().map(|c| (c, depth + 1)));
    }
}
