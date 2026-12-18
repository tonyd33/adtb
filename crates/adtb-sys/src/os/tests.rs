use std::thread;

use super::{Backend, LIVE, OsRuntime, Unavailable};
use crate::runtime::{ThreadId, Threads};

fn runtime() -> OsRuntime {
    OsRuntime::new(std::env::temp_dir(), Backend::Pool { threads: 1 })
}

fn is_live(id: ThreadId) -> bool {
    LIVE.read().unwrap().contains_key(&id)
}

#[expect(
    clippy::disallowed_methods,
    reason = "goes if a foreign thread can be observed without spawning one"
)]
fn on_host_thread<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    thread::spawn(body).join().unwrap()
}

#[test]
fn current_is_stable_within_a_thread_and_distinct_across_threads() {
    let rt = runtime();
    let me = rt.current();
    assert_eq!(me, rt.current());
    let other = on_host_thread(move || rt.current());
    assert_ne!(me, other);
}

#[test]
fn a_host_thread_is_forgotten_when_it_exits() {
    let rt = runtime();
    let rt2 = rt.clone();
    let id = on_host_thread(move || {
        let id = rt2.current();
        assert!(is_live(id));
        id
    });
    assert!(!is_live(id));
    rt.unpark(id);
}

#[test]
fn a_spawned_thread_is_forgotten_once_joined() {
    let rt = runtime();
    let rt2 = rt.clone();
    let id = rt.spawn("child", move || {
        let me = rt2.current();
        assert!(is_live(me));
    });
    rt.join(id);
    assert!(!is_live(id));
    assert!(!rt.threads.lock().contains_key(&id));
}

#[test]
fn a_spawned_thread_is_unparked_by_its_id_before_it_parks() {
    let rt = runtime();
    let rt2 = rt.clone();
    let unparked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = unparked.clone();
    let id = rt.spawn("child", move || {
        while !seen.load(std::sync::atomic::Ordering::Acquire) {
            thread::yield_now();
        }
        rt2.park();
    });
    rt.unpark(id);
    unparked.store(true, std::sync::atomic::Ordering::Release);
    rt.join(id);
}

#[test]
#[should_panic(expected = "was never handed out")]
fn unpark_of_an_id_never_handed_out_panics() {
    runtime().unpark(ThreadId(u64::MAX));
}

/// Make every later `io_uring_setup` on the calling thread fail with `EPERM`, as a sandbox does.
fn deny_io_uring_setup() {
    let nr = u32::try_from(libc::SYS_io_uring_setup).unwrap();
    let mut filter = [
        bpf(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
        bpf(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 0, 1, nr),
        bpf(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | libc::EPERM.cast_unsigned(),
        ),
        bpf(libc::BPF_RET | libc::BPF_K, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let prog = libc::sock_fprog {
        len: u16::try_from(filter.len()).unwrap(),
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: PR_SET_NO_NEW_PRIVS takes no pointers.
    let r = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    assert_eq!(0, r, "{}", std::io::Error::last_os_error());
    // SAFETY: `prog` and the filter it points to outlive the call, which copies them.
    let r = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &raw const prog,
        )
    };
    assert_eq!(0, r, "{}", std::io::Error::last_os_error());
}

fn bpf(code: u32, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: u16::try_from(code).unwrap(),
        jt,
        jf,
        k,
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs neither seccomp nor io_uring_setup")]
fn a_denied_io_uring_is_refused_at_construction() {
    let refused = on_host_thread(|| {
        deny_io_uring_setup();
        OsRuntime::try_new(std::env::temp_dir(), Backend::Uring { entries: 8 }).map(drop)
    });
    match refused {
        Err(Unavailable::Refused(e)) => assert_eq!(Some(libc::EPERM), e.raw_os_error()),
        other => panic!("a denied io_uring_setup gave {other:?}"),
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs neither seccomp nor io_uring_setup")]
fn the_pool_is_the_fallback_where_io_uring_is_denied() {
    let on_pool = on_host_thread(|| {
        deny_io_uring_setup();
        let rt = OsRuntime::on_host(std::env::temp_dir(), 8, 1);
        matches!(rt.backend.engine, super::Engine::Pool(_))
    });
    assert!(
        on_pool,
        "the host's runtime under a denied io_uring_setup is not on the pool"
    );
}

#[test]
fn both_backends_report_a_device_with_no_space_as_full() {
    use std::io;

    use crate::runtime::IoError;

    for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
        assert_eq!(
            IoError::Full,
            super::files::error(&io::Error::from(kind)),
            "{kind:?}"
        );
    }
    for errno in [libc::ENOSPC, libc::EDQUOT] {
        assert_eq!(IoError::Full, super::uring::failure(errno), "{errno}");
    }
    assert_eq!(IoError::Failed, super::uring::failure(libc::EIO));
}

const PANIC_CHILD: &str = "ADTB_SYS_PANIC_CHILD";

/// The child of `a_panic_on_a_host_thread_ends_the_process_before_its_guards_drop`; passes at
/// once in any other process.
#[test]
fn panic_child() {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            eprintln!("the guard dropped");
        }
    }
    if std::env::var_os(PANIC_CHILD).is_none() {
        return;
    }
    let rt = runtime();
    let id = rt.spawn("panicking", || {
        let _guard = Guard;
        panic!("an engine invariant");
    });
    rt.join(id);
}

#[test]
#[cfg_attr(miri, ignore = "Miri spawns no process")]
fn a_panic_on_a_host_thread_ends_the_process_before_its_guards_drop() {
    use std::os::unix::process::ExitStatusExt;

    let child = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", "os::tests::panic_child", "--nocapture"])
        .env(PANIC_CHILD, "1")
        .output()
        .expect("the child starts");
    let stderr = String::from_utf8_lossy(&child.stderr);
    assert_eq!(Some(libc::SIGABRT), child.status.signal(), "{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert!(lines.contains(&"an engine invariant"), "{stderr}");
    assert!(!lines.contains(&"the guard dropped"), "{stderr}");
}

mod injector {
    //! Interleavings of the injector's admission, the device and its completion that io_uring allows,
    //! driven one step at a time.

    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::os::faults::Lasting;
    use crate::os::files::{Files, Outcome};
    use crate::runtime::{AlignedBuf, Done, Faults, FileId, IoError, Op};

    const SECTOR: usize = 4096;

    /// A directory under the workspace's `target/tmp`, on a file system that takes direct I/O,
    /// removed when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(label: &str) -> Dir {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/tmp/injector")
                .join(format!("{label}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("a scratch directory");
            Dir(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                std::fs::remove_dir_all(&self.0).expect("the scratch directory is removed");
            }
        }
    }

    fn faults(seed: u64) -> Faults {
        Faults {
            seed,
            ..Faults::none(SECTOR as u64)
        }
    }

    fn block(byte: u8) -> AlignedBuf {
        AlignedBuf::from_slice(&[byte; SECTOR])
    }

    /// Run `op` with its admission, the device and its completion back to back.
    fn run(files: &Files, op: Op) -> Outcome {
        match files.admit(op) {
            Ok((op, after)) => {
                let out = files.perform(op);
                files.complete(after, out)
            }
            Err(out) => out,
        }
    }

    fn ok(files: &Files, op: Op) -> Done {
        let (_, done) = run(files, op);
        done.expect("the op succeeds")
    }

    /// Open `f`, created and forced with `block(1)` at its start.
    fn forced(files: &Files) -> FileId {
        let Done::Opened { file, .. } = ok(
            files,
            Op::Open {
                path: "f".to_owned(),
                create: true,
            },
        ) else {
            panic!("an open answers the file")
        };
        ok(files, Op::SyncDir { dir: String::new() });
        ok(
            files,
            Op::Write {
                file,
                offset: 0,
                buf: block(1),
            },
        );
        ok(files, Op::Sync { file });
        file
    }

    /// Fail unless `kept` holds for some seed and fails for another, searching the first 64 seeds
    /// until it has seen both.
    fn both_ways(what: &str, kept: impl Fn(u64) -> bool) {
        let mut seen = [false; 2];
        for seed in (0..).take(64) {
            seen[usize::from(kept(seed))] = true;
            if seen == [true; 2] {
                return;
            }
        }
        panic!("{what}: seen undone and kept {seen:?} over 64 seeds");
    }

    fn stored(dir: &Dir) -> Option<Vec<u8>> {
        std::fs::read(dir.0.join("f")).ok()
    }

    /// A `Remove` the device finished before its completion: the crash neither panics nor keeps its
    /// file's unforced writes pending, and the removal, unforced, survives in some seeds and is undone
    /// in others.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_crash_settles_a_removal_the_device_finished_before_its_completion() {
        both_ways("the removal", |seed| {
            let dir = Dir::new("remove");
            let files = Files::new(dir.0.clone(), Some(faults(seed)));
            let file = forced(&files);
            ok(
                &files,
                Op::Write {
                    file,
                    offset: 0,
                    buf: block(2),
                },
            );
            let Ok((op, _after)) = files.admit(Op::Remove {
                path: "f".to_owned(),
            }) else {
                panic!("seed {seed}: the removal is admitted")
            };
            assert_eq!(Ok(Done::Removed), files.perform(op).1, "seed {seed}");
            files.crash();
            stored(&dir).is_none()
        });
    }

    /// A creation the device finished before its completion is unforced, so a crash may undo it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_crash_may_undo_a_creation_the_device_finished_before_its_completion() {
        both_ways("the creation", |seed| {
            let dir = Dir::new("create");
            let files = Files::new(dir.0.clone(), Some(faults(seed)));
            let Ok((op, _after)) = files.admit(Op::Open {
                path: "f".to_owned(),
                create: true,
            }) else {
                panic!("seed {seed}: the open is admitted")
            };
            let (_, Ok(Done::Opened { .. })) = files.perform(op) else {
                panic!("seed {seed}: the device opens it")
            };
            files.crash();
            stored(&dir).is_some()
        });
    }

    /// A read that rots a bit, with a write completed between the device's read and the read's
    /// completion: the file holds that write, with at most the one bit flipped.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_rotted_bit_never_reverts_a_write_completed_after_the_read() {
        let dir = Dir::new("rot");
        let files = Files::new(dir.0.clone(), Some(faults(0)));
        let file = forced(&files);
        files.set_faults(Faults {
            corrupt_p: 1.0,
            ..faults(0)
        });
        let Ok((op, after)) = files.admit(Op::Read {
            file,
            offset: 0,
            buf: AlignedBuf::zeroed(SECTOR),
        }) else {
            panic!("the read is admitted")
        };
        let read = files.perform(op);
        ok(
            &files,
            Op::Write {
                file,
                offset: 0,
                buf: block(2),
            },
        );
        let (buf, done) = files.complete(after, read);
        assert_eq!(Ok(Done::Read(SECTOR)), done);
        let flipped =
            |bytes: &[u8], from: u8| -> u32 { bytes.iter().map(|b| (b ^ from).count_ones()).sum() };
        assert_eq!(1, flipped(&buf.expect("the buffer"), 1));
        let now = stored(&dir).expect("the file");
        assert!(flipped(&now, 2) <= 1, "the later write was reverted");
    }

    /// Write `block(2)` over the forced `f`, in flight across `between`, then crash. Returns whether
    /// the crash kept the write.
    fn in_flight_across(seed: u64, between: impl FnOnce(&Files, FileId)) -> bool {
        let dir = Dir::new("in-flight");
        let files = Files::new(dir.0.clone(), Some(faults(seed)));
        let file = forced(&files);
        let Ok((op, after)) = files.admit(Op::Write {
            file,
            offset: 0,
            buf: block(2),
        }) else {
            panic!("seed {seed}: the write is admitted")
        };
        between(&files, file);
        let out = files.perform(op);
        assert_eq!(
            Ok(Done::Written),
            files.complete(after, out).1,
            "seed {seed}"
        );
        files.crash();
        let now = stored(&dir).expect("the file");
        assert!(
            now == *block(1) || now == *block(2),
            "seed {seed}: the write lands whole or not at all"
        );
        now == *block(2)
    }

    /// A `Sync` admitted while a write is in flight does not force it: a crash after the write
    /// completes, with no later `Sync`, may lose it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_force_leaves_a_write_still_in_flight_unforced() {
        both_ways("the write", |seed| {
            in_flight_across(seed, |files, file| {
                assert_eq!(Ok(Done::Synced), run(files, Op::Sync { file }).1);
            })
        });
    }

    /// A `Sync` that fails while a write is in flight leaves the write unforced and its landing
    /// unrestored: a crash after it completes may lose it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_failed_force_leaves_a_write_still_in_flight_unforced() {
        both_ways("the write", |seed| {
            in_flight_across(seed, |files, file| {
                files.set_faults(Faults {
                    fail_p: 1.0,
                    ..faults(seed)
                });
                assert_eq!(Err(IoError::Failed), run(files, Op::Sync { file }).1);
                files.set_faults(faults(seed));
            })
        });
    }

    /// Two forces of one file in flight at a crash, each over a write to the same sector: the crash
    /// may lose both writes, putting back what the sector held before the first.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_crash_may_lose_the_writes_of_two_forces_in_flight() {
        both_ways("the first write", |seed| {
            let dir = Dir::new("two-forces");
            let files = Files::new(dir.0.clone(), Some(faults(seed)));
            let file = forced(&files);
            for byte in [2, 3] {
                ok(
                    &files,
                    Op::Write {
                        file,
                        offset: 0,
                        buf: block(byte),
                    },
                );
                let Ok(_in_flight) = files.admit(Op::Sync { file }) else {
                    panic!("seed {seed}: the force is admitted")
                };
            }
            files.crash();
            let now = stored(&dir).expect("the file");
            assert!(
                [1, 2, 3].iter().any(|&b| now == *block(b)),
                "seed {seed}: each write lands whole or not at all"
            );
            now == *block(1)
        });
    }

    /// A read that would rot a bit of a sector a write in flight covers leaves the device as it is:
    /// the read answers the stored bytes, no damage is reported, and the write lands.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_read_rots_no_sector_a_write_in_flight_covers() {
        let dir = Dir::new("rot-in-flight");
        let files = Files::new(dir.0.clone(), Some(faults(0)));
        let file = forced(&files);
        files.set_faults(Faults {
            corrupt_p: 1.0,
            ..faults(0)
        });
        let Ok((op, read_after)) = files.admit(Op::Read {
            file,
            offset: 0,
            buf: AlignedBuf::zeroed(SECTOR),
        }) else {
            panic!("the read is admitted")
        };
        let read = files.perform(op);
        let Ok((op, write_after)) = files.admit(Op::Write {
            file,
            offset: 0,
            buf: block(2),
        }) else {
            panic!("the write is admitted")
        };
        let (buf, done) = files.complete(read_after, read);
        assert_eq!(Ok(Done::Read(SECTOR)), done);
        assert_eq!(*block(1), *buf.expect("the buffer"));
        let out = files.perform(op);
        assert_eq!(Ok(Done::Written), files.complete(write_after, out).1);
        assert_eq!(Vec::<crate::os::Damage>::new(), files.damage());
        assert_eq!(Some((*block(2)).to_vec()), stored(&dir));
    }

    /// A bit rotted on the forced `f`, then an unforced rewrite: the damage lasts after a crash
    /// exactly when the crash loses the rewrite, and the crash loses it in some seeds and keeps it in
    /// others.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_crash_that_loses_the_rewrite_of_a_rotted_sector_brings_its_damage_back() {
        both_ways("the rewrite", |seed| {
            let dir = Dir::new("rot-rewrite");
            let files = Files::new(dir.0.clone(), Some(faults(seed)));
            let file = forced(&files);
            files.set_faults(Faults {
                corrupt_p: 1.0,
                ..faults(seed)
            });
            let read = Op::Read {
                file,
                offset: 0,
                buf: AlignedBuf::zeroed(SECTOR),
            };
            let (rotted, _) = run(&files, read);
            let rotted = rotted.expect("the buffer");
            files.set_faults(faults(seed));
            let buf = block(2);
            ok(
                &files,
                Op::Write {
                    file,
                    offset: 0,
                    buf,
                },
            );
            assert_eq!(
                Vec::<Lasting>::new(),
                files.lasting(),
                "seed {seed}: a rewrite ends it"
            );
            files.crash();
            let now = stored(&dir).expect("the file");
            let kept = now == *block(2);
            assert!(
                kept || now == *rotted,
                "seed {seed}: the rewrite lands whole or not at all"
            );
            let lasting: Vec<_> = files.lasting().iter().map(|l| l.bytes().to_vec()).collect();
            let expected = if kept {
                vec![]
            } else {
                vec![vec![lasting_byte(&rotted)]]
            };
            assert_eq!(
                expected, lasting,
                "seed {seed}: the damage lasts only on the rotted bytes"
            );
            kept
        });
    }

    /// Returns the one-byte range of the byte of `rotted` that differs from `block(1)`.
    fn lasting_byte(rotted: &[u8]) -> std::ops::Range<u64> {
        let at = rotted.iter().position(|&b| b != 1).expect("a rotted byte") as u64;
        at..at + 1
    }

    fn open(files: &Files, path: &str) -> FileId {
        let Done::Opened { file, .. } = ok(
            files,
            Op::Open {
                path: path.to_owned(),
                create: true,
            },
        ) else {
            panic!("an open answers the file")
        };
        file
    }

    fn write(files: &Files, file: FileId, sector: u64, byte: u8) {
        ok(
            files,
            Op::Write {
                file,
                offset: sector * SECTOR as u64,
                buf: block(byte),
            },
        );
    }

    /// Returns the bytes of sector number `sector` of `file`, or the error the read failed with.
    fn read(files: &Files, file: FileId, sector: u64) -> Result<Vec<u8>, IoError> {
        let (buf, done) = run(
            files,
            Op::Read {
                file,
                offset: sector * SECTOR as u64,
                buf: AlignedBuf::zeroed(SECTOR),
            },
        );
        done.map(|_| buf.expect("a read returns its buffer").to_vec())
    }

    /// Returns the byte every byte of `bytes` is, if one is.
    fn fill(bytes: Vec<u8>) -> Option<u8> {
        let first = *bytes.first()?;
        bytes.iter().all(|&b| b == first).then_some(first)
    }

    /// A rename of `f` over `g`, whose sector 0 is unreadable and whose unreadable sector 1 an
    /// unforced write rewrote, with a write through `g`'s old handle after it, then a crash. When the
    /// crash keeps the rename, `g` holds `f`'s bytes, every sector readable, and no damage lasts. When
    /// it undoes the rename, `g`'s sector 0 is unreadable again and its damage lasts.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn a_rename_over_a_file_drops_what_the_replaced_file_held_until_a_crash_undoes_it() {
        both_ways("the rename", |seed| {
            let dir = Dir::new("rename-over");
            let files = Files::new(dir.0.clone(), Some(faults(seed)));
            let g = open(&files, "g");
            let f = open(&files, "f");
            for (file, byte) in [(g, 1), (f, 3)] {
                write(&files, file, 0, byte);
                write(&files, file, 1, byte);
                ok(&files, Op::Sync { file });
            }
            ok(&files, Op::SyncDir { dir: String::new() });
            files.set_faults(Faults {
                latent_p: 1.0,
                ..faults(seed)
            });
            for sector in [0, 1] {
                assert_eq!(Err(IoError::Failed), read(&files, g, sector), "seed {seed}");
            }
            files.set_faults(faults(seed));
            write(&files, g, 1, 2);
            ok(
                &files,
                Op::Rename {
                    from: "f".to_owned(),
                    to: "g".to_owned(),
                    replace: true,
                },
            );
            write(&files, g, 0, 4);
            files.crash();
            let after = files.restarted();
            let kept = !dir.0.join("f").exists();
            let g = open(&after, "g");
            let lasting: Vec<_> = after
                .lasting()
                .iter()
                .map(|l| (l.path().to_owned(), l.bytes().to_vec()))
                .collect();
            if kept {
                for sector in [0, 1] {
                    assert_eq!(
                        Ok(Some(3)),
                        read(&after, g, sector).map(fill),
                        "seed {seed}: sector {sector} of the renamed file"
                    );
                }
                assert_eq!(Vec::<(String, Vec<_>)>::new(), lasting, "seed {seed}");
            } else {
                assert_eq!(Err(IoError::Failed), read(&after, g, 0), "seed {seed}");
                assert_eq!(
                    vec![(
                        "g".to_owned(),
                        std::iter::once(0..SECTOR as u64).collect::<Vec<_>>()
                    )],
                    lasting,
                    "seed {seed}: the replaced file's damage is back"
                );
            }
            kept
        });
    }

    /// How one `Sync` of a schedule ends.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Ends {
        /// The injector fails it at its admission.
        Refused,
        /// The device runs it and it succeeds.
        Forces,
        /// The device fails it.
        Fails,
        /// The crash cuts it off in flight.
        Cut,
    }

    const ENDS: [Ends; 4] = [Ends::Refused, Ends::Forces, Ends::Fails, Ends::Cut];

    /// Admit a `Sync` of `file` that ends as `ends`. Returns it as the device is to run it, when the
    /// injector admits it.
    fn admit_sync(
        files: &Files,
        seed: u64,
        file: FileId,
        ends: Ends,
    ) -> Option<(Op, Option<crate::os::faults::After>)> {
        if ends == Ends::Refused {
            files.set_faults(Faults {
                fail_p: 1.0,
                ..faults(seed)
            });
            let Err((_, refused)) = files.admit(Op::Sync { file }) else {
                panic!("seed {seed}: the force is refused at its admission")
            };
            assert_eq!(Err(IoError::Failed), refused, "seed {seed}");
            files.set_faults(faults(seed));
            return None;
        }
        let Ok(admitted) = files.admit(Op::Sync { file }) else {
            panic!("seed {seed}: the force is admitted")
        };
        Some(admitted)
    }

    /// Write `block(2)` and then `block(3)` over the forced `f`, each followed by a `Sync` admitted
    /// before either completes, complete the two in `order` as each ends, then crash. Returns the byte
    /// every byte of `f` is, if one is.
    fn overlapping(seed: u64, ends: [Ends; 2], order: [usize; 2]) -> Option<u8> {
        let dir = Dir::new("overlapping");
        let files = Files::new(dir.0.clone(), Some(faults(seed)));
        let file = forced(&files);
        let mut syncs = Vec::new();
        for (k, byte) in [2, 3].into_iter().enumerate() {
            write(&files, file, 0, byte);
            syncs.push(admit_sync(&files, seed, file, ends[k]));
        }
        for k in order {
            let Some((op, after)) = syncs[k].take() else {
                continue;
            };
            let (out, expected) = match ends[k] {
                Ends::Forces => (files.perform(op), Ok(Done::Synced)),
                Ends::Fails => ((None, Err(IoError::Failed)), Err(IoError::Failed)),
                Ends::Cut | Ends::Refused => continue,
            };
            assert_eq!(expected, files.complete(after, out).1, "seed {seed}");
        }
        files.crash();
        stored(&dir).and_then(fill)
    }

    /// Every schedule of two `Sync`s of one file, each admitted after a write to the same sector and
    /// before either completes, each refused, forcing, failing or cut off by the crash, completing in
    /// either order. A force that succeeds keeps every write completed before its admission, and the
    /// sector holds the last write kept, or what the first force left. Over 64 seeds each schedule
    /// reaches every content its forces allow.
    #[test]
    #[cfg_attr(miri, ignore = "Miri opens no file for direct I/O")]
    fn overlapping_forces_of_one_file_keep_what_any_that_succeeds_covers() {
        for first in ENDS {
            for second in ENDS {
                for order in [[0, 1], [1, 0]] {
                    let ends = [first, second];
                    let forced = |k: usize| ends[k..].contains(&Ends::Forces);
                    let mut allowed = BTreeSet::new();
                    for kept in [[false, false], [false, true], [true, false], [true, true]] {
                        if (0..2).all(|k| kept[k] || !forced(k)) {
                            allowed.insert(if kept[1] {
                                3
                            } else if kept[0] {
                                2
                            } else {
                                1
                            });
                        }
                    }
                    let mut seen = BTreeSet::new();
                    for seed in (0..).take(64) {
                        let now = overlapping(seed, ends, order).unwrap_or_else(|| {
                            panic!("seed {seed}, {ends:?} in order {order:?}: a whole block")
                        });
                        assert!(
                            allowed.contains(&now),
                            "seed {seed}, {ends:?} in order {order:?}: {now} is not one of {allowed:?}"
                        );
                        seen.insert(now);
                        if seen == allowed {
                            break;
                        }
                    }
                    assert_eq!(allowed, seen, "{ends:?} in order {order:?} over 64 seeds");
                }
            }
        }
    }
}
