//! Compare the plan document of an explain with the one a `plan` step states.

use adtb::{Database, DeltaPart, Value};
use adtb_lang::textual::Form;
use adtb_sim::SimRuntime;
use serde_json::Value as Json;

use super::Step;
use super::role::{Results, Typed};
use super::session::Differs;

/// A member where the plans differ, with the expected and actual JSON.
struct Miss {
    at: String,
    expected: String,
    actual: String,
}

const TOP: [&str; 4] = ["format", "root", "change", "constraints"];
const NODE: [&str; 6] = ["kind", "estimate", "arms", "pruned", "actual", "children"];
const ARM: [&str; 3] = ["ctor", "name", "child"];
const PRUNED: [&str; 3] = ["ctor", "name", "stage"];
const ACTUAL: [&str; 4] = ["rows", "loops", "time_us", "storage"];

/// Compare the plan document of the one result of the step's body with the step's rows.
pub(super) fn compare(step: &Step, mut results: Results) -> Result<(), Differs> {
    let at = |m: String| Differs::at(step, m);
    let want: Json = serde_json::from_str(&step.rows.join("\n"))
        .map_err(|e| at(format!("the expected document does not read: {e}")))?;
    if want.get("format").is_none() {
        return Err(at("the expected document states no `format`".into()));
    }
    unsound(&want, "").map_err(|(path, why)| at(format!("the expected `{path}` {why}")))?;
    let (Some(Typed { form, rows, .. }), true) = (results.pop(), results.is_empty()) else {
        return Err(at("the body has no one explain result".into()));
    };
    let document = field(&form, &rows, "document")
        .ok_or_else(|| at("the body has no one explain result".into()))?;
    let mut got: Json = serde_json::from_str(&document)
        .map_err(|e| at(format!("the plan document does not read: {e}")))?;
    for name in ["change", "constraints"] {
        if got.get(name).is_some() {
            return Err(at(format!("the plan document holds `{name}`")));
        }
        if let Some((f, v)) = row_member(&form, &rows, name) {
            got[name] = json(f, v).ok_or_else(|| at(format!("the row's `{name}` is no JSON")))?;
        }
    }
    unshaped(&got, "", &["format", "release", "root"]).map_err(
        |Miss {
             at: path,
             expected: e,
             actual: a,
         }| at(format!("the plan differs at `{path}`")).values(e, a),
    )?;
    if let Some(root) = got.get("root").filter(|r| r.get("actual").is_some()) {
        unmeasured(root, ".root").map_err(
            |Miss {
                 at: path,
                 expected: e,
                 actual: a,
             }| at(format!("the plan differs at `{path}`")).values(e, a),
        )?;
    }
    top(&want, &got).map_err(
        |Miss {
             at: path,
             expected: e,
             actual: a,
         }| {
            at(format!("the plan differs at `{path}`")).plan(e, a, fixed(want, &got).as_ref())
        },
    )
}

/// Returns `want` with each member where it differs from plan `got` set to the plan's, a member
/// the plan omits to `null`, until it matches. Returns `None` when a difference names no member
/// of the plan, or the members set do not make it match.
fn fixed(mut want: Json, got: &Json) -> Option<Json> {
    for _ in 0..=size(&want) + size(got) {
        let Err(Miss {
            at: path,
            actual: a,
            ..
        }) = top(&want, got)
        else {
            return Some(want);
        };
        let value = match a.as_str() {
            "nothing" => Json::Null,
            a => serde_json::from_str(a).ok()?,
        };
        *member(&mut want, &path)? = value;
    }
    None
}

/// Returns how many values `v` holds, itself included.
fn size(v: &Json) -> usize {
    match v {
        Json::Array(xs) => 1 + xs.iter().map(size).sum::<usize>(),
        Json::Object(ms) => 1 + ms.values().map(size).sum::<usize>(),
        _ => 1,
    }
}

/// Returns the member of `doc` at `path` as a difference names it: `.NAME` a member, `[I]` the
/// Ith of `children` and `[NAME]` the entry of `arms` or `pruned` of that `name`.
fn member<'a>(doc: &'a mut Json, path: &str) -> Option<&'a mut Json> {
    let (mut at, mut rest, mut array) = (doc, path, "");
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('.') {
            let end = r.find(['.', '[']).unwrap_or(r.len());
            array = &r[..end];
            at = at.get_mut(array)?;
            rest = &r[end..];
        } else {
            let r = rest.strip_prefix('[')?;
            let end = r.find(']')?;
            let key = &r[..end];
            let xs = at.as_array_mut()?;
            at = match array {
                "children" => xs.get_mut(key.parse::<usize>().ok()?)?,
                _ => xs.iter_mut().find(|x| x["name"] == key)?,
            };
            rest = &r[end + 1..];
        }
    }
    Some(at)
}

/// Compare the plan text of the one result of the step's body, an explain that runs nothing,
/// with the step's rows, one line each.
pub(super) fn text(step: &Step, mut results: Results) -> Result<(), Differs> {
    let at = |m: &str| Differs::at(step, m);
    let (document, text) = match (results.pop(), results.is_empty()) {
        (Some(Typed { form, rows, .. }), true) => {
            (field(&form, &rows, "document"), field(&form, &rows, "text"))
        }
        _ => (None, None),
    };
    let (Some(document), Some(text)) = (document, text) else {
        return Err(at("the body has no one explain result"));
    };
    let document: Json = serde_json::from_str(&document)
        .map_err(|e| at(&format!("the plan document does not read: {e}")))?;
    if descendants(&document["root"])
        .iter()
        .chain([&&document["root"]])
        .any(|n| n.get("actual").is_some())
    {
        return Err(at("the explain runs its statement"));
    }
    let got: Vec<String> = text.lines().map(str::to_owned).collect();
    if got == step.rows {
        return Ok(());
    }
    Err(at("the plan differs").rows(&step.rows, &got))
}

/// Compare the plan of each incremental check of constraint or check `name` with the step's rows.
pub(super) fn checks(db: &Database<SimRuntime>, step: &Step, name: &str) -> Result<(), Differs> {
    let plans = db.explain_checks(name).map_err(|e| {
        Differs::at(
            step,
            format!("the checks are not read: {}", crate::refusal_text(&e)),
        )
    })?;
    let mut got = Vec::new();
    for p in plans {
        got.push(match &p.trigger {
            None => "on any change".to_owned(),
            Some((rel, DeltaPart::Inserted)) => format!("on insert into {rel}"),
            Some((rel, DeltaPart::Deleted)) => format!("on delete from {rel}"),
            Some((rel, DeltaPart::Changed)) => format!("on change to {rel}"),
        });
        got.extend(p.plan.text().lines().map(str::to_owned));
    }
    if got == step.rows {
        return Ok(());
    }
    Err(Differs::at(step, "the checks differ").rows(&step.rows, &got))
}

/// Returns text field `name` of `rows` when they are the one row of an explain.
fn field(form: &Form, rows: &[Value], name: &str) -> Option<String> {
    match row_member(form, rows, name)? {
        (_, Value::Text(t)) => Some(t.to_string()),
        _ => None,
    }
}

fn shown(v: Option<&Json>) -> String {
    v.map_or_else(|| "nothing".to_owned(), Json::to_string)
}

fn equal(at: &str, want: &Json, got: &Json) -> Result<(), Miss> {
    match want == got {
        true => Ok(()),
        false => Err(Miss {
            at: at.to_owned(),
            expected: want.to_string(),
            actual: got.to_string(),
        }),
    }
}

/// Fail naming the first of `names` that `v` lacks, then check each node `v` holds.
fn unshaped(v: &Json, at: &str, names: &[&str]) -> Result<(), Miss> {
    if let Some(m) = names.iter().find(|m| v.get(m).is_none()) {
        return Err(Miss {
            at: format!("{at}.{m}"),
            expected: format!("a member `{m}`"),
            actual: v.to_string(),
        });
    }
    let each = |member: &str, names: &[&str]| -> Result<(), Miss> {
        let at = format!("{at}.{member}");
        match v.get(member) {
            Some(Json::Array(xs)) => xs
                .iter()
                .enumerate()
                .try_for_each(|(i, x)| unshaped(x, &format!("{at}[{i}]"), names)),
            Some(x) if member == "actual" || member == "root" || member == "child" => {
                unshaped(x, &at, names)
            }
            Some(x) if matches!(member, "children" | "arms" | "pruned") => Err(Miss {
                at,
                expected: "an array".into(),
                actual: x.to_string(),
            }),
            _ => Ok(()),
        }
    };
    if let Some(s) = v.get("stage").filter(|s| *s != "compile" && *s != "start") {
        return Err(Miss {
            at: format!("{at}.stage"),
            expected: "`compile` or `start`".into(),
            actual: s.to_string(),
        });
    }
    let node = ["kind", "estimate", "children"];
    each("root", &node)?;
    each("child", &node)?;
    each("children", &node)?;
    each("arms", &["name", "child"])?;
    each("pruned", &["name", "stage"])?;
    each("actual", &ACTUAL)
}

/// Check that `node`, at `at` in the document of an explain that ran its statement, and every
/// node below it through children and arms, has a member `actual`.
fn unmeasured(node: &Json, at: &str) -> Result<(), Miss> {
    if node.get("actual").is_none() {
        return Err(Miss {
            at: format!("{at}.actual"),
            expected: "a member `actual`".into(),
            actual: node.to_string(),
        });
    }
    let children = node
        .get("children")
        .and_then(Json::as_array)
        .into_iter()
        .flatten();
    for (i, c) in children.enumerate() {
        unmeasured(c, &format!("{at}.children[{i}]"))?;
    }
    let arms = node
        .get("arms")
        .and_then(Json::as_array)
        .into_iter()
        .flatten();
    for (i, a) in arms.enumerate() {
        if let Some(c) = a.get("child") {
            unmeasured(c, &format!("{at}.arms[{i}].child"))?;
        }
    }
    Ok(())
}

/// Check each member of `want` that `known` names against the same member of `got` with
/// `each`, a `null` one matching a member `got` omits; any other member differs.
fn members(
    at: &str,
    want: &Json,
    got: &Json,
    known: &[&str],
    each: impl Fn(&str, &str, &Json, &Json) -> Result<(), Miss>,
) -> Result<(), Miss> {
    let Json::Object(ms) = want else {
        return Err(Miss {
            at: at.to_owned(),
            expected: want.to_string(),
            actual: got.to_string(),
        });
    };
    for (name, w) in ms {
        let at = format!("{at}.{name}");
        if !known.contains(&name.as_str()) {
            return Err(Miss {
                at,
                expected: w.to_string(),
                actual: "a member no plan step compares".into(),
            });
        }
        match got.get(name) {
            Some(g) => each(&at, name, w, g)?,
            None if w.is_null() => {}
            None => {
                return Err(Miss {
                    at,
                    expected: w.to_string(),
                    actual: shown(None),
                });
            }
        }
    }
    Ok(())
}

fn top(want: &Json, got: &Json) -> Result<(), Miss> {
    members("", want, got, &TOP, |at, name, w, g| match name {
        "root" => node(at, w, g),
        "change" => equal(at, &sorted(w), &sorted(g)),
        _ => equal(at, w, g),
    })
}

/// Returns array `v` with its elements in order of their JSON text, any other value as it is.
fn sorted(v: &Json) -> Json {
    let Json::Array(xs) = v else {
        return v.clone();
    };
    let mut xs = xs.clone();
    xs.sort_by_key(Json::to_string);
    Json::Array(xs)
}

/// Returns member `name` of `rows` when they are the one row of an explain, with its form.
fn row_member<'a>(form: &'a Form, rows: &'a [Value], name: &str) -> Option<(&'a Form, &'a Value)> {
    let Form::Record(fields) = form else {
        return None;
    };
    let i = fields.iter().position(|(n, _)| n == name)?;
    match rows {
        [Value::Record(fs)] => Some((&fields[i].1, fs.get(i)?)),
        _ => None,
    }
}

/// Returns `v`, of form `form`, as JSON: an integer or text as itself, a record as an object, a
/// set as an array and a constructor with no fields as its name; `None` for any other value.
fn json(form: &Form, v: &Value) -> Option<Json> {
    Some(match (form, v) {
        (_, Value::Int(n)) => Json::from(*n),
        (_, Value::Text(t)) => Json::from(t.as_ref()),
        (Form::Record(fs), Value::Record(vs)) => Json::Object(
            (fs.iter().zip(vs.iter()))
                .map(|((n, f), v)| Some((n.clone(), json(f, v)?)))
                .collect::<Option<_>>()?,
        ),
        (Form::Set { elem, .. }, Value::Set(xs)) => {
            Json::Array(xs.iter().map(|x| json(elem, x)).collect::<Option<_>>()?)
        }
        (Form::Sum { ctors, .. }, Value::Ctor(c, fs)) if fs.is_empty() => {
            Json::from(ctors.get(*c as usize)?.name.as_str())
        }
        _ => return None,
    })
}

/// Match node `want` against `got`: its `kind` and `estimate` as equal, its arms and pruned
/// constructors as sets by `name`, the rows and loops of its actual, and each of its children against a node below `got`, the
/// first in preorder after the one the child before matched. A child no node matches differs
/// where the candidate that matched furthest differs.
fn node(at: &str, want: &Json, got: &Json) -> Result<(), Miss> {
    members(at, want, got, &NODE, |at, name, w, g| match name {
        "arms" | "pruned" => {
            let (ws, gs) = (array(w), array(g));
            if ws.len() != gs.len() {
                return equal(at, w, g);
            }
            let known: &[&str] = if name == "arms" { &ARM } else { &PRUNED };
            ws.iter().try_for_each(|w| {
                let at = format!("{at}[{}]", w["name"].as_str().unwrap_or_default());
                match gs.iter().find(|g| g.get("name") == w.get("name")) {
                    Some(g) => members(&at, w, g, known, |at, name, w, g| match name {
                        "child" => node(at, w, g),
                        _ => equal(at, w, g),
                    }),
                    None => Err(Miss {
                        at,
                        expected: w.to_string(),
                        actual: shown(None),
                    }),
                }
            })
        }
        "actual" => members(at, w, g, &ACTUAL[..2], |at, _, w, g| equal(at, w, g)),
        "kind" | "estimate" => equal(at, w, g),
        _ => {
            let below = descendants(got);
            let rank = |m: &Miss| (m.at.len(), m.actual != shown(None));
            let mut from = 0;
            for (i, w) in array(w).iter().enumerate() {
                let at = format!("{at}[{i}]");
                let mut deepest = Miss {
                    at: at.clone(),
                    expected: w.to_string(),
                    actual: "no node below matches".into(),
                };
                let found = (from..below.len()).find(|&j| match node(&at, w, below[j]) {
                    Ok(()) => true,
                    Err(miss) => {
                        if rank(&miss) > rank(&deepest) {
                            deepest = miss;
                        }
                        false
                    }
                });
                from = found.ok_or(deepest)? + 1;
            }
            Ok(())
        }
    })
}

fn array(v: &Json) -> &[Json] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// Fail naming where expected node `want` holds a value that is no array where one belongs, an
/// empty `children` or `actual`, or an arm or pruned entry without a `name` or with a repeated one.
fn unsound(want: &Json, at: &str) -> Result<(), (String, &'static str)> {
    for (m, w) in want.as_object().into_iter().flatten() {
        let at = format!("{at}.{m}");
        let named = |x: &Json| x.get("name").and_then(Json::as_str).map(str::to_owned);
        let names: Option<Vec<String>> = array(w).iter().map(named).collect();
        let why = match m.as_str() {
            "children" | "arms" | "pruned" if !w.is_array() => "is no array",
            "actual" if w.as_object().is_some_and(serde_json::Map::is_empty) => "compares nothing",
            "children" if array(w).is_empty() => "compares nothing",
            "arms" | "pruned" if names.is_none() => "holds an entry with no `name`",
            "arms" | "pruned"
                if names
                    .as_ref()
                    .is_some_and(|n| (1..n.len()).any(|i| n[..i].contains(&n[i]))) =>
            {
                "names an entry twice"
            }
            _ => {
                let mut nodes = array(w).iter().enumerate();
                match m.as_str() {
                    "root" => unsound(w, &at)?,
                    "children" => nodes.try_for_each(|(i, x)| unsound(x, &format!("{at}[{i}]")))?,
                    "arms" => nodes.try_for_each(|(_, x)| {
                        let name = x["name"].as_str().unwrap_or_default();
                        unsound(&x["child"], &format!("{at}[{name}].child"))
                    })?,
                    _ => {}
                }
                continue;
            }
        };
        return Err((at, why));
    }
    Ok(())
}

/// Returns the nodes below `node` in preorder, through children and the child of each arm.
fn descendants(node: &Json) -> Vec<&Json> {
    let mut out = Vec::new();
    let arms = node
        .get("arms")
        .and_then(Json::as_array)
        .into_iter()
        .flatten();
    let children = node
        .get("children")
        .and_then(Json::as_array)
        .into_iter()
        .flatten();
    for c in children.chain(arms.filter_map(|a| a.get("child"))) {
        out.push(c);
        out.extend(descendants(c));
    }
    out
}
