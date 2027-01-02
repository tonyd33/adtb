//! A bundle live from before the first migration of a case: what it inserts is the row it would
//! have inserted at its pin, carried by the migrations since as the generator's model carries it,
//! but that a field the pin lacks takes its default; what it reads is what it wrote.

use adtb_testkit::Rng;

use super::super::pinned::{called_got, pinned_to, stated};
use super::*;

/// The most cases a default run walks, stopping at the one that meets the last of [`FLOORS`].
const BOUND: u64 = 24;

/// What a run meets at least once. A walk draws a migration for each but the last in turn, and then
/// one of any kind.
const FLOORS: [&str; 7] = [
    "held copy",
    "refused for the bundle",
    "row copy",
    "default",
    "copy of a default",
    "move",
    "late read",
];

/// The draws a migration gets to be what its turn asks.
const TRIES: u64 = 64;

/// Run a bundle live over the case of `seed` and its migrations, counting what it meets.
fn walk(seed: u64, reached: &mut BTreeMap<String, usize>) -> Result<(), Finding> {
    let mut case = schemas::case(seed, 12);
    let mut log = vec![corpus::migration(&case.decls()).map_err(|e| found("no schema", e))?];
    let mut fx = reference(&case, &Rows::default())?;
    let (mut bundle, mut puts) = (String::new(), 0);
    for w in case.stmts().iter().map(schemas::Stmt::text) {
        if w.starts_with("insert") && fx.run(w).is_ok() {
            puts += 1;
            bundle += &format!("txn w{puts} () -> I64 = transact\n  {w}\n  return 0\n");
        }
    }
    let mut pinned = Vec::new();
    // A move of a field has no translation under a read of its relation.
    for (r, _) in case.relations().iter().skip(seed as usize % 2).step_by(3) {
        let (q, t) = (format!("from x in {r} select x"), r.replace('r', "T"));
        bundle += &format!("query q{r} () -> Set ({t}) = {q}\n");
        pinned.push(stated(&fx, &q));
    }
    let options = pinned_to(&log[0], &bundle);
    let call = |db: &_, i: usize| called_got(db, "web-1.0", i as u32 + 1);
    let put = |db: &_| {
        let wrote = (0..puts).map(|i| call(db, i)).collect::<Vec<Got>>();
        assert_eq!(
            wrote,
            vec![Got::Rows(vec![Value::Int(0)]); puts],
            "{bundle}"
        );
    };
    let open = |rt, log: &[String]| {
        let log = adtb::Log::new(log.to_vec());
        Database::open_in(rt, "differential.adt", &log, &options)
    };
    let mut sim = Sim::new(seed, Config::default());
    process(&mut sim, |rt| {
        let db = open(rt, &log).expect("the bundle registers");
        put(&db);
        close(db);
    });
    // The rows the file holds, and those an insert at the pin leaves.
    let mut stored = held(&fx, &case)?;
    let mut given = stored.clone();
    for k in 0..if every_case() { 28 } else { 7 } {
        let turn = k as usize % FLOORS.len();
        if !every_case() && FLOORS[turn..].iter().all(|f| reached.contains_key(*f)) {
            break;
        }
        let what = *FLOORS[..6].get(turn).unwrap_or(&"any");
        let drawn = (0..TRIES).find_map(|t| {
            let at = t << 48 | seed << 8 | k;
            let kinds: &[Kind] = match what {
                "any" => &Kind::ALL,
                "move" => &[Kind::MoveFieldUp, Kind::MoveFieldDown],
                "refused for the bundle" => &[Kind::DropField, Kind::DropRelation],
                _ => {
                    let drawn = case.copying(at, what == "held copy", what == "default")?;
                    let text = drawn.0.text();
                    let from = text.trim_end().rsplit("x.").next().unwrap_or_default();
                    let filled = log.iter().any(|m| m.contains(&format!(".{from} = ")));
                    let wanted = filled || what != "copy of a default";
                    let copied = wanted && drawn.0.rows(&stored) != Ok(stored.clone());
                    let differs = what != "default" || drawn.0.rows(&given) != drawn.1.rows(&given);
                    return (copied && differs).then_some(drawn);
                }
            };
            let kind = *Rng::new(at).pick(kinds);
            let m = case.migration(at, (kind, false, None), log.len() as u64 + 1);
            let m = m?.prefix(1)?;
            let text = m.text();
            let wanted = !text.contains(" default ") && (what != "move" || text.contains(".g"));
            wanted.then(|| (m.clone(), m))
        });
        let Some((m, as_given)) = drawn else {
            continue;
        };
        log.push(m.text());
        let after = m.applied(0, 0);
        let ran = process(&mut sim, |rt| {
            let db = open(rt, &log)?;
            let read = (puts..).take(pinned.len());
            let before = (rows(&db, &after), read.map(|i| call(&db, i)).collect());
            let all = after.relations().into_iter();
            let all: Vec<String> = all.map(|(r, _)| format!("delete x in {r}")).collect();
            super::super::write(&db, &[format!("({})", all.join(", "))]);
            put(&db);
            let now = rows(&db, &after);
            close(db);
            Ok((before, now))
        });
        let ended = match &ran {
            Ok(_) => "live",
            Err(OpenError::MigrationRefused { reason, .. }) => {
                match reason.to_string().contains("bundle web-1.0") {
                    true => "refused for the bundle",
                    false => "refused",
                }
            }
            Err(e) => return Err(found("the file does not open", format!("{e:?}"))),
        };
        for o in m.ops() {
            *reached
                .entry(format!("{:?} {ended}", o.kind()))
                .or_default() += 1;
        }
        let Ok(((carried, read), now)) = ran else {
            *reached.entry(ended.to_owned()).or_default() += 1;
            log.pop();
            continue;
        };
        let image = |m: &Migration, rows| m.rows(rows).map_err(|e| found("no model", e));
        (stored, given) = (image(&m, &stored)?, image(&as_given, &given)?);
        let (carried, now): (Rows, Rows) = (carried?, now?);
        if (&carried, &now, &read) != (&stored, &given, &pinned) {
            let rows = [(&stored, &carried), (&given, &now)].map(|(a, b)| rows_diff(&after, a, b));
            let text = format!(
                "{rows:?}\n{read:?}, not {pinned:?}\n{bundle}{}",
                log.join("\n")
            );
            return Err(found("the bundle does not do what it did at its pin", text));
        }
        *reached.entry(what.to_owned()).or_default() += 1;
        if log.len() > 3 {
            *reached.entry("late read".to_owned()).or_default() += 1;
        }
        (stored, case) = (given.clone(), after);
    }
    Ok(())
}

#[test]
fn a_bundle_live_across_generated_migrations_inserts_and_reads_what_it_did_at_its_pin() {
    let mut reached = BTreeMap::new();
    for seed in seeds_of(if every_case() { 2 } else { BOUND }) {
        walk(seed, &mut reached).unwrap_or_else(|f| panic!("seed {seed}: {}: {}", f.sig, f.text));
        if !every_case() && FLOORS.iter().all(|f| reached.contains_key(*f)) {
            println!("every floor met by seed {seed}");
            break;
        }
    }
    println!("{reached:?}");
    for what in FLOORS {
        assert_reached(what, reached.get(what).copied().unwrap_or(0), 1);
    }
}
