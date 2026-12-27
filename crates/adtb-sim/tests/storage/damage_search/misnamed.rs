//! A heap page holding an out-of-line pointer, or a directory entry, that names a page holding
//! nothing of its role is the page refused, never the page it names: every call meeting it answers
//! `Quarantined`, refuses only the page holding the name, marks only its heap, and other relations
//! read exactly.

use adtb_store::storage::FIRST_EDITABLE;
use std::collections::BTreeSet;

use adtb::Database;
use adtb::testing::{Pid, Plant};
use adtb_sim::SimRuntime;
use adtb_testkit::profile::assert_reached;

use crate::directory_damage::{
    Files, HOLDER, OTHERS, PAGE, fixture, insert, point, quarantined, run_on, text,
};

/// Make the out-of-line pointer of the users row holding a large value name slot 1 of the first
/// allocation bitmap page. Returns the page holding the pointer.
fn misname_pointer(db: &Database<SimRuntime>) -> Pid {
    let t = db.testing();
    let users = t.heap("app::users", "User").unwrap();
    let len = u64::try_from(3 * PAGE).unwrap().to_le_bytes();
    let mut found = Vec::new();
    for pid in t.pages(users).unwrap() {
        let page = t.probe().page(pid).unwrap();
        let at = (FIRST_EDITABLE..page.len() - 16).filter(|&at| page[at..at + 8] == len);
        found.extend(at.map(|at| (pid, at + 8)));
    }
    assert_eq!(
        1,
        found.len(),
        "one pointer holds the large value: {found:?}"
    );
    let (page, at) = found[0];
    let bitmap = (Pid::FIRST_DATA.get() << 16 | 1).to_le_bytes();
    t.plant(Plant::Write {
        page,
        at,
        bytes: bitmap.to_vec(),
    })
    .unwrap();
    page
}

/// Make the users heap's directory name its first page again where it names its second. Returns
/// the directory page.
fn name_twice(db: &Database<SimRuntime>) -> Pid {
    let t = db.testing();
    let users = t.heap("app::users", "User").unwrap();
    let root = t.root(users).unwrap();
    let pages = t.pages(users).unwrap();
    assert!(pages.len() >= 2, "the users heap has two pages: {pages:?}");
    point(db, root, pages[1], pages[0]);
    root
}

/// Returns `fixture` with users grown past one heap page.
fn grown() -> Files {
    run_on(&fixture(), |db| {
        for id in 10..40 {
            let name = "g".repeat(400);
            text(db, &insert(id, &name)).unwrap();
        }
    })
}

/// Run `call` after `misname` on an open of `files`, and fail unless it answers `Quarantined`
/// naming users, refuses only the page `misname` returns, marks only users' heap, and leaves the
/// others readable.
fn refuses_namer(files: &Files, what: &str, misname: fn(&Database<SimRuntime>) -> Pid, call: &str) {
    let (what, call) = (what.to_owned(), call.to_owned());
    run_on(files, move |db| {
        let t = db.testing();
        let users = t.heap("app::users", "User").unwrap();
        let namer = misname(db);
        assert_eq!(HOLDER, quarantined(text(db, &call), &what));
        let met: BTreeSet<Pid> = t.probe().refusals().into_keys().collect();
        assert_eq!(BTreeSet::from([namer]), met, "{what}");
        let only = BTreeSet::from([t.own_mark(users).unwrap()]);
        assert_eq!(only, t.probe().marks(), "{what}");
        assert_eq!(vec![r#""o""#], text(db, OTHERS).unwrap(), "{what}");
    });
}

#[test]
fn a_pointer_or_entry_naming_a_page_of_no_role_refuses_only_the_page_holding_it() {
    let (mut pointers, mut entries) = (0, 0);
    let base = fixture();
    let reads = [
        "from u in users select u.name",
        "from u in users where u.id == users.key(2) select u.name",
        r#"update u in users where u.id == users.key(2) set User { u with name: "s" }"#,
    ];
    for call in reads {
        let what = format!("a large pointer naming the allocation bitmap, {call}");
        refuses_namer(&base, &what, misname_pointer, call);
        pointers += 1;
    }
    let grown = grown();
    for call in ["from u in users select u.id", "vacuum users"] {
        let what = format!("a directory naming a page twice, {call}");
        refuses_namer(&grown, &what, name_twice, call);
        entries += 1;
    }
    assert_reached("large pointer misnamed", pointers, 1);
    assert_reached("directory page named twice", entries, 1);
}
