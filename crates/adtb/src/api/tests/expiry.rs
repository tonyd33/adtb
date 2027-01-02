use adtb_sim::{Config, Sim};

use super::super::entered::Enters;
use super::*;
use crate::runtime::Clock;
use crate::test_world::quarantine::app_db;

/// Contract: a call that takes a transaction past its idle limit, before the reaper looks at it,
/// finds it open while a request of it waits to be let in, and ended as idle once none does.
#[test]
fn a_call_finds_a_transaction_idle_only_while_no_request_of_it_waits() {
    Sim::new(7, Config::default()).run(|rt| {
        let db = app_db(rt.clone());
        let e = db.engine.call().expect("it is open");
        let (id, limit) = (e.txn_id(), Duration::from_secs(3600));
        let expiry = Expiry {
            idle: Some((rt.now(), limit)),
            ..Expiry::default()
        };
        let tx = e.begin(id).expect("it begins");
        let slot = Slot::new(rt.clone(), id, tx, expiry, &e.reaper);
        let coming = [Coming::new(&slot), Coming::new(&slot)];
        for one in coming {
            match slot.take(rt.now() + 2 * limit) {
                Took::Open(tx) => slot.put(tx),
                _ => panic!("a request of it waits"),
            }
            drop(one);
        }
        let Took::Expired(tx, cause) = slot.take(rt.now() + limit) else {
            panic!("no request of it waits");
        };
        let idle = RejectReason::TransactionExpired { limit, idle: true };
        assert_eq!(Error::rejected(idle), cause);
        e.abandon(id, *tx, || cause).expect("it aborts");
        drop((slot, e));
        db.close().expect("it closes");
    });
}
