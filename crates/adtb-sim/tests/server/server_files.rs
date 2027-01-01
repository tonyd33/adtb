//! File scans through a role session: `file_roots` confines them, the in-process API is not.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::once;
use adtb_testkit::scratch::Scratch;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Wake, Waker};

use adtb::runtime::{ThreadId, Threads};
use adtb::{
    Completion, Database, Error, Log, Observation, OpenOptions, Pins, Registration, RejectReason,
    RoleBinding, RoleSession, Task, TaskOptions, Value,
};
use adtb_sim::SimRuntime;

use crate::server_binding::{Gate, gated};
use adtb_simkit::open::options;
use api::{printed, results};

const SCHEMA: &str = r#"module shop
add module shop
add type Named = { name: Text }
add relation loaded : Named key name
define fn gate (n: I64) -> I64 = host "gate" version "1.0" deterministic
"#;

const GRANTS: &str = "module shop
grant insert loaded, read loaded to ann with grant option
";

const LOAD: &str = r"import shop
txn load (p: Text) -> I64 =
  transact
    insert loaded from (from r in read_csv(p, Named) select r)
    return 1
";

pub(super) fn tree(name: &str) -> Scratch {
    let at = Scratch::new("server-files", name);
    for dir in ["root/sub", "out"] {
        std::fs::create_dir_all(at.join(dir)).expect("the directory is made");
    }
    for file in ["root/in.csv", "root/sub/deep.csv", "out/secret.csv"] {
        let stem = Path::new(file)
            .file_stem()
            .expect("a stem")
            .to_string_lossy();
        std::fs::write(at.join(file), format!("name\n{stem}\n")).expect("the file is written");
    }
    at
}

struct Unpark {
    rt: SimRuntime,
    thread: ThreadId,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.rt.unpark(self.thread);
    }
}

pub(super) fn finish(rt: &SimRuntime, task: &Task<SimRuntime>) -> Result<Vec<String>, Error> {
    let waker = Waker::from(Arc::new(Unpark {
        rt: rt.clone(),
        thread: rt.current(),
    }));
    task.supply(usize::MAX);
    let mut rows = Vec::new();
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(_) => {}
            Observation::Batch(b) => {
                let batch = b.rows().expect("a task of values");
                rows.extend(batch.iter().map(|v| format!("{v:?}")));
            }
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return Err(e),
            Observation::Done(_) => return Ok(rows),
        }
    }
}

pub(super) struct Server {
    rt: SimRuntime,
    db: Database<SimRuntime>,
    owner: RoleSession<SimRuntime>,
    gate: Arc<Gate>,
}

impl Server {
    pub(super) fn new(rt: SimRuntime, base: &Path, roots: Vec<PathBuf>) -> Server {
        rt.take_in(base, &|_| true);
        let gate = Arc::new(Gate::default());
        let files_at = |log: &[&str]| {
            let opts = OpenOptions {
                file_root: Some(base.to_path_buf()),
                file_roots: roots.clone(),
                ..gated(&rt, &gate)
            };
            open::open(&rt, "files.adt", &Log::new(log.iter().copied()), &opts)
                .expect("the database opens")
        };
        let db = files_at(&[SCHEMA]);
        for role in ["ann", "web", "eve"] {
            db.role_authority().create_role(role).expect("the role");
        }
        db.close().expect("close");
        let db = files_at(&[SCHEMA, GRANTS]);
        let authority = db.role_authority();
        let owner = authority.session("owner").expect("a session");
        authority
            .grant(&owner, "grant read_files to ann")
            .expect("it grants");
        Server {
            rt,
            db,
            owner,
            gate,
        }
    }

    pub(super) fn db(&self) -> &Database<SimRuntime> {
        &self.db
    }

    /// Hold the one worker on the gate until `release`.
    pub(super) fn hold(&self) -> Task<SimRuntime> {
        let text = "from n in [1, 2] select gate(n)";
        let hold = self
            .owner
            .submit_text(text, &[], TaskOptions::default())
            .expect("the holding text is admitted");
        hold.supply(usize::MAX);
        self.gate.wait(&self.rt);
        hold
    }

    pub(super) fn release(&self, hold: &Task<SimRuntime>) {
        self.gate.lift();
        finish(&self.rt, hold).expect("the holding text ends");
    }

    /// Returns the rows of a scan of `path` as ad hoc text of a role session.
    fn scan(&self, path: &str) -> Result<Vec<String>, Error> {
        let text = format!(r#"from r in read_csv("{path}", Named) select r.name"#);
        let task = self.owner.submit_text(&text, &[], TaskOptions::default())?;
        finish(&self.rt, &task)
    }

    /// Assert the scan of `path` is refused naming `named` outside the file roots.
    fn refused_naming(&self, path: &str, named: &str) {
        assert_outside(named, self.scan(path));
    }

    fn refused(&self, path: &str) {
        self.refused_naming(path, path);
    }

    /// Returns ann's bundle's binding for `web`, its one transaction loading the file its
    /// argument names.
    pub(super) fn load(&self) -> RoleBinding<SimRuntime> {
        let mut source = adtb_lang::evolve::Source::default();
        for text in [SCHEMA, GRANTS] {
            let file =
                adtb_lang::parse::parse_migration(text, adtb_lang::parse::Options::default())
                    .ok()
                    .expect("the migration parses");
            source = source.migrate(&file, text).expect("the migration applies");
        }
        let hash: String = adtb::version_hash(&source)
            .expect("the log resolves")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let text = format!("bundle load-1.0 pins 2 ({hash}) edition \"2026-10\"\n{LOAD}");
        let authority = self.db.role_authority();
        let ann = authority.session("ann").expect("a session");
        let reg = Registration::bundle(text).expect("the bundle parses");
        authority.register(&ann, &reg).expect("it registers");
        authority
            .grant(&ann, "grant call load-1.0 to web")
            .expect("it grants");
        let web = authority.session("web").expect("a session");
        authority
            .bind(&web, "load-1.0", &Pins::default())
            .expect("it binds")
    }

    fn call(&self, bound: &RoleBinding<SimRuntime>, path: &str) -> Result<Vec<String>, Error> {
        let task = bound.submit(1, vec![Value::text(path)], TaskOptions::default())?;
        finish(&self.rt, &task)
    }
}

/// Assert `got` is the refusal of a read naming `named` outside the file roots.
fn assert_outside(named: &str, got: Result<Vec<String>, Error>) {
    let detail = format!("file `{named}` is outside file_roots");
    adtb_testkit::refused_as(
        got,
        &Error::Rejected {
            reason: RejectReason::Denied {
                detail: detail.clone(),
            },
        },
        &format!("denied: {detail}"),
    );
}

#[test]
fn an_empty_file_roots_refuses_every_read_with_read_files_held() {
    let base = tree("empty");
    once(1, |rt| {
        let s = Server::new(rt, &base, Vec::new());
        s.refused("root/in.csv");
        s.refused("root/nosuch.csv");
        s.refused("root/*.csv");
        s.refused("nosuch/*.csv");
    });
}

#[test]
fn a_read_inside_a_root_passes() {
    let base = tree("inside");
    once(2, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        assert_eq!(1, s.scan("root/in.csv").expect("relative").len());
        assert_eq!(1, s.scan("root/sub/deep.csv").expect("deeper").len());
        assert_eq!(1, s.scan("root/sub/../in.csv").expect("stays inside").len());
        assert_eq!(1, s.scan("root/*.csv").expect("a glob").len());
        assert_eq!(
            1,
            s.scan("root/*/deep.csv").expect("a directory glob").len()
        );
        let absolute = base.join("root/in.csv");
        let absolute = absolute.to_str().expect("a text path");
        assert_eq!(1, s.scan(absolute).expect("absolute").len());
    });
}

#[test]
fn a_root_of_absolute_path_confines_the_same() {
    let base = tree("absolute");
    once(3, |rt| {
        let s = Server::new(rt, &base, vec![base.join("root")]);
        assert_eq!(1, s.scan("root/in.csv").expect("inside").len());
        s.refused("out/secret.csv");
    });
}

#[test]
fn a_root_is_a_whole_path_component() {
    let base = tree("component");
    std::fs::create_dir_all(base.join("rootless")).expect("the directory is made");
    std::fs::write(base.join("rootless/a.csv"), "name\na\n").expect("the file is written");
    once(4, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        s.refused("rootless/a.csv");
    });
}

#[test]
fn dot_dot_out_of_a_root_is_refused_whether_or_not_the_file_exists() {
    let base = tree("dotdot");
    once(5, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        s.refused("root/../out/secret.csv");
        s.refused("root/../out/nosuch.csv");
        s.refused("out/secret.csv");
        s.refused("/etc/hostname");
    });
}

#[test]
fn a_symlink_inside_a_root_pointing_out_is_refused() {
    let base = tree("symlink");
    let target = base.join("out/secret.csv");
    std::os::unix::fs::symlink(&target, base.join("root/link.csv")).expect("the link");
    std::os::unix::fs::symlink(base.join("out"), base.join("root/dir")).expect("the link");
    once(6, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        s.refused("root/link.csv");
        s.refused("root/dir/secret.csv");
        s.refused("root/dir/*.csv");
        s.refused_naming("root/*/nosuch.csv", "root/dir/nosuch.csv");
    });
}

#[test]
fn a_symlink_inside_a_root_pointing_inside_is_refused() {
    let base = tree("symlink-in");
    std::os::unix::fs::symlink(base.join("root/in.csv"), base.join("root/alias.csv"))
        .expect("the link");
    once(7, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        s.refused("root/alias.csv");
    });
}

#[test]
fn a_glob_reaching_out_is_refused() {
    let base = tree("glob");
    std::os::unix::fs::symlink(base.join("out/secret.csv"), base.join("root/z.csv"))
        .expect("the link");
    once(8, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        s.refused_naming("root/*.csv", "root/z.csv");
        s.refused("root/../out/*.csv");
        s.refused("*/secret.csv");
        s.refused("root/../out/nosuch*.csv");
    });
}

#[test]
fn a_directory_a_pattern_matches_is_no_file_of_the_read_and_a_symlinked_one_refuses_it() {
    let base = tree("glob-dir");
    once(9, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        assert_eq!(1, s.scan("root/*").expect("the directory is skipped").len());
        std::os::unix::fs::symlink(base.join("out"), base.join("root/away")).expect("the link");
        s.rt.take_in(&base, &|_| true);
        s.refused_naming("root/*", "root/away");
    });
}

#[test]
fn a_parameter_path_is_checked_when_the_call_runs() {
    let base = tree("parameter");
    once(10, |rt| {
        let s = Server::new(rt, &base, vec!["root".into()]);
        let bound = s.load();
        s.call(&bound, "root/in.csv").expect("inside");
        for path in ["out/secret.csv", "root/../out/secret.csv"] {
            assert_outside(path, s.call(&bound, path));
        }
        assert_eq!(
            vec![r#""in""#.to_owned()],
            printed(results(&s.db, "from l in loaded select l.name").remove(0)),
            "a refused call loads nothing"
        );
    });
}

#[test]
fn an_empty_file_roots_refuses_a_call_of_an_owner_holding_read_files() {
    let base = tree("empty-call");
    once(13, |rt| {
        let s = Server::new(rt, &base, Vec::new());
        let bound = s.load();
        assert_outside("root/in.csv", s.call(&bound, "root/in.csv"));
    });
}

#[test]
fn the_in_process_api_is_not_confined() {
    let base = tree("in-process");
    once(11, |rt| {
        let s = Server::new(rt, &base, Vec::new());
        let got = printed(
            results(
                &s.db,
                r#"from r in read_csv("out/secret.csv", Named) select r.name"#,
            )
            .remove(0),
        );
        assert_eq!(vec![r#""secret""#.to_owned()], got);
    });
}

#[test]
fn file_roots_shows_in_process_options() {
    let base = tree("shown");
    let shown = "from o in sys::process_options where o.name == \"file_roots\" select { value: o.value, derived: o.derived }";
    once(12, |rt| {
        let db = Database::open_in(rt.clone(), "a.adt", &Log::new([SCHEMA]), &options(2))
            .expect("the database opens");
        let got = printed(results(&db, shown).remove(0));
        assert_eq!(vec![r#"{ value: "", derived: True }"#.to_owned()], got);
        let opts = OpenOptions {
            file_roots: vec![base.join("root"), "other".into()],
            ..options(2)
        };
        let db =
            Database::open_in(rt, "b.adt", &Log::new([SCHEMA]), &opts).expect("the database opens");
        let got = printed(results(&db, shown).remove(0));
        let want = format!(
            r#"{{ value: "{}, other", derived: False }}"#,
            base.join("root").display()
        );
        assert_eq!(vec![want], got);
    });
}
