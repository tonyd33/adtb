//! The `probe type` and `probe kernel` steps: text checked against the open database's schema.

use std::collections::BTreeMap;

use adtb::Database;
use adtb_lang::check::{Checker, Compiled, check_adhoc, check_schema};
use adtb_lang::kernel::{Terms, Tm, Var};
use adtb_lang::parse::{Options, parse_adhoc, parse_type};
use adtb_lang::resolve::Visible;
use adtb_lang::schema::{Committed, FnTypes};
use adtb_lang::types::Ty;
use adtb_sim::SimRuntime;

use super::Step;
use super::session::{Differs, text};

/// What a `probe type` or `probe kernel` step prints.
#[derive(Clone, Debug)]
pub(super) enum Checked {
    /// The type of each item of the body, ad hoc text, each parameter by name and written type.
    Type(Vec<(String, String)>),
    /// The term of each item of the body, as [`Checked::Type`] checks it.
    Kernel(Vec<(String, String)>),
    /// The term of the function of this name.
    Function(String),
    /// The path and term of each index field of the relation of this name.
    Index(String),
}

/// Returns the probe `rest` states after `type` when not `kernel`, or after `kernel`.
pub(super) fn probed(kernel: bool, rest: &str) -> Option<Checked> {
    let params = |rest: &str| -> Option<Vec<(String, String)>> {
        if rest.is_empty() {
            return Some(Vec::new());
        }
        let pairs = rest.strip_prefix("with ")?.split("; ").map(|p| {
            let (name, ty) = p.split_once(": ")?;
            Some((name.to_owned(), ty.to_owned()))
        });
        pairs.collect()
    };
    let named = |name: &str| (!name.is_empty() && !name.contains(' ')).then(|| name.to_owned());
    Some(match (kernel, rest.split_once(' ')) {
        (false, _) => Checked::Type(params(rest)?),
        (true, Some(("fn", name))) => Checked::Function(named(name)?),
        (true, Some(("index", name))) => Checked::Index(named(name)?),
        (true, _) => Checked::Kernel(params(rest)?),
    })
}

/// Returns whether the step of `probe` takes a body.
pub(super) fn bodied(probe: &Checked) -> bool {
    matches!(probe, Checked::Type(_) | Checked::Kernel(_))
}

/// Compare what `probe` prints of the schema `db` holds with the step's rows.
pub(super) fn compare(
    db: &Database<SimRuntime>,
    step: &Step,
    probe: &Checked,
) -> Result<(), Differs> {
    let at = |e: String| Differs::at(step, e);
    let committed = db
        .testing()
        .source()
        .committed()
        .map_err(|e| at(format!("the schema is not committed: {e}")))?;
    let compiled = check_schema(committed).map_err(|ds| {
        let messages: Vec<String> = ds.into_iter().map(|d| d.diag.message).collect();
        at(format!(
            "the schema does not check: {}",
            messages.join("; ")
        ))
    })?;
    let got = match probe {
        Checked::Type(params) => adhoc(&compiled, &step.body, params, false).map_err(at)?,
        Checked::Kernel(params) => adhoc(&compiled, &step.body, params, true).map_err(at)?,
        Checked::Function(name) => function(&compiled, name).map_err(at)?,
        Checked::Index(name) => index(&compiled, name).map_err(at)?,
    };
    if got == step.rows {
        return Ok(());
    }
    Err(at("the probe differs".into()).rows(&step.rows, &got))
}

/// Returns the type or the term of each item of ad hoc `body`, or one row `Invalid { detail: D
/// }` when it does not parse or check, D its diagnostics one per line.
fn adhoc(
    c: &Compiled,
    body: &str,
    params: &[(String, String)],
    kernel: bool,
) -> Result<Vec<String>, String> {
    let s = c.committed();
    let checker = Checker::of_adhoc(s, Visible::all(s));
    let mut tys = BTreeMap::new();
    for (name, ty) in params {
        let parsed = parse_type(ty, Options::default())
            .ok()
            .map_err(|_| format!("`{ty}` is not a type"))?;
        let resolved = checker
            .resolve_type(&parsed, FnTypes::Allowed)
            .map_err(|d| format!("`{ty}`: {}", d.message))?;
        tys.insert(name.clone(), resolved);
    }
    let invalid = |ms: Vec<String>| vec![format!("Invalid {{ detail: {} }}", text(&ms.join("\n")))];
    let items = match parse_adhoc(body, Options::default()).ok() {
        Ok(items) => items,
        Err(ds) => return Ok(invalid(ds.into_iter().map(|d| d.message).collect())),
    };
    let a = match check_adhoc(c, &items, &tys) {
        Ok(a) => a,
        Err(ds) => return Ok(invalid(ds.into_iter().map(|d| d.message).collect())),
    };
    let terms = a.terms();
    let s = a.schema(s);
    let mut out = Vec::new();
    for &item in a.items() {
        if kernel {
            printed(s, terms, item, &mut out);
        } else {
            out.push(s.show_ty(terms.ty(item)));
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
    for ((r, i, j), f) in c.program().index_fields() {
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
/// once per depth.
fn printed(s: &Committed, terms: &Terms, t: Tm, out: &mut Vec<String>) {
    let mut names: BTreeMap<Var, u32> = BTreeMap::new();
    let mut stack = vec![(t, 0)];
    while let Some((t, depth)) = stack.pop() {
        let kind = terms.kind(t);
        let children = kind.children();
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
        let line = match line.split_once(", site: Site(") {
            Some((head, tail)) => head.to_owned() + tail.split_once(')').map_or("", |(_, t)| t),
            None => line,
        };
        let line = named(&line, "RelId(", |i| s.relations.get(i).map(|r| &r.name));
        let line = named(&line, "FnId(", |i| s.functions.get(i).map(|f| &f.name));
        let ty = match terms.ty(t) {
            ty @ Ty::NonEmpty(_) => s.show_ty(ty).replacen("Set", "NonEmpty", 1),
            ty => s.show_ty(ty),
        };
        out.push(format!("{}{line}: {ty}", ". ".repeat(depth)));
        stack.extend(children.into_iter().rev().map(|c| (c, depth + 1)));
    }
}

/// Returns `line` with each `PREFIX N)` written as the name `name` gives N, where it gives one.
fn named<'a>(line: &str, prefix: &str, name: impl Fn(usize) -> Option<&'a String>) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(at) = rest.find(prefix) {
        out.push_str(&rest[..at]);
        let after = &rest[at + prefix.len()..];
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let found = after[digits..]
            .starts_with(')')
            .then(|| after[..digits].parse().ok());
        match found.flatten().and_then(&name) {
            Some(n) => {
                out.push_str(n);
                rest = &after[digits + 1..];
            }
            None => {
                out.push_str(prefix);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}
