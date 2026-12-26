//! The in-process API over the simulator: open, ad hoc text, interactive transactions and the
//! retrying closure.

use crate::test_world::open;
use adtb_testkit::process::run;

use crate::Log;
use crate::api::settings::deployed_state;
use crate::catalog::{Catalog, Reading};
use adtb_sim::{Config, Sim, SimRuntime};

use crate::test_world::open::options;

const SHOP: &str = r"module shop
add module shop
add type Note = { id: Key notes, body: Text }
add relation notes : Note key id generate sequence
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
add type Payment { id: Key payments, customer: Key customers }
  = Card { last4: Text }
  | Invoice { due: Text }
add relation payments : Payment
  key id generate sequence
  index (customer)
add constraint paid =
  from c in customers
  where not exists p in payments where p.customer == key c
  select c
";

fn log() -> Log {
    Log::new([SHOP])
}

/// Returns what `verify` finds in the closed file `app.adt`, and whether its counters page is
/// named.
fn verified(rt: SimRuntime) -> (crate::verify::Report, bool) {
    let options = adtb_store::storage::Options {
        page_size: 8192,
        threads: 4,
        ..adtb_store::storage::Options::new("app.adt")
    };
    let (pager, _) = adtb_store::storage::Pager::open(rt.clone(), &options).expect("the pager");
    let (catalog, txns, _) = Catalog::open(rt, &pager).expect("the catalog");
    let report = adtb_heap::verify::verify(&pager, &catalog.structures().inventory(Some(&txns)));
    (report, catalog.sequences().is_some())
}

/// Contract: an open that created the catalog takes the bundles and settings it reads no row for
/// to be those the file holds.
#[test]
fn a_created_file_holds_the_bundles_and_settings_its_open_takes_unread() {
    let mut sim = Sim::new(12, Config::default());
    let (taken, held) = run(&mut sim, |rt| {
        let options = adtb_store::storage::Options::new(open::FILE);
        let pager = adtb_store::storage::Pager::create(rt.clone(), &options).expect("the pager");
        let (catalog, txns, mut created) = Catalog::open(rt, &pager).expect("the catalog");
        assert!(created.created(), "the open creates the catalog");
        let state = |reading: &mut Reading| {
            deployed_state(&catalog, reading, &pager, &txns).expect("the state")
        };
        (state(&mut created), state(&mut Reading::default()))
    });
    assert_eq!(held, taken);
}

#[test]
fn a_crash_as_the_first_open_names_its_counters_page_leaks_no_page() {
    let seed = 11;
    let mut sim = Sim::new(seed, Config::default());
    sim.record();
    run(&mut sim, |rt| {
        std::mem::forget(open::opened(&rt, open::FILE, &log(), &options(4)));
    });
    let recording = sim.recording();
    let flushes = recording.flushes();
    let from = flushes[flushes.len().saturating_sub(3)];
    for at in from..=recording.len() {
        let files = recording.images(at, 1, seed + at as u64).swap_remove(0);
        let mut sim = Sim::with_files(seed + at as u64, Config::default(), files);
        run(&mut sim, |rt| {
            open::opened(&rt, open::FILE, &log(), &options(4))
                .close()
                .expect("close");
        });
        let (report, named) = run(&mut sim, verified);
        assert!(named, "crash at {at}: the counters page is named");
        assert!(
            report.is_clean() && report.complete,
            "crash at {at}: {report:#?}"
        );
    }
}
