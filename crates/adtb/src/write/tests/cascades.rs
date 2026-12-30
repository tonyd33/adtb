//! What a statement whose deletes cascade reads.

use adtb_store::faults::{self, Step, armed};
use adtb_testkit::process;

use crate::Log;
use crate::test_world::{api, open};
use crate::testing::Knobs;

/// Two relations whose rows form one chain, row `i` of either naming row `i - 1`, by a field
/// deleting its row, each second one in the other relation; and a row clearing its reference
/// for each link.
const CHAIN: &str = "module w
add module w
add type T = { id: I64, up: Option (Key ts) on delete cascade, over: Option (Key us) on delete cascade }
add type U = { id: I64, up: Key ts on delete cascade }
add type N = { id: I64, on: Option (Key ts) on delete clear }
add relation ts : T key id
add relation us : U key id
add relation ns : N key id
";

/// Returns how many pages deleting the head of a chain of `n` rows of `ts`, and as many of `us`
/// when it goes `through` them, reads, once the rows are as the actions leave them.
fn reads(n: u64, through: bool) -> usize {
    process::once(1, |rt| {
        let options = crate::OpenOptions {
            testing: Knobs::without_own_work(),
            ..open::options(1)
        };
        let db = open::opened(&rt, open::FILE, &Log::new([CHAIN]), &options);
        for i in 0..n {
            let last = i.saturating_sub(1);
            let (up, over) = match (i, through) {
                (0, _) => ("None".to_owned(), "None".to_owned()),
                (_, false) => (
                    format!("Some {{ value: ts.key({last}) }}"),
                    "None".to_owned(),
                ),
                (_, true) => (
                    "None".to_owned(),
                    format!("Some {{ value: us.key({last}) }}"),
                ),
            };
            api::results(
                &db,
                &format!("insert ts {{ id: {i}, up: {up}, over: {over} }}"),
            );
            if through {
                api::results(&db, &format!("insert us {{ id: {i}, up: ts.key({i}) }}"));
            }
            api::results(
                &db,
                &format!("insert ns {{ id: {i}, on: Some {{ value: ts.key({i}) }} }}"),
            );
        }
        armed::reached();
        faults::struck(Step::EndChange);
        api::results(&db, "delete t in ts where t.id == 0");
        let read = armed::reads_after(Step::EndChange).len();
        let left = "{ ts: count(t for t in ts), us: count(u for u in us), cleared: count(x for x in ns where x.on == None) }";
        assert_eq!(
            vec![format!("{{ ts: 0, us: 0, cleared: {n} }}")],
            api::query(&db, left)
        );
        read
    })
}

#[test]
fn a_cascade_down_a_chain_twice_as_long_reads_twice_the_pages() {
    for through in [false, true] {
        let [short, long] = [20, 40].map(|n| reads(n, through));
        assert!(
            short >= 20,
            "a chain of 20 reads its rows: {short} pages, through both relations: {through}"
        );
        assert!(
            long * 4 <= short * 9,
            "a chain of 20 reads {short} pages and one of 40 {long}, through both relations: \
             {through}"
        );
    }
}
