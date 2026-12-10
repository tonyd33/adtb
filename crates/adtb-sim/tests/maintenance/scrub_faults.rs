//! Search the scrub's reads of a page it cannot read and crashes during its pass.

use super::*;

/// Fail unless nothing is marked and every read of `objects` is exact.
fn all_exact<R: Runtime>(db: &Database<R>, objects: &[RotObject]) -> Result<(), String> {
    if !marks(db).is_empty() {
        return Err(format!("marks {:?}", marks(db)));
    }
    for o in objects {
        let read = rot_read(db, &o.reads[0].text)?;
        if read != Ok(o.reads[0].want.clone()) {
            return Err(format!("{} reads {read:.300?}", o.name));
        }
    }
    Ok(())
}

/// Fail unless nothing is marked and the only finding, if `unread`, names page `at` unreadable.
fn unread_filed<R: Runtime>(db: &Database<R>, at: usize, unread: bool) -> Result<(), String> {
    let rows = rot_read(db, FINDINGS)?.map_err(|what| format!("findings refused {what}"))?;
    let named = format!("where: \"page {at} is unreadable\"");
    if !marks(db).is_empty()
        || rows.len() != usize::from(unread)
        || !rows.iter().all(|r| r.contains(&named))
    {
        return Err(format!("marks {:?}, findings {rows:?}", marks(db)));
    }
    Ok(())
}

#[test]
fn a_page_the_scrub_cannot_read_is_filed_unreadable_and_marks_nothing() {
    hook_rot_panics();
    let (pristine, _, objects) = scrub_fixture();
    let mut defects = Vec::new();
    #[rustfmt::skip]
    let plans: [(&[bool], bool); 4] = [(&[true], false), (&[true, true], false), (&[true, true, true], false), (&[false, true, true], true)];
    for o in sampled(&objects, 0) {
        let at = pages_of(&pristine[FILE], &o)[0];
        for (plan, rotten) in plans {
            let image = if rotten {
                rotted_image(&pristine, at, Rot::Flip)
            } else {
                pristine.clone()
            };
            let (all, label) = (objects.clone(), format!("page {at} {plan:?}"));
            let unread = plan.len() == 3;
            let answer = rot_bounded(ROT_CASE_LIMIT, move || {
                scrubbed(image, at, plan, |db, _| {
                    unread_filed(db, at, unread)?;
                    if rotten { Ok(()) } else { all_exact(db, &all) }
                })
            });
            let check: Vec<bool> = answer.as_ref().map_or(Vec::new(), |p| {
                p.as_ref()
                    .map_or(Vec::new(), |p| p.touched.iter().map(|t| t.1).collect())
            });
            match answer {
                Ok(Some(pass))
                    if pass.left == 0
                        && check.starts_with(plan)
                        && one_check(&pass.touched, plan.len()) => {}
                Ok(Some(pass)) => defects.push(format!("{label}: struck {:?}", pass.touched)),
                Ok(None) => defects.push(format!("{label}: open refused")),
                Err(defect) => defects.push(format!("{label}: {defect:.600}")),
            }
        }
    }
    assert_eq!(Vec::<String>::new(), defects, "{} defects", defects.len());
}

/// Returns the first failure of the call `text`, raised by the query or mid-stream, or its rows.
fn first_failure<R: Runtime>(db: &Database<R>, text: &str) -> Result<usize, Error> {
    let mut rows = 0;
    for results in query(db, text)? {
        for row in results {
            row?;
            rows += 1;
        }
    }
    Ok(rows)
}

/// A read the device fails is a storage failure of the call that met it alone: the next read of
/// the page reads it from the file again, nothing is marked, and every read is exact after it
/// and after a reopen. Space: the first page of every fourth object of the rot fixture, of every
/// object under `deep`.
#[test]
fn a_page_read_the_device_fails_refuses_that_call_alone_and_marks_nothing() {
    hook_rot_panics();
    let (pristine, _, objects) = rot_fixture();
    let (mut defects, mut cases) = (Vec::new(), 0);
    for o in sampled(&objects, 0) {
        let at = pages_of(&pristine[FILE], &o)[0];
        let (image, all) = (pristine.clone(), objects.clone());
        cases += 1;
        let answer = rot_bounded(ROT_CASE_LIMIT, move || {
            let mut sim = Sim::with_files(SEED, Config::default(), image);
            finished_run(&mut sim, |rt| -> Result<(), String> {
                let options = OpenOptions {
                    testing: Knobs::without_background_vacuum(),
                    ..no_create(REINDEX)
                };
                let db = Database::open_in(rt.clone(), FILE, &rot_log(), &options)
                    .map_err(|e| format!("open: {e:?}"))?;
                let watch = watch(&rt, at as u64, 0, &[true]);
                let want = Error::Fatal {
                    reason: FatalReason::Storage {
                        detail: format!("page {at} is unreadable"),
                    },
                };
                let text = &o.reads[0].text;
                match first_failure(&db, text) {
                    Err(e) if e == want => {}
                    other => return Err(format!("the read {text:.80} gave {other:?}")),
                }
                if watch.left() != 0 {
                    return Err("the planned failure never struck".to_owned());
                }
                all_exact(&db, &all)?;
                rot_close(db)
            })??;
            let mut sim = Sim::with_files(SEED, Config::default(), sim.files());
            finished_run(&mut sim, |rt| {
                let db = Database::open_in(rt, FILE, &rot_log(), &no_create(REINDEX))
                    .map_err(|e| format!("reopen: {e:?}"))?;
                all_exact(&db, &all)?;
                rot_close(db)
            })?
        });
        if let Err(defect) = answer {
            defects.push(format!("page {at}: {defect:.600}"));
        }
    }
    assert_eq!(Vec::<String>::new(), defects, "{} defects", defects.len());
    assert_reached("an object whose page read failed", cases, 1);
}

/// Returns whether the first `reads` reads of the page, and the read after a failure, ran within one
/// second, as one check of the page and its rechecks do.
fn one_check(touched: &[(Instant, bool)], reads: usize) -> bool {
    let reads = if reads < 3 { reads + 1 } else { reads };
    let span = touched
        .get(reads - 1)
        .map(|t| t.0.as_nanos() - touched[0].0.as_nanos());
    span.is_some_and(|ns| ns < 1_000_000_000)
}

#[test]
fn a_crash_during_a_scrub_pass_leaves_the_damage_filed_after_the_next_pass() {
    hook_rot_panics();
    let (pristine, _, objects) = scrub_fixture();
    let (mut defects, mut kept, deep) = (Vec::new(), [0; 2], profile::every_case());
    let (mut unmarked_whole, mut orphan_kept) = (0, 0);
    #[rustfmt::skip]
    let orphan = RotObject {
        is_heap: true, large: false, owner: ORPHAN_OWNER, mark: Quarantine::Database,
        name: "the database".to_owned(), reads: Vec::new(),
    };
    for (kind, o) in [orphan].into_iter().chain(sampled(&objects, 0)).enumerate() {
        let rot = ROTS[kind % ROTS.len()];
        let at = pages_of(&pristine[FILE], &o)[0];
        let image = rotted_image(&pristine, at, rot);
        let judge = |db: &_, early: &_| filed_as_read(db, early, at, rot, &o, &objects);
        let baseline = scrubbed(image.clone(), at, &[], judge);
        let baseline = baseline.and_then(|p| p.ok_or_else(|| "open refused".to_owned()));
        if let Ok(p) = &baseline
            && p.early.is_empty()
            && o.mark == Quarantine::Database
        {
            unmarked_whole += 1;
        }
        let first = match baseline.map(|p| p.touched.first().map(|t| t.0)) {
            Ok(Some(first)) => first.as_nanos(),
            Ok(_) => panic!("page {at}: the scrub never read it"),
            Err(defect) => {
                defects.push(format!("page {at} {rot:?} no crash: {defect:.600}"));
                continue;
            }
        };
        let orphan = o.reads.is_empty();
        let take = if deep { CRASH_AFTER_MS.len() } else { 2 };
        for (k, ms) in CRASH_AFTER_MS.into_iter().take(take).enumerate() {
            let crash = Instant::from_nanos(first) + Duration::from_millis(ms);
            let (o, all) = (o.clone(), objects.clone());
            let answer = crashed(image.clone(), crash).and_then(|image| {
                rot_bounded(ROT_CASE_LIMIT, move || {
                    scrubbed(image, at, &[], |db, early| {
                        filed_as_read(db, early, at, rot, &o, &all)
                    })
                })
            });
            match answer {
                Ok(Some(pass)) if orphan && pass.recorded => {
                    let whole = BTreeSet::from([Quarantine::Database]);
                    if pass.mapped != whole {
                        let marks = &pass.mapped;
                        defects.push(format!(
                            "page {at} {rot:?} crash {k}: kept record marks {marks:?}"
                        ));
                    }
                    orphan_kept += 1;
                }
                Ok(Some(_)) if orphan => {}
                Ok(Some(pass)) => kept[usize::from(pass.early.is_empty())] += 1,
                Ok(None) => defects.push(format!("page {at} {rot:?} crash {k}: open refused")),
                Err(defect) => defects.push(format!("page {at} {rot:?} crash {k}: {defect:.600}")),
            }
        }
    }
    println!(
        "crashes with the mark kept, and before it: {kept:?}; with an unreached page's record \
         kept: {orphan_kept}"
    );
    assert_eq!(Vec::<String>::new(), defects, "{} defects", defects.len());
    assert_reached("a crash with the mark kept", kept[0], 1);
    assert_eq!(
        0, kept[1],
        "the next open marks from the record the scrub forced"
    );
    assert_reached("a file mark filed with no mark at open", unmarked_whole, 1);
    assert_reached(
        "a crash keeping the record of a page no structure reaches, which its open marks \
         nothing for",
        orphan_kept,
        1,
    );
}

/// Returns each text of each row of `sys::verify_findings` `db` holds, as a read prints a `where`.
pub(super) fn held_wheres<R: Runtime>(db: &Database<R>) -> Vec<String> {
    let held = db.testing().held_findings();
    let texts = held.iter().flat_map(|r| r.lines());
    texts.map(|t| format!("where: \"{t}\"")).collect()
}

/// Returns the rows of `sys::verify_findings` the engine holds, each as its texts joined, apart
/// from the one naming the mark of `object`, or an error naming them unless each other one names
/// page `at` damaged by `rot`.
fn held_naming<R: Runtime>(
    db: &Database<R>,
    at: usize,
    rot: Rot,
    object: &RotObject,
) -> Result<(bool, usize), String> {
    let (held, marked) = (
        db.testing().held_findings(),
        format!("{} is quarantined", object.name),
    );
    let (marks, rows): (Vec<_>, Vec<_>) = held.iter().partition(|r| **r == marked);
    let named = rot_named(at, rot).replace("where: \"", "").replace('"', "");
    match rows.iter().all(|r| r.contains(&named)) {
        true => Ok((!marks.is_empty(), rows.len())),
        false => Err(format!("held {held:?}")),
    }
}

/// Returns the relation the first read of `object` names, empty for an object no read crosses.
fn relation_of(object: &RotObject) -> &str {
    let Some(read) = object.reads.first() else {
        return "";
    };
    let named = read.text.split_whitespace().nth(3);
    named
        .and_then(|n| n.split('.').next())
        .expect("from x in r")
}

/// Fail unless the scrub filed damage of page `at` of `object` as a read would: one finding naming
/// the page, `object` alone marked, a write to it refused naming it, reads of it refused naming it
/// unless it is an index, and every read of another relation exact. A database marked whole by its
/// open holds no finding of the page. A mark the open met has the one finding naming it.
#[rustfmt::skip]
pub(super) fn filed_as_read<R: Runtime>(db: &Database<R>, early: &BTreeSet<Quarantine>, at: usize, rot: Rot, object: &RotObject, objects: &[RotObject]) -> Result<(), String> {
    let whole = object.mark == Quarantine::Database;
    let refused = Err(object.name.clone());
    if marks(db) != BTreeSet::from([object.mark]) {
        return Err(format!("marks {:?}", marks(db)));
    }
    let named = rot_named(at, rot);
    let marked = !early.is_empty();
    let marks = Vec::from_iter(marked.then(|| format!("{} is quarantined", object.name)));
    match rot_read(db, FINDINGS)?.map(crate::scrub::marks_apart) {
        Ok((m, rows)) if m == marks && rows.len() == 1 && rows[0].contains(&named) => {}
        Err(what) if whole && what == object.name && held_naming(db, at, rot, object)? == (marked, usize::from(!marked)) => {}
        other => return Err(format!("findings {other:?}")),
    }
    for o in objects {
        let read = rot_read(db, &o.reads[0].text)?;
        let same = relation_of(o) == relation_of(object);
        let fine = if whole || o.is_heap && o.name == object.name {
            read == refused
        } else {
            read == Ok(o.reads[0].want.clone()) || object.is_heap && same && read == refused
        };
        if !fine {
            return Err(format!("{} reads {read:.300?}", o.name));
        }
    }
    let insert = match relation_of(object) {
        "rows" => format!(r#"insert rows {{ id: rows.key({ROT_ROW}), name: "rotted" }}"#),
        "filler" => r#"insert filler { id: filler.key(999), body: "b" }"#.to_owned(),
        _ => r#"insert docs.Small { id: docs.key(99), tag: "t", note: "n" }"#.to_owned(),
    };
    let wrote = commit(db, &insert, || {}).map_err(|e| refused_what(e, "commit", &insert));
    if wrote != Err(Ok(object.name.clone())) {
        return Err(format!("a write to it {wrote:?}"));
    }
    Ok(())
}
