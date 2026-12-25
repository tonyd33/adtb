//! What `archive audit through n` removes, for every `n` of generated ledgers and exports,
//! against the rules stated over the rows of each entry.

use std::collections::BTreeSet;

use adtb_testkit::Rng;
use adtb_testkit::profile::{assert_reached, sweep_until};

use crate::catalog::{At, Descriptor, LedgerRead, Seal, SealedEntry};

use super::super::super::ledger::Digest;
use super::{Cut, Exported, cut};

/// The `seq` of the `Export` row a generated export is recorded by.
const EXPORT_ROW: i64 = 1000;

/// A ledger of one to twelve commits whose rows draw their numbers interleaved, as concurrent
/// writers draw them, the first of them sealed in blocks of one to four entries.
fn ledger(rng: &mut Rng) -> LedgerRead {
    let entries = 1 + rng.below(12) as usize;
    let mut draws: Vec<usize> = (0..entries)
        .flat_map(|e| std::iter::repeat_n(e, 1 + rng.below(3) as usize))
        .collect();
    for i in (1..draws.len()).rev() {
        draws.swap(i, rng.below(i as u64 + 1) as usize);
    }
    let mut seqs = vec![Vec::new(); entries];
    for (s, &e) in draws.iter().enumerate() {
        seqs[e].push(s as i64 + 1);
    }
    let descriptors: Vec<Descriptor> = (seqs.into_iter().enumerate())
        .map(|(e, seqs)| Descriptor {
            position: At {
                epoch: 1,
                lsn: 100 * (e as u64 + 1),
            },
            seqs,
        })
        .collect();
    let sealed = rng.below(entries as u64 + 1) as usize;
    let mut seals = Vec::new();
    let mut from = 0;
    while from < sealed {
        let to = (from + 1 + rng.below(4) as usize).min(sealed);
        let block = &descriptors[from..to];
        let number = seals.len() as u64;
        seals.push(Seal {
            number,
            first: block[0].position,
            last: block[block.len() - 1].position,
            version: 4,
            entries: vec![
                SealedEntry {
                    hash: [number as u8; 32],
                    rows: [number as u8 + 50; 32],
                };
                block.len()
            ],
            root: [0; 32],
            hash: [number as u8 + 100; 32],
        });
        from = to;
    }
    LedgerRead { descriptors, seals }
}

/// Returns the export of a block of `l` drawn by `rng`, or none.
fn export(rng: &mut Rng, l: &LedgerRead) -> Exported {
    let drawn = rng.below(l.seals.len() as u64 + 1) as usize;
    let s = l.seals.get(drawn)?;
    let digest = Digest {
        number: s.number,
        last: s.last,
        hash: s.hash,
    };
    Some((EXPORT_ROW, digest))
}

/// Returns what the rules say `archive audit through n` of `l`, every row present, removes, the
/// last export having exported block `exported`.
fn stated(n: i64, l: &LedgerRead, exported: Option<u64>) -> Result<Cut, String> {
    let all: BTreeSet<i64> = l.descriptors.iter().flat_map(|d| d.seqs.clone()).collect();
    let rows: BTreeSet<i64> = all.iter().copied().filter(|&s| s <= n).collect();
    if rows.is_empty() {
        return Err(format!("no row of catalog::audit through {n} is left"));
    }
    let split = |m: i64| {
        (l.descriptors.iter())
            .any(|d| d.seqs.iter().any(|&s| s <= m) && d.seqs.iter().any(|&s| s > m))
    };
    if split(n) {
        let below = (0..n)
            .rev()
            .find(|&m| !split(m))
            .expect("no entry splits at 0");
        return Err(format!(
            "`archive audit through {n}` splits the rows of one commit; the greatest number \
             below {n} that splits none is {below}"
        ));
    }
    let sealed =
        |d: &Descriptor| (l.seals.iter()).find(|s| s.first <= d.position && d.position <= s.last);
    let mut entries: Vec<Descriptor> = Vec::new();
    for &seq in &rows {
        let d = (l.descriptors.iter())
            .find(|d| d.seqs.contains(&seq))
            .expect("every row lies in an entry");
        let Some(block) = sealed(d) else {
            return Err(format!(
                "row {seq} of catalog::audit lies in the entry of the commit at {}/{}, which no \
                 sealed block holds yet",
                d.position.epoch, d.position.lsn
            ));
        };
        let b = block.number;
        match exported {
            None => {
                return Err(format!(
                    "row {seq} of catalog::audit lies in block {b}, and no digest of the ledger \
                     has been exported"
                ));
            }
            Some(e) if b > e => {
                return Err(format!(
                    "row {seq} of catalog::audit lies in block {b}, past block {e}, whose digest \
                     the last export, row {EXPORT_ROW} of catalog::audit, holds"
                ));
            }
            Some(_) => {}
        }
        if !entries.contains(d) {
            entries.push(d.clone());
        }
    }
    entries.sort_by_key(|d| d.position);
    let (mut closed, mut counted, mut head) = (Vec::new(), Vec::new(), None);
    for s in &l.seals {
        let held: Vec<&Descriptor> = (l.descriptors.iter())
            .filter(|d| s.first <= d.position && d.position <= s.last)
            .collect();
        if !held.iter().all(|d| d.seqs.iter().all(|&q| q <= n)) {
            break;
        }
        closed.push(s.clone());
        counted.extend(held.into_iter().cloned());
        head = Some(Digest {
            number: s.number,
            last: s.last,
            hash: s.hash,
        });
    }
    Ok(Cut {
        rows,
        entries,
        closed,
        counted,
        head,
    })
}

#[test]
fn an_archive_through_every_number_removes_what_the_rules_state() {
    let (mut splits, mut unsealed, mut closing, mut partial) = (0, 0, 0, 0);
    let (mut unexported, mut past) = (0, 0);
    sweep_until(0..200, &mut |seed| {
        let mut rng = Rng::new(seed);
        let l = ledger(&mut rng);
        let exported = export(&mut rng, &l);
        let present: BTreeSet<i64> = l.descriptors.iter().flat_map(|d| d.seqs.clone()).collect();
        let top = present.last().copied().unwrap_or(0);
        for n in 0..=top + 1 {
            let want = stated(n, &l, exported.map(|(_, d)| d.number));
            match &want {
                Err(e) if e.contains("splits") => splits += 1,
                Err(e) if e.contains("no sealed block") => unsealed += 1,
                Err(e) if e.contains("no digest") => unexported += 1,
                Err(e) if e.contains("past block") => past += 1,
                Ok(c) => {
                    closing += usize::from(!c.closed.is_empty());
                    partial += usize::from(c.entries.iter().any(|d| !c.counted.contains(d)));
                }
                Err(_) => {}
            }
            assert_eq!(
                want,
                cut(n, &l, &present, None, None, exported),
                "seed {seed}, n {n}"
            );
        }
        [splits, unsealed, closing, partial, unexported, past].contains(&0)
    });
    assert_reached("a row in a block with no export", unexported, 1);
    assert_reached("a row in a block past the export", past, 1);
    assert_reached("an entry split", splits, 1);
    assert_reached("a row in an open entry", unsealed, 1);
    assert_reached("a block closed", closing, 1);
    assert_reached("a block left partly archived", partial, 1);
}
