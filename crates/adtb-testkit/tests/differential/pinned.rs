//! Contract: a live bundle returns after a migration what it returned before it, whatever its
//! queries unite, list, compare, group and count whole: two values that differ only in a field
//! the bundle's version lacks are one value to it. The expected rows are those the reference gives
//! the same text at the pinned version.

use std::cell::RefCell;
use std::collections::BTreeMap;

use adtb_lang::translate::Map;
use adtb_lang::types::{Base, Ty};

use super::*;

/// The transactions translated that read the row their `let` binds.
pub(super) static LETS: AtomicUsize = AtomicUsize::new(0);

/// The transactions translated that delete rows and insert them again, run once [`unseen`] gave a
/// field their pin lacks another value than its fill.
pub(super) static REPLACED: AtomicUsize = AtomicUsize::new(0);

/// Returns the updates that give each field the version after `from` adds to a constructor of a
/// relation of module `app` of `to`, of a type that says how, another value than it holds.
pub(super) fn unseen(from: &[String], to: &[String]) -> Result<Vec<String>, String> {
    let schema = |log: &[String]| {
        let source = adtb_lang::signature::replay(log.iter().map(String::as_str));
        let source = source.map_err(|e| format!("the log does not replay: {e:?}"))?;
        (source.schema()).map_err(|e| format!("the version does not build: {e:?}"))
    };
    let (from, to) = (schema(from)?, schema(to)?);
    let map = Map::new(&from, &to);
    let mut out = Vec::new();
    for r in from
        .relations
        .iter()
        .filter(|r| from.module(r.module).name == "app")
    {
        let Some(def) = map.def(r.elem_def) else {
            continue;
        };
        let at = from
            .relations
            .iter()
            .position(|s| std::ptr::eq(s, r))
            .expect("its own");
        let Some(rel) = map.relation(adtb_lang::types::RelId(at as u32)) else {
            continue;
        };
        let t = to.ty(def);
        for (k, c) in (0..).zip(t.ctors()) {
            let Some(was) = map.ctor_back(r.elem_def, k) else {
                continue;
            };
            let old = from.ty(r.elem_def);
            let kept: Vec<String> = (old.header().iter())
                .chain(&old.ctors()[was as usize].fields)
                .filter_map(|f| map.field(r.elem_def, Some(was), &f.name))
                .collect();
            let given: Vec<String> = (t.header().iter().chain(&c.fields))
                .filter(|f| !kept.contains(&f.name))
                .filter_map(|f| {
                    let n = &f.name;
                    Some(match &f.ty {
                        Ty::Base(Base::I64) => format!("{n}: x.{n} + 7"),
                        Ty::Base(Base::Text) => format!("{n}: x.{n} ++ \"~\""),
                        _ => return None,
                    })
                })
                .collect();
            if given.is_empty() {
                continue;
            }
            let name = &to.relation(rel).name;
            let of = match t.ctors() {
                [_] => name.clone(),
                _ => format!("{name}.{}", c.name),
            };
            out.push(format!(
                "update x in {of} set {} {{ x with {} }}",
                c.name,
                given.join(", ")
            ));
        }
    }
    Ok(out)
}

thread_local! {
    /// The forms of [`whole_forms`] translated across a migration that adds a field, by name, over the test running on this thread.
    static FORMED: RefCell<BTreeMap<&'static str, usize>> = const { RefCell::new(BTreeMap::new()) };
}

fn formed(form: &'static str) {
    FORMED.with_borrow_mut(|f| *f.entry(form).or_default() += 1);
}

/// Returns how often this thread's law translated the form of [`whole_forms`] it translated least.
pub(super) fn least_formed() -> usize {
    FORMED.with_borrow(|f| match f.len() == FORMS {
        true => f.values().copied().min().unwrap_or(0),
        false => 0,
    })
}

/// The forms [`whole_forms`] names.
const FORMS: usize = 5;

/// The operators no form of [`whole_forms`] is refused across: each keeps every field and
/// constructor of the version before it.
const CARRIES_WHOLE: [Operator; 17] = [
    Operator::AddRelation,
    Operator::AddConstructor,
    Operator::Enable,
    Operator::Deprecate,
    Operator::Disable,
    Operator::RenameType,
    Operator::RenameRelation,
    Operator::RenameConstructor,
    Operator::AddField,
    Operator::RenameField,
    Operator::AddIndex,
    Operator::DropIndex,
    Operator::AddUnique,
    Operator::AddDefault,
    Operator::DropDefault,
    Operator::AddCheck,
    Operator::RedefineFn,
];

/// Returns a query of each form that unites, lists or compares whole the rows of the first relation
/// of module `app` in `schema` whose rows `to`, the version after a migration, holds with other fields
/// or constructors, each with the name of its form; none when there is no such relation.
fn whole_forms(
    schema: &adtb_lang::schema::Schema,
    to: &adtb_lang::schema::Schema,
) -> Vec<(Option<&'static str>, String)> {
    let map = Map::new(schema, to);
    let changed = schema.relations.iter().find(|r| {
        let row = Ty::Data {
            def: r.elem_def,
            args: Vec::new(),
            ctors: None,
        };
        schema.module(r.module).name == "app" && map.whole(&row, true, false).is_err()
    });
    let Some(r) = changed else {
        return Vec::new();
    };
    let ctors = schema.ty(r.elem_def).ctors();
    let name = &r.name;
    let (a, b) = match ctors {
        [a, .., b] => (format!("{name}.{}", a.name), format!("{name}.{}", b.name)),
        _ => (name.clone(), name.clone()),
    };
    let forms: [(&'static str, String); FORMS] = [
        ("union", format!("{a} union {b}")),
        ("list", format!("from x in {name}, y in [x, x] select y")),
        (
            "comparison",
            format!("from x in {name}, y in {name} where x == y select key y"),
        ),
        (
            "count",
            format!("count(x for x in (from x in ({a} union {name}), y in [x, x] select y))"),
        ),
        (
            "group",
            format!("from x in {name} group x by {{ whole: x }} into g select count(y for y in g)"),
        ),
    ];
    forms.map(|(f, q)| (Some(f), q)).into()
}

/// A bundle of the pinned-query law, pinned at the version before a migration.
pub(super) struct Pinned {
    pub(super) name: String,
    pub(super) text: String,
    pub(super) registration: Registration,
    /// The query it registers, by its position among the case's, else none for the bundle whose
    /// one transaction writes every row of a constructor relation again unchanged.
    pub(super) query: Option<(usize, String)>,
}

/// Returns the bundles of the pinned-query law at the version `log` leaves that translate to the
/// version `to` leaves: one for each query of `case` that checks there, and one for each
/// constructor relation of module `app` whose transaction writes each of its rows again, by
/// upsert and by a delete and an insert, as a value stating its every field; and one for each of
/// [`whole_forms`].
/// Fail when one has no translation though every operator of the migration, `across`, lets it
/// through.
pub(super) fn law_bundles(
    log: &[String],
    to: &[String],
    case: &Case,
    across: &[Operator],
) -> Result<Vec<Pinned>, String> {
    use adtb_lang::parse::{Options, parse_adhoc};
    let replayed = |log: &[String]| {
        let source = adtb_lang::signature::replay(log.iter().map(String::as_str))
            .map_err(|e| format!("the log does not replay: {e:?}"))?;
        let compiled = source
            .check()
            .map_err(|e| format!("the version does not check: {e:?}"))?;
        Ok::<_, String>((source, compiled))
    };
    let (source, compiled) = replayed(log)?;
    let schema = compiled.schema();
    let later = replayed(to)?;
    let translates = |body: &str| {
        let p = adtb_lang::translate::Pinned::new(schema, &source, &later.1, &later.0, false);
        let p = match p {
            Ok(p) => p,
            Err(Refused::Untranslatable(_)) => return false,
            Err(e) => panic!("the translation to the later version fails: {e:?}"),
        };
        normal(&compiled, body).is_some_and(|(q, reads)| match p.query(&q, &reads) {
            Ok(_) => true,
            Err(Refused::Untranslatable(_)) => false,
            Err(e) => panic!("`{body}` fails to translate: {e:?}"),
        })
    };
    let hash = migrations::hex(&adtb::version_hash(&source).expect("the log resolves"));
    let header = |name: &str| {
        format!(
            "bundle {name} pins {} ({hash}) edition \"2026-10\"\nimport app\n",
            log.len()
        )
    };
    let committed = compiled.clone().commit().expect("a replayed log settles");
    let mut texts = Vec::new();
    // Each form stands in for a query drawn that translates.
    let forms = whole_forms(schema, later.1.schema());
    let mut stands_in = forms.len();
    let drawn = case.queries.iter().map(|q| (None, q.text()));
    for (i, (form, body)) in forms.into_iter().chain(drawn).enumerate() {
        let Ok(items) = parse_adhoc(&body, Options::default()).ok() else {
            continue;
        };
        let Some(adhoc) = adhoc_checked(&committed, &body, &items)? else {
            continue;
        };
        let [item] = adhoc.items() else {
            continue;
        };
        let ty = schema.show_ty(adhoc.terms().ty(*item));
        let indented = body.replace('\n', "\n  ");
        let item = format!("query q () -> {ty} =\n  {indented}\n");
        let translated = translates(&item);
        if let Some(form) = form {
            if translated && across.contains(&Operator::AddField) {
                formed(form);
            } else if !translated && across.iter().all(|op| CARRIES_WHOLE.contains(op)) {
                return Err(format!("`{body}` has no translation"));
            }
        }
        if !translated {
            continue;
        }
        if form.is_none() && stands_in > 0 {
            stands_in -= 1;
            continue;
        }
        let name = format!("law{i}-1.0");
        let text = format!("{}{item}", header(&name));
        texts.push((name, text, Some((i, body))));
    }
    for (j, write) in rewrites(schema, &case.load).into_iter().enumerate() {
        let item = format!("txn w () -> I64 =\n  transact\n    {write}\n");
        if !translates(&item) {
            continue;
        }
        if item.contains("let w") {
            LETS.fetch_add(1, Ordering::Relaxed);
            // Its delete leaves a dead row, after which each vacuum plans every bundle again.
            if profile::deep(1) == 1 {
                continue;
            }
        } else if item.contains("delete d in") && !across.contains(&Operator::AddField) {
            continue;
        }
        let name = format!("put{j}-1.0");
        let text = format!("{}{item}", header(&name));
        texts.push((name, text, None));
    }
    texts
        .into_iter()
        .map(|(name, text, query)| {
            let registration = Registration::bundle(&text)
                .map_err(|e| format!("`{text}` is no bundle file: {e:?}"))?;
            Ok(Pinned {
                name,
                text,
                registration,
                query,
            })
        })
        .collect()
}

/// Returns the normal form of the one query or transaction of bundle body `item`, which imports
/// module `app`, over `compiled`, with its read set.
pub(super) fn normal(
    compiled: &adtb_lang::check::Compiled<adtb_lang::schema::Schema>,
    item: &str,
) -> Option<(adtb_lang::norm::NormalQuery, adtb_lang::reads::ReadSet)> {
    use adtb_lang::parse::{Options, parse_bundle_body};
    use adtb_lang::signature::{self, Item};
    let text = format!("import app\n{item}");
    let (imports, items) = parse_bundle_body(&text, Options::default()).ok().ok()?;
    let vis = signature::visible(compiled.schema(), &imports).ok()?;
    let calls =
        signature::calls(compiled, &vis, &adtb_lang::check::InScope, &imports, &items).ok()?;
    let (normal, src) = match &calls.first()?.item {
        Item::Query(_, q) => (
            sound(item, adtb_lang::norm::query(compiled, q))?,
            q.source(),
        ),
        Item::Txn(_, t) => (sound(item, adtb_lang::norm::txn(compiled, t))?, t.source()),
        Item::Fn(..) => return None,
    };
    let reads = adtb_lang::reads::of(compiled, src)
        .unwrap_or_else(|_| panic!("the read set of `{item}` passes its limit"));
    Some((normal, reads))
}

/// Returns, for each constructor relation of module `app` in `schema`, blocks that leave its rows
/// as they are and return 0: an upsert of each row as a value stating its every field, the rows
/// given twice by a `union`, every row deleted and inserted again, and, when
/// `load` inserts a row of it, that row deleted and inserted again by a `let`, as [`reinserted`].
fn rewrites(schema: &adtb_lang::schema::Schema, load: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for r in &schema.relations {
        if schema.module(r.module).name != "app" {
            continue;
        }
        let t = schema.ty(r.elem_def);
        let record = matches!(
            t.kind,
            adtb_lang::schema::TypeDefKind::Sum { record: true, .. }
        );
        for c in t.ctors() {
            let names: Vec<&str> = t
                .header()
                .iter()
                .chain(&c.fields)
                .map(|f| f.name.as_str())
                .collect();
            let fields: Vec<String> = names.iter().map(|f| format!("{f}: x.{f}")).collect();
            let rel = if record {
                r.name.clone()
            } else {
                format!("{}.{}", r.name, c.name)
            };
            out.push(format!(
                "insert {rel} from ((from x in {rel} select {{ {0} }}) union (from x in {rel} select {{ {0} }})) unless conflict on key else update old set new
    return 0",
                fields.join(", ")
            ));
            out.push(format!(
                "delete d in {rel}
    insert {rel} from (from x in {rel} select {{ {} }})
    return 0",
                fields.join(", ")
            ));
            out.extend(load.iter().find_map(|w| reinserted(&rel, &names, w)));
        }
    }
    out
}

/// Returns the block that deletes the row `write` inserts into `rel` and inserts it again, each of
/// its fields `names` but the key given by a match, and returns how many of the row's fields the
/// row its `let` binds does not hold; `None` when `write` inserts into another relation.
fn reinserted(rel: &str, names: &[&str], write: &str) -> Option<String> {
    let row = write
        .strip_prefix(&format!("insert {rel} {{ id: "))?
        .strip_suffix(" }")?;
    let mut starts: Vec<(usize, usize, &str)> = (names.iter().filter(|f| **f != "id"))
        .map(|f| {
            let field = format!(", {f}: ");
            let at = (row.find(&field)).unwrap_or_else(|| panic!("`{write}` states no `{f}`"));
            (at, at + field.len(), *f)
        })
        .collect();
    starts.sort_unstable();
    let ends = starts.iter().map(|s| s.0).chain([row.len()]);
    let key = &row[..ends.clone().next().expect("a row ends")];
    let fields: Vec<(&str, &str)> = (starts.iter().zip(ends.clone().skip(1)))
        .map(|(&(_, from, f), to)| (f, &row[from..to]))
        .collect();
    let given: String = (fields.iter())
        .map(|(f, v)| {
            format!(", {f}: match max(1 for y in {rel}) | None -> {v} | Some s -> (if s.value > 0 then {v} else {v})")
        })
        .collect();
    let lost: String = (fields.iter())
        .map(|(f, _)| format!(" + count(1 for z in {rel} where z.id == {key} and z.{f} != w.{f})"))
        .collect();
    Some(format!(
        "delete d in {rel} where d.id == {key}
    let w = insert {rel} {{ id: {key}{given} }}
    return 0{lost}"
    ))
}

/// The schema of the nested search: rows of `orders` hold a record and a sum that each gain a
/// field, and one constructor of theirs gains one too.
const SHOP: &str = "module app
add module app
add type Price ordered = { sku: I64, cents: I64 }
add type Tier ordered = Free | Paid { price: Price } | Trial { days: I64 }
add type Order { id: Key orders, quoted: Price } = Placed { tier: Tier } | Kept { note: I64 }
add relation orders : Order key id generate sequence
add type Held = { id: Key helds, quoted: Price }
add relation helds : Held key id generate sequence
add relation told : RejectedRow key (load, line)
";

/// An operator whose fill would decide the order of two values of `Tier` before `days` does.
const DECIDES: &str = "module app
add field Tier.rank: I64 fill match
  | Free _ -> 0
  | Paid _ -> 0
  | Trial t -> (if t.days == 0 then 1 else 0)
";

/// Statements that change no value they read: a copy into another relation, an upsert of each row as
/// it is, and a load that rejects each row.
const COPIES: [&str; 3] = [
    "insert helds from (from o in orders select { quoted: o.quoted })",
    "insert orders from (from o in orders select o) unless conflict on key else update old set new",
    "insert orders from (from o in orders select (if o.quoted.sku < 9 then reject \"no\" else o)) rejects into told",
];

/// The operators the nested search crosses, together.
const WIDENS: &str = "module app
add field Price.currency: I64 fill match | Price p -> p.cents
add field Tier.base: I64 fill 3
add field Tier.Trial.ends: I64 fill match | Trial t -> t.days
add field Order.Placed.seen: I64 fill 1
rename field Price.sku to code
rename constructor Tier.Paid to Bought
add constructor Order.Gone
rename relation orders to sales
";

/// Queries that unite, list, compare, group, count and order values of `orders` that lose a field at
/// the pin, and the last one of the rows a load rejected.
const NESTED: [&str; 11] = [
    "from o in orders select o.quoted",
    "(from o in orders select o.quoted) union (from o in orders.Placed select o.quoted)",
    "count(p for p in (from o in orders select o.quoted))",
    "max(p.cents for p in (from o in orders select o.quoted) where p != Price { sku: 1, cents: 1 })",
    "count(p for p in ((from o in orders select o.quoted) union [Price { sku: 1, cents: 1 }]))",
    "from o in orders, q in orders where o.quoted == q.quoted select { a: key o, b: key q }",
    "from o in orders group o by o.quoted into g select { sku: g.key.sku, n: g.key.cents }",
    "from o in orders, p in [o.quoted, Price { sku: 1, cents: 1 }] select p",
    "max(o.tier for o in orders.Placed)",
    "from t in (top 5 by (o.tier, key o) (from o in orders.Placed select o)) select key t",
    "from r in told select r.source ++ r.raw",
];

/// Returns the writes of `rows` drawn from `rng`, over a domain small enough that values repeat:
/// at the pin, and at the later version with fields of their own.
fn drawn(rng: &mut Rng, rows: u64) -> [Vec<String>; 2] {
    let (mut pin, mut later) = (Vec::new(), Vec::new());
    for id in 1..=rows {
        let mut price = || {
            let (sku, cents, own) = (rng.below(2), rng.below(2), rng.below(3));
            (
                format!("Price {{ sku: {sku}, cents: {cents} }}"),
                format!("Price {{ code: {sku}, cents: {cents}, currency: {own} }}"),
            )
        };
        let (quoted, held) = (price(), price());
        let (days, own) = (rng.below(2), rng.below(3));
        let tier = match rng.below(4) {
            0 => ("Free".to_owned(), format!("Free {{ base: {own} }}")),
            1 => (
                format!("Paid {{ price: {} }}", held.0),
                format!("Bought {{ base: {own}, price: {} }}", held.1),
            ),
            _ => (
                format!("Trial {{ days: {days} }}"),
                format!("Trial {{ base: {own}, days: {days}, ends: {own} }}"),
            ),
        };
        let (at, now) = match rng.below(4) {
            0 => (
                format!("Kept {{ note: {days},"),
                format!("Kept {{ note: {days},"),
            ),
            _ => (
                format!("Placed {{ tier: {},", tier.0),
                format!("Placed {{ tier: {}, seen: {own},", tier.1),
            ),
        };
        pin.push(format!(
            "{at} id: orders.key({id}), quoted: {} }}",
            quoted.0
        ));
        later.push(format!(
            "{now} id: orders.key({id}), quoted: {} }}",
            quoted.1
        ));
    }
    [pin, later].map(|rows| vec![format!("insert orders from [{}]", rows.join(", "))])
}

/// Returns the reference at the version `log` leaves, holding what `writes` write there.
pub(super) fn at_the_pin(log: &[String], writes: &[String]) -> Fixture {
    let source = adtb_lang::signature::replay(log.iter().map(String::as_str));
    let compiled = source.expect("the log replays").check();
    let schema = compiled.expect("the version checks").commit();
    let mut fx = Fixture::of_schema(schema.expect("a replayed log settles"));
    for w in writes {
        fx.ok(w);
    }
    fx
}

/// Returns the rows the reference `fx` gives `text`, which must end with rows.
pub(super) fn stated(fx: &Fixture, text: &str) -> Got {
    let got = reference_eval(fx, text);
    assert!(matches!(got, Got::Rows(_)), "`{text}` gives {got:?}");
    got
}

/// Returns how call `i` of bundle `name` on `db` ends.
pub(super) fn called_got(db: &Database<SimRuntime>, name: &str, i: u32) -> Got {
    let bundle = db.registered(name).expect("it is served");
    match bundle.call(i, &[], &CallOptions::default()) {
        Ok(Called::Rows(rows)) => got_of(rows.value),
        Ok(Called::Committed(c)) => got_of(c.value),
        Err(e) => engine_failed(e),
    }
}

/// Returns the options of a database that serves bundle `web-1.0` of `items`, pinned to migration
/// `log` alone.
pub(super) fn pinned_to(log: &str, items: &str) -> OpenOptions {
    let source = adtb_lang::signature::replay([log]).expect("the log replays");
    let hash = migrations::hex(&adtb::version_hash(&source).expect("the log resolves"));
    let head = format!("bundle web-1.0 pins 1 ({hash}) edition \"2026-10\"\nimport app\n");
    let bundle = Registration::bundle(head + items).expect("a bundle file");
    OpenOptions {
        registrations: vec![bundle],
        ..creating()
    }
}

#[test]
fn values_that_differ_in_a_field_the_pin_lacks_are_one_value_to_it() {
    let log = [SHOP.to_owned(), WIDENS.to_owned()];
    let mut merged = 0;
    for seed in profile::sweep(0..1) {
        let [pin, later] = drawn(&mut Rng::new(seed), 16);
        let sales = |text: &str| text.replace("orders", "sales");
        let mut sim = Sim::new(seed, Config::default());
        let queries: String = (NESTED.iter().enumerate())
            .map(|(i, q)| {
                let ty = match i {
                    0 | 1 | 7 => "Set Price",
                    2 | 4 => "I64",
                    3 => "Option I64",
                    6 => "Set { sku: I64, n: I64 }",
                    8 => "Option Tier",
                    9 => "Set (Key orders.Placed)",
                    10 => "Set Text",
                    _ => "Set { a: Key orders, b: Key orders }",
                };
                format!("query q{i} () -> {ty} =\n  {q}\n")
            })
            .collect();
        let opts = pinned_to(
            SHOP,
            &format!(
                "{queries}txn copy () -> I64 = transact\n  {}\n  return 1\n",
                COPIES.join("\n  ")
            ),
        );
        let fx = at_the_pin(
            &log[..1],
            &[pin, COPIES.map(str::to_owned).to_vec()].concat(),
        );
        let want = NESTED.map(|q| stated(&fx, q));
        let count = |got: &Got| match got {
            Got::Rows(rows) => rows.len(),
            other => panic!("no rows: {other:?}"),
        };
        assert_eq!(16, count(&want[10]), "each row is rejected");
        let (got, raw) = process(&mut sim, |rt| {
            let db = Database::open_in(rt, "differential.adt", &Log::new(log.to_vec()), &opts)
                .unwrap_or_else(|e| panic!("seed {seed}: a whole form is refused: {e:?}"));
            write(&db, &[sales(&later[0])]);
            let nested = db.registered("web-1.0").expect("it is served");
            let held = |at: &str| ad_hoc(&db, &sales(at)).unwrap_or_else(|| panic!("`{at}` fails"));
            let before = (
                held("from o in orders select o"),
                held("from o in orders select o.quoted"),
            );
            let copied = nested.call(NESTED.len() as u32 + 1, &[], &CallOptions::default());
            assert!(matches!(copied, Ok(Called::Committed(_))), "{copied:?}");
            let after = (
                held("from o in orders select o"),
                held("from h in helds select h.quoted"),
            );
            assert_eq!(before, after, "a copy keeps what the pin does not see");
            let got = std::array::from_fn(|i| called_got(&db, "web-1.0", i as u32 + 1));
            let raw = ad_hoc(&db, &sales(NESTED[0])).map_or(0, |values| values.len());
            close(db);
            (got, raw)
        });
        merged += raw - count(&want[0]);
        assert_eq!(want, got, "seed {seed}, over {later:?}");
    }
    profile::assert_reached("a value that is another's at the pin alone", merged, 2);
}

const CURRENCY: &str = "module app\nadd field Price.currency: I64 fill 0\n";

#[test]
fn an_order_a_fill_would_decide_and_a_value_written_twice_are_refused() {
    let replayed = |log: &[&str]| {
        let source = adtb_lang::signature::replay(log.iter().copied()).expect("the log replays");
        let compiled = source.check().expect("the version checks");
        (source, compiled)
    };
    let (source, compiled) = replayed(&[SHOP]);
    let ordered = Some(
        "it orders values without `rank`, which stands before a field it knows and whose fill reads the value",
    );
    let twice = Some("it inserts and compares `Price` whole, and its field `currency` differs");
    let write = |rows: &str| {
        format!("txn q () -> I64 = transact\n  insert helds from ({rows})\n  return 1")
    };
    let orders = [
        ("Option Tier = max(o.tier for o in orders.Placed)", ordered),
        ("Option Tier = min(o.tier for o in orders.Placed)", ordered),
        (
            "Set Order.Placed = top 1 by (o.tier, key o) (from o in orders.Placed select o)",
            ordered,
        ),
        (
            "Set { t: Tier, k: Key orders } = from o in orders.Placed select { t: o.tier, k: key o } order by (o.tier, key o)",
            ordered,
        ),
        (
            "Bool = exists o in orders.Placed, q in orders.Placed where o.tier <= q.tier",
            ordered,
        ),
        (
            "Bool = exists o in orders.Placed, q in orders.Placed where o.tier == q.tier",
            None,
        ),
    ];
    let writes = [
        (
            "from p in ((from o in orders select o.quoted) union (from o in orders.Kept select o.quoted)) select { quoted: p }",
            twice,
        ),
        (
            "from o in orders, p in [o.quoted, o.quoted] select { quoted: p }",
            twice,
        ),
        (
            "from o in orders where o.quoted == Price { sku: 1, cents: 1 } select { quoted: o.quoted }",
            twice,
        ),
        (
            "from o in orders group o by o.quoted into g select { quoted: g.key }",
            twice,
        ),
        ("from o in orders select { quoted: o.quoted }", None),
        (
            "from s in [1, 2] select { quoted: Price { sku: s, cents: 1 } }",
            None,
        ),
    ];
    let cases = (orders
        .map(|(q, why)| (DECIDES, format!("query q () -> {q}"), why))
        .into_iter())
    .chain(writes.map(|(rows, why)| (CURRENCY, write(rows), why)));
    for (across, body, why) in cases {
        let later = replayed(&[SHOP, across]);
        let p = adtb_lang::translate::Pinned::new(
            compiled.schema(),
            &source,
            &later.1,
            &later.0,
            false,
        )
        .expect("the versions are of one log");
        let (q, reads) = normal(&compiled, &body).unwrap_or_else(|| panic!("`{body}` checks"));
        let refused = match p.query(&q, &reads) {
            Ok(_) => None,
            Err(Refused::Untranslatable(u)) => Some(u.reason),
            Err(e) => panic!("`{body}` fails to translate: {e:?}"),
        };
        assert_eq!(why.map(str::to_owned), refused, "{body}");
    }
}
