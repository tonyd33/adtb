//! The shapes of structural operators the generator draws over a relation of their own, each
//! applied as the log records it with no engine and judged against what its model predicts: the
//! refusal and its reason, or the declarations it leaves, then each migration that follows it.

use std::collections::BTreeMap;

use adtb_lang::evolve::{Failed as Judged, Source};
use adtb_testkit::schemas::{self, Kind, Migration, Op, Reach};
use adtb_testkit::{corpus, profile};

use super::super::migrations::{decls, diff, reasons, schema_shape};
use super::super::seeds_of;

/// How many seeds a shape and kind may draw for each time its floor asks it.
const TRIES: usize = 8;

/// Returns how many times each shape and kind must be judged: once, eight times under deep.
fn wanted() -> usize {
    profile::count(1) as usize
}

/// The broken shapes refused only as new text: an open replaying a log that holds one applies it.
const REPLAYED: [(Kind, Reach); 3] = [
    (Kind::Split, Reach::SplitCheckComputed),
    (Kind::Split, Reach::SplitCheckFnComputed),
    (Kind::Split, Reach::ReadsUnjudged),
];

/// Returns why the names of the last migration of `source`'s log do not resolve.
fn named(source: &Source) -> Result<(), String> {
    let last = (source.log().last()).ok_or("the log holds no migration")?;
    last.names()
        .map(drop)
        .map_err(|e| format!("its logged names do not resolve: {e:?}"))
}

/// Returns why migration `text`, refused over `source` as new text, does not apply, check and
/// name its text as an open replays it from the log, or leaves a check it adds with a predicate
/// other than the one its `add check` writes.
fn replayed(source: &Source, text: &str) -> Result<(), String> {
    let _spend = adtb_lang::limit::Spend::unbounded();
    let file = super::parsed(text)?;
    let next = (source.migrate(&file, text))
        .map_err(|e| format!("refused as an open replays it from the log: {e:?}"))?;
    next.check()
        .map_err(|ds| format!("does not check as an open replays it: {ds:?}"))?;
    named(&next).map_err(|e| format!("as an open replays it, {e}"))?;
    let added = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("add check "));
    let mut judged = 0;
    for add in added {
        let (name, rest) = add
            .split_once(" on ")
            .ok_or(format!("`{add}` names no scope"))?;
        let at = rest
            .find(" (")
            .ok_or(format!("`{add}` writes no predicate"))?;
        let (head, predicate) = (format!("check {name} on "), &rest[at..]);
        let kept = next.decls.iter().find(|d| d.text.starts_with(&head));
        match kept {
            Some(d) if d.text.ends_with(predicate) => judged += 1,
            Some(d) => return Err(format!("replays `{add}` as `{}`", d.text)),
            None => return Err(format!("replays `{add}` as no check")),
        }
    }
    if judged == 0 {
        return Err("adds no check".into());
    }
    Ok(())
}

/// Returns the source migration `text` leaves over `source`, recorded as the engine records new
/// text, or the messages it is refused for. Fail when it applies but its names do not resolve,
/// as it records it or as its log entry gives them.
fn applied(source: &Source, text: &str) -> Result<Result<Source, Vec<String>>, String> {
    let file = super::parsed(text)?;
    match source.record(&file, text, true) {
        Ok((next, _, r)) => {
            r.resolved()
                .map_err(|ds| format!("applies but is not named: {ds:?}"))?;
            named(&next).map_err(|e| format!("applies but {e}"))?;
            Ok(Ok(next))
        }
        Err(Judged::Refused(r)) => Ok(Err(super::messages(&r))),
        Err(Judged::Broken(d)) => Err(format!("the migration model fails: {}", d.message)),
    }
}

/// Returns whether migration `m`, drawn over `source`, was named, or why it, or a migration
/// following it in its shape, is not judged as predicted.
fn judged(source: &Source, m: &Migration) -> Result<bool, String> {
    let _spend = adtb_lang::limit::Spend::unbounded();
    let mut held = vec![source.clone()];
    match (m.broken(), applied(source, &m.text())?) {
        (Some(b), Err(why)) => {
            let why: Vec<&str> = why.iter().map(String::as_str).collect();
            let op = &m.ops()[b];
            reasons::stated(op, &why, &[]).map_err(|want| {
                format!("refused for another reason: wants {want}, gives {why:?}")
            })?;
            return match op.reach() {
                Some(r) if REPLAYED.contains(&(op.kind(), r)) => {
                    replayed(source, &m.text()).map(|()| true)
                }
                _ => Ok(false),
            };
        }
        (Some(b), Ok(_)) => return Err(format!("admits broken `{}`", m.ops()[b].text())),
        (None, Err(why)) => {
            return Err(format!(
                "refuses a migration meeting its preconditions: {why:?}"
            ));
        }
        (None, Ok(next)) => {
            let schema = next
                .check()
                .map_err(|ds| format!("does not check: {ds:?}"))?;
            let (want, got) = (m.applied(0, 0).shape(), schema_shape(schema.schema()));
            if want != got {
                return Err(format!("leaves other declarations:\n{}", diff(&want, &got)));
            }
            held.push(next);
        }
    }
    for (text, refused) in m.ops().iter().flat_map(Op::then) {
        let now = held.last().expect("the source the shape was drawn over");
        match (applied(now, &text)?, refused) {
            (Err(why), true) => {
                let depends = reasons::DEPENDS.map(String::from);
                if !why.iter().any(|w| reasons::reverted(w, &depends)) {
                    return Err(format!("`{text}` is refused for another reason: {why:?}"));
                }
                return Ok(true);
            }
            (Ok(next), false) => {
                if let Some(v) = text.strip_prefix("module app\nrevert ") {
                    let v: u64 = v.trim().parse().map_err(|e| format!("`{text}`: {e}"))?;
                    let lines =
                        |s: &Source| decls(s).into_iter().map(|(m, t)| format!("[{m}] {t}"));
                    let was = held.iter().find(|s| s.version() == v - 1);
                    let was: Vec<String> = was.into_iter().flat_map(lines).collect();
                    let now: Vec<String> = lines(&next).collect();
                    if was != now {
                        return Err(format!("`{text}` does not restore:\n{}", diff(&was, &now)));
                    }
                }
                held.push(next);
            }
            (Err(why), false) => return Err(format!("`{text}` is refused: {why:?}")),
            (Ok(_), true) => return Err(format!("`{text}` commits")),
        }
    }
    Ok(true)
}

/// Returns the migration of shape `reach` drawn as `kind` the way `shapes.txt` states at `way`
/// among those for them, over the schema of the case of `seed`, the first step alone, with the
/// source of that schema.
fn drawn(
    seed: u64,
    (reach, kind, way): (Reach, Kind, usize),
) -> Result<Option<(Source, Migration)>, String> {
    let case = schemas::case(seed, 0);
    let source = applied(&Source::default(), &corpus::migration(&case.decls())?)?
        .map_err(|why| format!("the checker refuses the schema: {why:?}"))?;
    let m = case.shaped(seed, (kind, reach, way), 2);
    let m = m.and_then(|m| m.prefix(1));
    Ok(
        m.filter(|m| m.ops().iter().any(|o| o.reach() == Some(reach)))
            .map(|m| (source, m)),
    )
}

#[test]
fn each_structural_shape_applies_as_predicted() {
    let _spend = adtb_lang::limit::Spend::unbounded();
    let first = seeds_of(1).start;
    let (mut reached, mut named) = (BTreeMap::new(), BTreeMap::new());
    let mut failures = Vec::new();
    for reach in Reach::STRUCTURAL {
        for kind in reach.kinds() {
            let ways = schemas::stated().filter(|(r, k, ..)| (*r, *k) == (reach, kind));
            for (way, (.., commits, _, _)) in ways.enumerate() {
                let name = format!("{reach:?} as {kind:?}, way {way}");
                let (mut hits, mut names) = (0, 0);
                for seed in (first..).take(wanted() * TRIES) {
                    if hits == wanted() {
                        break;
                    }
                    match drawn(seed, (reach, kind, way)) {
                        Ok(Some((source, m))) => match judged(&source, &m) {
                            Ok(was_named) => {
                                hits += 1;
                                names += usize::from(was_named);
                            }
                            Err(e) => {
                                failures.push(format!("seed {seed}, {name}: {e}\n{}", m.text()));
                            }
                        },
                        Ok(None) => {}
                        Err(e) => failures.push(format!("seed {seed}, {name}: {e}")),
                    }
                }
                reached.insert(name.clone(), hits);
                if commits || REPLAYED.contains(&(kind, reach)) {
                    named.insert(name, names);
                }
            }
        }
    }
    eprintln!("structural shapes judged: {reached:?}, named: {named:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n----\n"));
    for (name, hits) in reached {
        profile::assert_reached(&name, hits, wanted());
    }
    for (name, &n) in &named {
        profile::assert_reached(&format!("{name}, named"), n, 1);
    }
    profile::assert_reached("ways that commit or replay", named.len(), 1);
}

/// The engine script storing each shape that commits or that `REPLAYED` lists as a log an
/// earlier release wrote, each numbered in its header and drawn with names ending in its number.
const STORED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../adtb-sim/scripts/oplog/a-stored-log-of-every-structural-shape-reopens-keeping-each-check-as-written.test"
);

#[test]
fn the_stored_log_script_holds_each_shape_that_commits_or_replays() {
    let script = std::fs::read_to_string(STORED).unwrap_or_else(|e| panic!("{STORED}: {e}"));
    let header: Vec<&str> = (script.lines())
        .skip_while(|l| !l.ends_with("by the number in their names:"))
        .skip(1)
        .map_while(|l| l.strip_prefix("# "))
        .collect();
    let mut numbered: Vec<(String, String)> = (header.join(" ").trim_end_matches('.'))
        .split(", ")
        .filter_map(|e| e.split_once(' '))
        .map(|(n, label)| (n.to_owned(), label.to_owned()))
        .collect();
    let (mut missing, mut held) = (Vec::new(), 0);
    for (reach, kind, commits, ops, then) in schemas::stated() {
        if !commits && !REPLAYED.contains(&(kind, reach)) {
            continue;
        }
        let label = format!("{reach:?} as {kind:?}");
        let Some(at) = numbered.iter().position(|(_, l)| *l == label) else {
            missing.push(format!("{label}: no number in the header"));
            continue;
        };
        let (n, _) = numbered.remove(at);
        let named = |text: &str| {
            let names = [
                ("{t}", "T"),
                ("{r}", "r"),
                ("{k}", "K"),
                ("{c}", "c"),
                ("{g}", "g"),
            ];
            let text = (names.iter()).fold(text.to_owned(), |t, (from, to)| {
                t.replace(from, &format!("{to}{n}"))
            });
            let lines: Vec<String> = text.lines().map(|l| format!("  {l}")).collect();
            format!("  module app\n{}\n", lines.join("\n"))
        };
        let after = then
            .iter()
            .filter(|(t, refused)| !refused && !t.contains("{v}") && !t.contains("{w}"));
        for text in std::iter::once(ops.join("\n")).chain(after.map(|(t, _)| t.clone())) {
            if script.contains(&named(&text)) {
                held += 1;
            } else {
                missing.push(format!("{label} as {n}: no migration\n{}", named(&text)));
            }
        }
    }
    let unlisted = numbered
        .iter()
        .map(|(n, l)| format!("{n} {l}: no shape of `shapes.txt`"));
    missing.extend(unlisted);
    assert!(missing.is_empty(), "{STORED}:\n{}", missing.join("\n"));
    assert!(held > 0, "{STORED} holds no shape");
}
