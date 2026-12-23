//! A stamped commit racing a heap writer that holds its heap page's latch while it latches a
//! commit log page.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use adtb_sim::{Config, Sim};
use adtb_testkit::process::finished;

use crate::key::Tid;
use crate::runtime::Threads;
use crate::storage::{PageKind, Pager, Stamp};
use crate::test_world as harness;

/// The offset on its page of the field a stamp fills.
const FIELD: usize = 256;

fn body(_: &[u8], _: u32, _: u16, _: u64) -> Option<usize> {
    Some(FIELD)
}

/// The yields the writer gives the committer once it is committing, before it latches the commit
/// log page.
const YIELDS: usize = 64;

#[test]
fn a_stamped_commit_waits_for_its_heap_page_before_it_latches_a_commit_log_page() {
    let mut sim = Sim::new(1, Config::default());
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &harness::options(16)).expect("create");
        let heap = pager
            .allocate(1, PageKind::HeapSlotted, 7)
            .expect("a heap page");
        let clog = pager
            .allocate(1, PageKind::CommitLog, 0)
            .expect("a commit log page");
        let (held, committing) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let writer = {
            let (pager, rt, held, committing) =
                (pager.clone(), rt.clone(), held.clone(), committing.clone());
            rt.clone().spawn("heap writer", move || {
                pager
                    .with_latched(&[heap], |pager, _| {
                        held.store(true, Ordering::SeqCst);
                        while !committing.load(Ordering::SeqCst) {
                            rt.yield_now();
                        }
                        for _ in 0..YIELDS {
                            rt.yield_now();
                        }
                        pager
                            .with_latched(&[clog], |_, _| ())
                            .expect("the commit log page");
                    })
                    .expect("the heap page");
            })
        };
        let committer = {
            let rt = rt.clone();
            rt.clone().spawn("committer", move || {
                while !held.load(Ordering::SeqCst) {
                    rt.yield_now();
                }
                committing.store(true, Ordering::SeqCst);
                let tid = Tid::new(heap.get(), 0).expect("a page id fits a TID");
                let stamp = Stamp::new(tid, 0, body);
                (pager.commit_at(1, (0, None), (&[clog], &[stamp]), |_| {})).expect("the commit");
            })
        };
        rt.join(writer);
        rt.join(committer);
    });
}
