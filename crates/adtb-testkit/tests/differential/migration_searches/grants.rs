//! Every grant a split, a merge or a rename carries is revoked by the revoke statement printed for
//! it: the statement applies, and the role then holds nothing of the grant's privilege on the
//! constructors it covered.

use std::sync::Mutex;

use adtb_lang::evolve::{GrantSel, GrantTarget, Granted, LogGrant};

use super::*;

/// The kinds that carry grants, scheduled in turn.
const CARRIERS: [Kind; 3] = [Kind::Split, Kind::Merge, Kind::RenameRelation];

/// The shapes of carried grant the search counts, each a floor.
const SHAPES: [&str; 5] = [
    "a constructor list",
    "a listed field list",
    "a frozen field list",
    "an update",
    "a split's constructor list with a frozen field list",
];

/// Returns the name a floor of the search counts rows carried by `kind` under.
fn carrier(kind: Kind) -> &'static str {
    match kind {
        Kind::Split => "a split",
        Kind::Merge => "a merge",
        _ => "a rename",
    }
}

/// Returns grant statements of module `app` giving the search's role, on each relation of
/// `schema`, `read`, `insert`, `delete` and `retag` on the whole relation, `read` and `update`
/// on its first constructor without a field list, and with two constructors or more, grants on
/// a list of the first two: `read` with a field list, `retag` and `insert`, with `update` of one
/// field listed. Each statement is a migration of its own.
fn granting(schema: &Schema) -> Vec<String> {
    let role = schemas::ROLE;
    let mut out = Vec::new();
    let mut grant = |p: String| out.push(format!("module app\ngrant {p} to {role}\n"));
    for (r, _) in app_relations(schema) {
        let name = &schema.relation(r).name;
        for p in ["read", "insert", "delete"] {
            grant(format!("{p} {name}"));
        }
        grant(format!("retag {name} -> {name}"));
        let def = schema.ty(elem(schema, r));
        let ctors = def.ctors();
        let Some(first) = ctors.first() else {
            continue;
        };
        grant(format!("read {name}.{}", first.name));
        grant(format!("update {name}.{}", first.name));
        let [a, b, ..] = ctors else {
            continue;
        };
        let pair = format!("{name}.({} | {})", a.name, b.name);
        let mut fields: Vec<String> = def.header().iter().map(|f| f.name.clone()).collect();
        let field = a.fields.first().map(|f| format!("{}.{}", a.name, f.name));
        fields.extend(field.clone());
        if !fields.is_empty() {
            grant(format!("read {pair} ({})", fields.join(", ")));
        }
        if let Some(f) = field {
            grant(format!("update {pair} ({f})"));
        }
        grant(format!("retag {pair} -> {name}"));
        grant(format!("insert {pair}"));
    }
    out
}

/// Returns each shape of [`SHAPES`] grant `g`, carried by `kind`, has.
fn shapes(kind: Kind, g: &Granted) -> Vec<&'static str> {
    let listed = |t: &GrantTarget| matches!(&t.sel, GrantSel::Ctors(cs) if cs.len() > 1);
    let mut out = Vec::new();
    if covering(g).is_some_and(listed) {
        out.push(SHAPES[0]);
    }
    if let Granted::Read(t, fs) | Granted::Update(t, fs) = g {
        out.push(if fs.listed { SHAPES[1] } else { SHAPES[2] });
        if kind == Kind::Split && !fs.listed && listed(t) {
            out.push(SHAPES[4]);
        }
    }
    if matches!(g, Granted::Update(..)) {
        out.push(SHAPES[3]);
    }
    out
}

/// Returns the target whose constructors a grant covers: a retag's source side.
fn covering(g: &Granted) -> Option<&GrantTarget> {
    match g {
        Granted::Read(t, _)
        | Granted::Insert(t)
        | Granted::Update(t, _)
        | Granted::Delete(t)
        | Granted::Retag(t, _, _) => Some(t),
        Granted::CallFn(_) => None,
    }
}

/// Returns why the revoke `Granted::revoked` prints for some grant of `source` does not revoke
/// it: it is refused, leaves the grant held, or takes a grant of another role, privilege or
/// relation.
fn unrevoked(source: &Source) -> Option<String> {
    let _spend = adtb_lang::limit::Spend::unbounded();
    let schema = match source.schema() {
        Ok(s) => s,
        Err(ds) => return Some(format!("the source does not build: {ds:?}")),
    };
    let relation = |g: &LogGrant| covering(&g.privilege).map(|t| t.relation);
    for g in &source.grants {
        let Some(revoke) = g.privilege.revoked_in(&schema) else {
            return Some(format!("no revoke prints for {g:?}"));
        };
        let text = format!("module app\nrevoke {revoke} from {}\n", g.role);
        let file = match parse_migration(&text, Options::default()).ok() {
            Ok(f) => f,
            Err(ds) => return Some(format!("`{text}` does not parse: {ds:?}")),
        };
        let after = match source.migrate(&file, &text) {
            Ok(s) => s,
            Err(e) => return Some(format!("`{text}` is refused: {e:?}")),
        };
        let held = |x: &LogGrant| x.role == g.role && x.privilege == g.privilege;
        if let Some(kept) = after.grants.iter().find(|x| held(x)) {
            return Some(format!("`{text}` leaves {kept:?}"));
        }
        let apart = |x: &LogGrant| {
            x.role != g.role
                || x.privilege.privilege() != g.privilege.privilege()
                || relation(x) != relation(g)
        };
        let taken = source
            .grants
            .iter()
            .find(|x| apart(x) && !after.grants.contains(x));
        if let Some(taken) = taken {
            return Some(format!("`{text}` takes {taken:?}"));
        }
    }
    None
}

/// Returns the grants of `after` a migration carried from `before`: those held before it with
/// other ids or another printed target.
fn carried<'a>(before: &Source, after: &'a Source) -> Vec<&'a LogGrant> {
    let printed = |s: &Source| -> Vec<(String, Option<String>)> {
        let schema = s.schema().ok();
        s.grants
            .iter()
            .map(|g| {
                let text = schema.as_ref().and_then(|sc| g.privilege.target_text(sc));
                (g.role.clone(), text)
            })
            .collect()
    };
    let was = printed(before);
    let same = |g: &LogGrant| before.grants.iter().any(|b| b == g);
    after
        .grants
        .iter()
        .zip(printed(after))
        .filter(|(g, text)| {
            let had = before.grants.iter().any(|b| {
                b.role == g.role
                    && b.privilege.privilege() == g.privilege.privilege()
                    && covering(&b.privilege).map(|t| t.relation)
                        == covering(&g.privilege).map(|t| t.relation)
            });
            had && (!same(g) || !was.contains(text))
        })
        .map(|(g, _)| g)
        .collect()
}

/// The role that holds, while a split is steered, a `read` without a field list on each
/// constructor alone.
const STEER: &str = "steer";

/// Returns a migration of module `app` granting [`STEER`] `read` on each constructor of each
/// relation of `schema` alone, without a field list.
fn each_constructor(schema: &Schema) -> String {
    let mut out = String::from("module app\n");
    for (r, _) in app_relations(schema) {
        let name = &schema.relation(r).name;
        for c in schema.ty(elem(schema, r)).ctors() {
            out.push_str(&format!("grant read {name}.{} to {STEER}\n", c.name));
        }
    }
    out
}

/// Revoke from `walk` each grant of [`STEER`] by the revoke printed for it. Returns why one is
/// refused.
fn unsteer(walk: &mut Walk) -> Result<(), String> {
    let schema = walk.source.schema().map_err(|ds| format!("{ds:?}"))?;
    let mut text = String::from("module app\n");
    for g in walk.source.grants.iter().filter(|g| g.role == STEER) {
        let revoke = g.privilege.revoked_in(&schema);
        let revoke = revoke.ok_or_else(|| format!("no revoke prints for {g:?}"))?;
        text.push_str(&format!("revoke {revoke} from {STEER}\n"));
    }
    match walk.apply(&text)? {
        Some(_) => Ok(()),
        None => Err(format!("`{text}` is refused")),
    }
}

/// Returns migration `k` of kind `kind` drawn over `walk`; while `steer`, the first of more
/// draws whose carry gives a grant the split shape of [`SHAPES`], else the first drawn.
fn steered(walk: &Walk, k: u64, kind: Kind, steer: bool) -> Option<Migration> {
    if !steer {
        return walk.draw(k, kind);
    }
    let mut first = None;
    for m in walk.draws(k, kind, DRAWS * 4) {
        let text = m.text();
        let next = parsed(&text)
            .ok()
            .and_then(|file| walk.source.record(&file, &text, true).ok());
        if let Some((next, _, _)) = next
            && carried(&walk.source, &next)
                .iter()
                .any(|g| shapes(kind, &g.privilege).contains(&SHAPES[4]))
        {
            return Some(m);
        }
        first.get_or_insert(m);
    }
    first
}

#[test]
fn every_carried_grant_is_revoked_by_its_printed_revoke() {
    let counts = Mutex::new(BTreeMap::new());
    let checked = AtomicUsize::new(0);
    let failures = each_seed(|seed, at| {
        let failed = |k, log: &[String], text: &str, finding| Failed {
            seed,
            k,
            log: log.to_vec(),
            text: text.to_owned(),
            finding,
        };
        let mut walk = match Walk::new(seed) {
            Ok(w) => w,
            Err(e) => return Some(failed(0, &[], "", e)),
        };
        let schema = match walk.source.schema() {
            Ok(s) => s,
            Err(ds) => return Some(failed(0, &walk.log, "", format!("{ds:?}"))),
        };
        for grant in granting(&schema) {
            if let Err(e) = walk.apply(&grant) {
                return Some(failed(0, &walk.log, &grant, e));
            }
        }
        let mut reached = BTreeMap::<&'static str, usize>::new();
        let floors = || CARRIERS.map(carrier).into_iter().chain(SHAPES);
        for k in 0..migrations() * STRETCH {
            if k >= migrations() && floors().all(|f| reached.contains_key(f)) {
                break;
            }
            let kind = CARRIERS[(k % CARRIERS.len() as u64) as usize];
            let steer = kind == Kind::Split;
            if steer {
                let now = match walk.source.schema() {
                    Ok(s) => s,
                    Err(ds) => return Some(failed(k, &walk.log, "", format!("{ds:?}"))),
                };
                let grants = each_constructor(&now);
                match walk.apply(&grants) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let why = "the steering grants are refused".to_owned();
                        return Some(failed(k, &walk.log, &grants, why));
                    }
                    Err(e) => return Some(failed(k, &walk.log, &grants, e)),
                }
            }
            let ended = |walk: &mut Walk| if steer { unsteer(walk) } else { Ok(()) };
            let Some(m) = steered(&walk, k, kind, steer) else {
                if let Err(e) = ended(&mut walk) {
                    return Some(failed(k, &walk.log, "", e));
                }
                continue;
            };
            let text = m.text();
            *at = Some(failed(k, &walk.log, &text, String::new()));
            let before = walk.source.clone();
            match walk.apply(&text) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    if let Err(e) = ended(&mut walk) {
                        return Some(failed(k, &walk.log, &text, e));
                    }
                    continue;
                }
                Err(e) => return Some(failed(k, &walk.log, &text, e)),
            }
            walk.case = m.applied(seed ^ k, 0);
            for g in carried(&before, &walk.source) {
                *reached.entry(carrier(kind)).or_default() += 1;
                for shape in shapes(kind, &g.privilege) {
                    *reached.entry(shape).or_default() += 1;
                }
            }
            if let Some(f) = unrevoked(&walk.source) {
                return Some(failed(k, &walk.log, &text, f));
            }
            checked.fetch_add(walk.source.grants.len(), Ordering::Relaxed);
            if let Err(e) = ended(&mut walk) {
                return Some(failed(k, &walk.log, &text, e));
            }
        }
        let mut counts = counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (floor, n) in reached {
            *counts.entry(floor).or_default() += n;
        }
        None
    });
    report("a carried grant revoked by its printed revoke", &failures);
    profile::assert_reached(
        "a grant revoked by its printed revoke",
        checked.into_inner(),
        1,
    );
    eprintln!("carried grants by floor: {counts:?}");
    let all: Vec<&'static str> = CARRIERS.map(carrier).into_iter().chain(SHAPES).collect();
    floors(counts, &all);
}
