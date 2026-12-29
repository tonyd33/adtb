//! `ledger verify` over a commit forged into the ledger at every kind of position, in every form an
//! editor of the file can give it: each before the digest's position is a finding.

use std::collections::{BTreeMap, BTreeSet};

use adtb_sim::{Config, Sim};
use adtb_testkit::Rng;
use adtb_testkit::process::finished;
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::scratch::Scratch;

use crate::api::Gathered;
use crate::catalog::{At, AuditRow, COMMIT_POSITION, Codec, Descriptor, Seal, SealedEntry};
use crate::exec::Val;

use super::ledger::stated_hash;
use super::ledger_verify::{
    Ledgered, archived_head, at, ledgered, renumbered, stated_entry, stated_root, stated_rows,
};

/// Where a forged commit is placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    /// Between two entries of the block the archive took.
    Archived,
    /// After the archived block and before the first the file holds.
    BeforeFirst,
    BetweenBlocks,
    WithinBlock,
    /// At the position of a commit there is.
    Equal,
    /// After the digest's position.
    After,
}

const PLACES: [Place; 6] = [
    Place::Archived,
    Place::BeforeFirst,
    Place::BetweenBlocks,
    Place::WithinBlock,
    Place::Equal,
    Place::After,
];

/// What a forged commit is given besides its row and its descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Form {
    /// Nothing, which leaves its entry open.
    Open,
    /// A block of its own chained to the last, which holds its position alone.
    OwnBlock,
    /// A block chained to the last that runs from its position to the digest's and counts every
    /// entry between.
    Spanning,
    /// A block chained to the last whose first position is the digest's next and whose last is its
    /// own.
    Backward,
    /// An entry in the block at its position, every hash restated from there on.
    Joined,
}

const FORMS: [Form; 5] = [
    Form::Open,
    Form::OwnBlock,
    Form::Spanning,
    Form::Backward,
    Form::Joined,
];

fn next(p: At) -> At {
    At {
        epoch: p.epoch,
        lsn: p.lsn + 1,
    }
}

/// A ledger to forge a commit into, its descriptors in position order and its seals in number
/// order.
struct Forged<'l> {
    l: &'l Ledgered,
    file: Gathered,
    /// The hash of the last block the archive took.
    anchor: [u8; 32],
}

impl Forged<'_> {
    fn of(l: &Ledgered) -> Forged<'_> {
        let mut file = l.file.clone();
        file.ledger.descriptors.sort_by_key(|d| d.position);
        file.ledger.seals.sort_by_key(|s| s.number);
        Forged {
            l,
            file,
            anchor: archived_head(&l.archive),
        }
    }

    fn last(&self) -> &Seal {
        self.file.ledger.seals.last().expect("a block is sealed")
    }

    /// Returns a position of the kind `place`, drawn by `rng`.
    fn position(&self, place: Place, rng: &mut Rng) -> At {
        let (seals, held) = (&self.file.ledger.seals, &self.file.ledger.descriptors);
        let p = match place {
            Place::Archived => {
                let line = (self.l.archive.lines()).find_map(|l| l.strip_prefix("descriptor "));
                let words: Vec<&str> = line.expect("a descriptor").split(' ').collect();
                next(At {
                    epoch: words[0].parse().expect("an epoch"),
                    lsn: words[1].parse().expect("an LSN"),
                })
            }
            Place::BeforeFirst => At {
                lsn: seals[0].first.lsn - 1,
                ..seals[0].first
            },
            Place::BetweenBlocks => next(rng.pick(&seals[..seals.len() - 1]).last),
            Place::WithinBlock => {
                let within: Vec<At> = (seals.iter())
                    .flat_map(|s| {
                        let inner =
                            move |d: &&Descriptor| s.first <= d.position && d.position < s.last;
                        held.iter().filter(inner).map(|d| next(d.position))
                    })
                    .collect();
                *rng.pick(&within)
            }
            Place::Equal => {
                let sealed = held.iter().filter(|d| d.position <= self.last().last);
                rng.pick(&sealed.collect::<Vec<_>>()).position
            }
            Place::After => next(self.last().last),
        };
        assert_eq!(
            place == Place::Equal,
            held.iter().any(|d| d.position == p),
            "{place:?}: a commit lies at {}",
            at(p)
        );
        p
    }

    /// Returns a `Commit` row numbered as no row there is, stating position `p`, and its number.
    fn row(&self, p: At, rng: &mut Rng) -> (Val, i64) {
        let schema = self.l.db.tested_catalog().schema();
        let (ctor, field) = Codec::<AuditRow>::new(schema).place(COMMIT_POSITION);
        let commits: Vec<&Val> = (self.file.rows.iter())
            .filter(|r| matches!(r, Val::Ctor(c, _) if *c == ctor))
            .collect();
        let named: BTreeSet<i64> = (self.file.ledger.descriptors.iter())
            .flat_map(|d| d.seqs.clone())
            .collect();
        let top = *named.last().expect("a row");
        let free = (1..top).rev().find(|q| !named.contains(q));
        let seq = free.expect("a number no row has");
        let commit = *rng.pick(&commits);
        let Val::Ctor(c, fields) = renumbered(commit, seq) else {
            unreachable!("an audit row is a constructor")
        };
        let mut fields = fields.to_vec();
        let stated = [p.epoch, p.lsn, 0].map(|n| Val::Int(i64::try_from(n).expect("a position")));
        fields[field] = Val::Ctor(0, stated.to_vec().into());
        (Val::Ctor(c, fields.into()), seq)
    }

    /// Returns what the seals keep of the entry of `d`, which one of them holds.
    fn kept(&self, d: &Descriptor) -> SealedEntry {
        let s = (self.file.ledger.seals.iter())
            .find(|s| s.first <= d.position && d.position <= s.last)
            .expect("a block holds the entry");
        let before = (self.file.ledger.descriptors.iter())
            .filter(|x| s.first <= x.position && x.position < d.position)
            .count();
        s.entries[before]
    }

    /// Returns the seal numbered past the last of `entries` from `first` to `last`, as
    /// security.md states it.
    fn sealed(&self, first: At, last: At, entries: Vec<SealedEntry>) -> Seal {
        let before = self.last();
        let mut seal = Seal {
            number: before.number + 1,
            first,
            last,
            version: before.version,
            entries,
            root: [0; 32],
            hash: [0; 32],
        };
        seal.root = stated_root(&seal.hashes());
        seal.hash = stated_hash(before.hash, &seal);
        seal
    }

    /// Returns the file with a commit forged at `p` whose row states `stated`, in form `form`.
    fn with(&self, form: Form, p: At, stated: At, rng: &mut Rng) -> Gathered {
        let (row, seq) = self.row(stated, rng);
        let d = Descriptor {
            position: p,
            seqs: vec![seq],
        };
        let mut file = self.file.clone();
        file.rows.push(row);
        file.ledger.descriptors.push(d.clone());
        let rows = stated_rows(&self.l.db, &file, &d);
        let entry = SealedEntry {
            hash: stated_entry(&d, &rows),
            rows,
        };
        let last = self.last().last;
        match form {
            Form::Open => {}
            Form::OwnBlock => (file.ledger.seals).push(self.sealed(p, p, vec![entry])),
            Form::Backward => {
                (file.ledger.seals).push(self.sealed(next(next(last)), p, vec![entry]));
            }
            Form::Spanning => {
                let after = (self.file.ledger.descriptors.iter())
                    .filter(|x| p < x.position && x.position <= last)
                    .filter(|x| x.position >= self.file.ledger.seals[0].first);
                let entries = std::iter::once(entry).chain(after.map(|x| self.kept(x)));
                (file.ledger.seals).push(self.sealed(p, last.max(p), entries.collect()));
            }
            Form::Joined => {
                let seals = &mut file.ledger.seals;
                let k = seals.iter().rposition(|s| s.first <= p).unwrap_or(0);
                let before = (self.file.ledger.descriptors.iter())
                    .filter(|x| seals[k].first <= x.position && x.position < p)
                    .count();
                seals[k].entries.insert(before, entry);
                seals[k].first = seals[k].first.min(p);
                seals[k].last = seals[k].last.max(p);
                seals[k].root = stated_root(&seals[k].hashes());
                for n in k..seals.len() {
                    let previous = n.checked_sub(1).map_or(self.anchor, |b| seals[b].hash);
                    seals[n].hash = stated_hash(previous, &seals[n]);
                }
            }
        }
        file
    }
}

/// Contract: a commit forged at a position at or before the digest's is a finding, whatever block
/// is forged to hold it, with the archives and without. One forged after it is none, and is
/// counted among the rows not vouched for, unless its `Commit` row states another position or it
/// changes a block the digest covers.
#[test]
fn a_commit_forged_before_the_digest_is_found_wherever_it_is_put() {
    let mut reached: BTreeMap<(Place, Form), usize> = BTreeMap::new();
    let mut missed = Vec::new();
    for seed in sweep(95..97) {
        let dir = Scratch::new("ledger-inserts", &format!("seed-{seed}"));
        let mut sim = Sim::new(seed, Config::default());
        let (dir, reached, missed) = (&dir, &mut reached, &mut missed);
        finished(&mut sim, move |rt| {
            let l = ledgered(&rt, dir, seed);
            let f = Forged::of(&l);
            let mut rng = Rng::new(seed);
            let whole = [l.archive.as_str()];
            for archives in [&[][..], &whole[..]] {
                let clean = l.db.ledger_verified(&l.file, archives, &l.digest);
                assert_eq!(
                    Vec::<String>::new(),
                    clean.findings,
                    "seed {seed}, unedited"
                );
                for place in PLACES {
                    for form in FORMS {
                        let what = format!("seed {seed}, {place:?}, {form:?}, {}", archives.len());
                        let p = f.position(place, &mut rng);
                        let got = l.db.ledger_verified(
                            &f.with(form, p, p, &mut rng),
                            archives,
                            &l.digest,
                        );
                        let after = place == Place::After;
                        if after && !matches!(form, Form::Joined | Form::Backward) {
                            assert_eq!(Vec::<String>::new(), got.findings, "{what}");
                            assert_eq!(clean.unvouched + 1, got.unvouched, "{what}: rows");
                        } else if got.findings.is_empty() {
                            missed.push(format!("{what}: {}", at(p)));
                        }
                        *reached.entry((place, form)).or_default() += 1;
                    }
                }
                let after = f.position(Place::After, &mut rng);
                let old = f.position(Place::Equal, &mut rng);
                for form in [Form::Open, Form::OwnBlock] {
                    let file = f.with(form, after, old, &mut rng);
                    if (l.db.ledger_verified(&file, archives, &l.digest).findings).is_empty() {
                        missed.push(format!("seed {seed}, {form:?}: a row stating {}", at(old)));
                    }
                }
            }
            l.db.close().expect("the database closes");
        });
    }
    assert_eq!(Vec::<String>::new(), missed, "forged commits not found");
    for place in PLACES {
        for form in FORMS {
            let n = reached.get(&(place, form)).copied().unwrap_or(0);
            assert_reached(&format!("{place:?}, {form:?}"), n, 2);
        }
    }
}
