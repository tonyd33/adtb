//! The `adtb` binary run against a real database file.

extern crate adtb_heap_cap as _;

use adtb_testkit::scratch::Scratch;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

const SCHEMA: &str = r"module test
add module test
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | Google    { gid: Text }
  | Apple     { sub: Text }
add relation identities : Identity
  key id generate sequence
  unique (email) in EmailPass
  unique (gid) in Google
  unique (sub) in Apple
add set OAuth of identities = Google | Apple
";

const SIGN_INS: &str = r#"from i in identities select match i
  | EmailPass e -> e.email
  | Google g    -> "google " ++ g.gid
  | Apple a     -> "apple " ++ a.sub"#;

/// Returns a new directory holding `schema.adt`, the path of that schema and the path of a
/// database file in it.
fn scratch(name: &str) -> (Scratch, PathBuf, PathBuf) {
    let dir = Scratch::new("shell", name);
    let schema = dir.join("schema.adt");
    std::fs::write(&schema, SCHEMA).unwrap();
    let db = dir.join("db.adt");
    (dir, schema, db)
}

fn adtb(args: &[&str], stdin: &str) -> Output {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_adtb"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the shell starts");
    child
        .stdin
        .take()
        .expect("a piped stdin")
        .write_all(stdin.as_bytes())
        .expect("the shell reads its stdin");
    child.wait_with_output().expect("the shell exits")
}

fn create(schema: &Path, db: &Path) {
    let out = adtb(
        &[
            "--create",
            "--schema",
            schema.to_str().unwrap(),
            db.to_str().unwrap(),
        ],
        "",
    );
    assert!(out.status.success(), "create: {out:?}");
}

/// Returns the output of `-c text`, asserting it exits 0.
#[track_caller]
fn run(db: &Path, text: &str) -> Output {
    let out = output_of(db, text);
    assert!(out.status.success(), "`{text}`: {out:?}");
    out
}

/// Returns the output of `-c text`, whatever its exit status.
fn output_of(db: &Path, text: &str) -> Output {
    adtb(&[db.to_str().unwrap(), "-c", text], "")
}

fn stdout(out: &Output) -> Vec<String> {
    String::from_utf8(out.stdout.clone())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

fn seed(db: &Path) {
    let out = run(
        db,
        r#"transact
  let ann = insert users { name: "ann" }
  let bo = insert users { name: "bo" }
  insert identities.EmailPass { user: key ann, email: "ann@example.com", hash: bytes("h1") }
  insert identities.Google { user: key ann, gid: "g-ann" }
  insert identities.Apple { user: key bo, sub: "a-bo" }"#,
    );
    assert!(stdout(&out).is_empty(), "a write prints nothing: {out:?}");
}

#[test]
fn recent_commits_are_listed_and_readable_after_reopen() {
    let (_dir, schema, db) = scratch("recent");
    create(&schema, &db);
    let out = adtb(
        &[db.to_str().unwrap()],
        "set setting RetentionWindow = { length: 1h }\ninsert users { name: \"ann\" }\n",
    );
    assert!(out.status.success(), "{out:?}");
    let out = run(
        &db,
        "from c in sys::commit_times, n in (at commit c.position { from u in users select u.name }) select n",
    );
    assert_eq!(vec![r#""ann""#], stdout(&out));
}

#[test]
fn a_created_database_answers_a_match_over_constructors() {
    let (_dir, schema, db) = scratch("match");
    create(&schema, &db);
    seed(&db);
    let out = run(&db, SIGN_INS);
    let mut rows = stdout(&out);
    rows.sort();
    assert_eq!(
        vec![
            r#""ann@example.com""#,
            r#""apple a-bo""#,
            r#""google g-ann""#
        ],
        rows
    );
}

#[test]
fn query_rows_print_one_per_line_in_the_textual_syntax() {
    let (_dir, schema, db) = scratch("rows");
    create(&schema, &db);
    seed(&db);
    let out = run(
        &db,
        "from u in users select { name: u.name } order by u.name",
    );
    assert_eq!(
        vec![r#"{ name: "ann" }"#, r#"{ name: "bo" }"#],
        stdout(&out)
    );
}

#[test]
fn a_failing_text_prints_its_error_and_exits_with_one() {
    let (_dir, schema, db) = scratch("fails");
    create(&schema, &db);
    seed(&db);
    let out = output_of(
        &db,
        r#"insert identities.Google { user: users.key(1), gid: "g-ann" }"#,
    );
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    let err = stderr(&out);
    assert_eq!(1, err.lines().count(), "one line: {err}");
    assert_eq!(
        "constraint `test::identities.unique(gid) in Google` is violated by 2 rows\n",
        err
    );
}

#[test]
fn a_text_that_does_not_check_is_rejected_as_invalid() {
    let (_dir, schema, db) = scratch("invalid");
    create(&schema, &db);
    let out = output_of(&db, "from u in nowhere select u");
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        "`nowhere` is a parameter of this text, but the call supplies no value for it\n",
        stderr(&out)
    );
}

#[test]
fn a_schema_file_declaring_a_fn_named_like_a_field_before_its_relation_creates_the_database() {
    let dir = Scratch::new("shell", "named-like-a-field");
    let schema = dir.join("s.adt");
    std::fs::write(
        &schema,
        "module demo
relation pets : Pet key name
type Pet = { name: Text }
fn name () -> I64 = count(1 for p in pets)
",
    )
    .unwrap();
    let db = dir.join("db.adt");
    let out = adtb(
        &[
            "--create",
            "--schema",
            schema.to_str().unwrap(),
            db.to_str().unwrap(),
            "-c",
            "from p in pets select p",
        ],
        "",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(Vec::<String>::new(), stdout(&out));
    assert_eq!("", stderr(&out));
}

#[test]
fn a_script_on_stdin_runs_each_text_in_turn() {
    let (_dir, schema, db) = scratch("script");
    create(&schema, &db);
    let script = r#"-- two users, then a query split over lines
insert users { name: "ann" }
insert users {
  name: "bo"
}
from u in users
  select u.name
  order by u.name
"#;
    let out = adtb(&[db.to_str().unwrap()], script);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(vec![r#""ann""#, r#""bo""#], stdout(&out));
}

#[test]
fn an_indented_line_continues_a_text_in_a_script() {
    let (_dir, schema, db) = scratch("indented");
    create(&schema, &db);
    seed(&db);
    let script = format!("{SIGN_INS}\nfrom u in users select u.name\n  order by u.name\n");
    let out = adtb(&[db.to_str().unwrap()], &script);
    assert!(out.status.success(), "{out:?}");
    let rows = stdout(&out);
    let mut sign_ins = rows[..3].to_vec();
    sign_ins.sort();
    assert_eq!(
        vec![
            r#""ann@example.com""#,
            r#""apple a-bo""#,
            r#""google g-ann""#
        ],
        sign_ins
    );
    assert_eq!(vec![r#""ann""#, r#""bo""#], rows[3..]);
}

#[test]
fn a_transact_block_ends_at_an_unindented_line_in_a_script() {
    let (_dir, schema, db) = scratch("transact-ends");
    create(&schema, &db);
    let script = r#"transact
  insert users { name: "ann" }
  insert users { name: "bo" }
from u in users select u.name order by u.name
"#;
    let out = adtb(&[db.to_str().unwrap()], script);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(vec![r#""ann""#, r#""bo""#], stdout(&out));
}

#[test]
fn a_script_with_a_failing_text_runs_on_and_exits_with_one() {
    let (_dir, schema, db) = scratch("script-fails");
    create(&schema, &db);
    let script = r#"insert users { name: 1 }
insert users { name: "bo" }
from u in users select u.name
"#;
    let out = adtb(&[db.to_str().unwrap()], script);
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(vec![r#""bo""#], stdout(&out));
    assert_eq!(1, stderr(&out).lines().count(), "{out:?}");
}

#[test]
fn a_blank_line_runs_an_unfinished_text_so_its_error_shows() {
    let (_dir, schema, db) = scratch("blank");
    create(&schema, &db);
    let script = "from u in users\n\nfrom u in users select u.name\n";
    let out = adtb(&[db.to_str().unwrap()], script);
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        "expected `select`, found the end of the text\n",
        stderr(&out)
    );
}

#[test]
fn a_transact_block_runs_on_until_a_blank_line() {
    let (_dir, schema, db) = scratch("transact");
    create(&schema, &db);
    let script = r#"transact
  insert users { name: "ann" }
  insert users { name: "bo" }

from u in users select u.name
"#;
    let out = adtb(&[db.to_str().unwrap()], script);
    assert!(out.status.success(), "{out:?}");
    let mut rows = stdout(&out);
    rows.sort();
    assert_eq!(vec![r#""ann""#, r#""bo""#], rows);
}

#[test]
fn a_transact_block_refused_by_a_later_line_writes_nothing() {
    let (_dir, schema, db) = scratch("transact-refused");
    create(&schema, &db);
    let script = r#"transact
  insert users { name: "ann" }
  insert users { name: 1 }

from u in users select u.name
"#;
    let out = adtb(&[db.to_str().unwrap()], script);
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!("expected Text, found I64\n", stderr(&out));
    assert_eq!(Vec::<String>::new(), stdout(&out));
}

#[test]
fn an_interactive_transaction_spans_texts() {
    let (_dir, schema, db) = scratch("interactive");
    create(&schema, &db);
    let script = r#"\begin
insert users { name: "ann" }
insert users { name: "bo" }
from u in users select u.name order by u.name
\commit
\begin
insert users { name: "cy" }
\rollback
from u in users select u.name order by u.name
"#;
    let out = adtb(&[db.to_str().unwrap()], script);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        vec![r#""ann""#, r#""bo""#, r#""ann""#, r#""bo""#],
        stdout(&out)
    );
}

#[test]
fn a_failed_text_inside_a_transaction_leaves_it_open() {
    let (_dir, schema, db) = scratch("txn-fails");
    create(&schema, &db);
    let script = r#"\begin
insert users { name: "ann" }
insert users { name: 1 }
\commit
from u in users select u.name
"#;
    let out = adtb(&[db.to_str().unwrap()], script);
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(vec![r#""ann""#], stdout(&out));
}

#[test]
fn commit_without_a_transaction_fails() {
    let (_dir, schema, db) = scratch("no-txn");
    create(&schema, &db);
    let out = adtb(&[db.to_str().unwrap()], "\\commit\n");
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!("no transaction is open\n", stderr(&out));
}

#[test]
fn a_transaction_open_at_the_end_of_input_is_rolled_back() {
    let (_dir, schema, db) = scratch("dangling");
    create(&schema, &db);
    let out = adtb(
        &[db.to_str().unwrap()],
        "\\begin\ninsert users { name: \"ann\" }\n",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!("the open transaction is rolled back\n", stderr(&out));
    let out = run(&db, "from u in users select u.name");
    assert!(stdout(&out).is_empty(), "{out:?}");
}

#[test]
fn quit_stops_reading() {
    let (_dir, schema, db) = scratch("quit");
    create(&schema, &db);
    let out = adtb(
        &[db.to_str().unwrap()],
        "\\q\ninsert users { name: \"ann\" }\n",
    );
    assert!(out.status.success(), "{out:?}");
    let out = run(&db, "from u in users select u.name");
    assert!(stdout(&out).is_empty(), "{out:?}");
}

#[test]
fn committed_rows_survive_reopening_the_file() {
    let (_dir, schema, db) = scratch("reopen");
    create(&schema, &db);
    let out = adtb(
        &[db.to_str().unwrap()],
        "\\begin\ninsert users { name: \"ann\" }\n\\commit\n",
    );
    assert!(out.status.success(), "{out:?}");
    run(&db, r#"insert users { name: "bo" }"#);
    let out = run(&db, "from u in users select u.name order by u.name");
    assert_eq!(vec![r#""ann""#, r#""bo""#], stdout(&out));
}

#[test]
fn opening_a_missing_file_without_create_fails() {
    let (_dir, _, db) = scratch("missing");
    let out = output_of(&db, "from u in users select u.name");
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        "DB: the file does not exist\n",
        stderr(&out).replace(db.to_str().unwrap(), "DB")
    );
}

/// Contract: the shell names the part of a server's address that is wrong and quotes none of it,
/// since a password can stand in any.
#[test]
fn a_wrong_server_address_is_refused_by_its_part_without_quoting_it() {
    for (address, why) in [
        (
            "adt://web:hunter2@db.internal:7433/shop",
            "the port is no number from 0 to 65535",
        ),
        ("adt://:7433", "the address names no host"),
        ("adt://[::1]hunter2", "only a port follows an IPv6 host"),
        ("adt://[::1", "an IPv6 host ends with ]"),
    ] {
        let out = adtb(
            &[address, "--role", "web", "-c", "from u in users select u"],
            "",
        );
        assert_eq!(Some(1), out.status.code(), "{out:?}");
        assert_eq!(format!("the server's address: {why}\n"), stderr(&out));
    }
}

#[test]
fn a_bad_argument_prints_the_usage() {
    let out = adtb(&["--nope"], "");
    assert_eq!(Some(2), out.status.code(), "{out:?}");
    assert_eq!(
        concat!(
            "error: unexpected argument '--nope' found\n\n",
            "  tip: to pass '--nope' as a value, use '-- --nope'\n\n",
            "Usage: adtb [OPTIONS] <FILE>\n",
            "       adtb <COMMAND>\n\n",
            "For more information, try '--help'.\n"
        ),
        stderr(&out)
    );
}

const PETS: &str = "module demo
relation pets : Pet key name
type Pet { name: Text } = Cat { lives: I64 } | Dog { good: Bool }
";

/// Returns a fresh directory holding `name.adt` with `text` for each of `files`, and the path
/// of a database file in it.
fn scratch_with(name: &str, files: &[(&str, &str)]) -> (Scratch, PathBuf) {
    let (dir, _, db) = scratch(name);
    for (name, text) in files {
        std::fs::write(dir.join(format!("{name}.adt")), text).unwrap();
    }
    (dir, db)
}

#[test]
fn a_schema_file_of_declarations_creates_a_database() {
    let (dir, db) = scratch_with("declarations", &[("pets", PETS)]);
    let schema = dir.join("pets.adt");
    create(&schema, &db);
    run(&db, r#"insert pets.Cat { name: "tom", lives: 9 }"#);
    let out = run(&db, "from p in pets select p");
    assert_eq!(vec![r#"Cat { name: "tom", lives: 9 }"#], stdout(&out));
}

#[test]
fn a_later_schema_flag_applies_the_next_migration() {
    let added = "module demo\nadd field Pet.Cat.age: I64 fill 0\n";
    let (dir, db) = scratch_with("next", &[("pets", PETS), ("age", added)]);
    let (pets, age) = (dir.join("pets.adt"), dir.join("age.adt"));
    create(&pets, &db);
    run(&db, r#"insert pets.Cat { name: "tom", lives: 9 }"#);
    let out = adtb(
        &[
            "--schema",
            pets.to_str().unwrap(),
            "--schema",
            age.to_str().unwrap(),
            db.to_str().unwrap(),
            "-c",
            "from p in pets select p",
        ],
        "",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        vec![r#"Cat { name: "tom", lives: 9, age: 0 }"#],
        stdout(&out)
    );
}

#[test]
fn a_refused_create_leaves_nothing_at_the_path() {
    let bad =
        "module demo\ntype P = { id: Key ps, n: Int }\nrelation ps : P key id generate sequence\n";
    let (dir, db) = scratch_with("refused", &[("bad", bad)]);
    let out = adtb(
        &[
            "--create",
            "--schema",
            dir.join("bad.adt").to_str().unwrap(),
            db.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert!(!db.exists(), "{db:?}");
    assert!(!dir.join("db.adt-log").exists(), "{dir:?}");
}

#[test]
fn a_refused_migration_prints_one_line_per_message() {
    let bad = "module demo\nadd module demo\nadd type P = { id: Key ps, n: Int, m: Float }\nadd relation ps : P key id generate sequence\n";
    let (dir, db) = scratch_with("messages", &[("bad", bad)]);
    let out = adtb(
        &[
            "--create",
            "--schema",
            dir.join("bad.adt").to_str().unwrap(),
            db.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        "DIR/db.adt: migration 1 is refused:\n  `add type P = { id: Key ps, n: Int, m: Float }`: no type `Int`; did you mean `I64`?\n  `add type P = { id: Key ps, n: Int, m: Float }`: no type `Float`; did you mean `F64`?\n",
        stderr(&out).replace(dir.to_str().unwrap(), "DIR")
    );
}

#[test]
fn a_schema_file_that_does_not_check_reports_where_each_error_is() {
    let bad = "module demo\ntype P = { id: Key ps, n: Int, m: Float }\nrelation ps : P key id generate sequence\n";
    let (dir, db) = scratch_with("check", &[("bad", bad)]);
    let path = dir.join("bad.adt");
    let out = adtb(
        &[
            "--create",
            "--schema",
            path.to_str().unwrap(),
            db.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    let at = path.display();
    assert_eq!(
        format!(
            "{at}: 2:27: no type `Int`; did you mean `I64`?\n{at}: 2:35: no type `Float`; did you mean `F64`?\n"
        ),
        stderr(&out)
    );
    assert!(!db.exists(), "{db:?}");
}

#[test]
fn a_schema_file_that_does_not_parse_reports_where() {
    let bad = "module demo\ntype P = { id: Key ps\nrelation ps : P key id\n";
    let (dir, db) = scratch_with("parse", &[("bad", bad)]);
    let path = dir.join("bad.adt");
    let out = adtb(
        &[
            "--create",
            "--schema",
            path.to_str().unwrap(),
            db.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        format!("{}: 3:1: expected `}}`, found `relation`\n", path.display()),
        stderr(&out)
    );
    assert!(!db.exists(), "{db:?}");
}

#[test]
fn an_unqualified_name_two_modules_declare_says_to_qualify_it() {
    let a = "module a\ntype X = { id: Key xs }\nrelation xs : X key id generate sequence\n";
    let b = "module b\nadd module b\nadd type X = { id: Key xs }\nadd relation xs : X key id generate sequence\n";
    let (dir, db) = scratch_with("ambiguous", &[("a", a), ("b", b)]);
    let out = adtb(
        &[
            "--create",
            "--schema",
            dir.join("a.adt").to_str().unwrap(),
            "--schema",
            dir.join("b.adt").to_str().unwrap(),
            db.to_str().unwrap(),
            "-c",
            "from x in xs select x",
        ],
        "",
    );
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        "`xs` is declared in modules `a` and `b`; qualify it\n",
        stderr(&out)
    );
    run(&db, "from x in a::xs select x");
}

#[test]
fn help_prints_the_flags() {
    let out = adtb(&["--help"], "");
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8(out.stdout).unwrap();
    assert!(help.contains("Usage: adtb [OPTIONS] <FILE>"), "{help}");
    assert!(help.contains("--schema <FILE>"), "{help}");
}

#[test]
fn backslash_help_lists_the_commands() {
    let (_dir, schema, db) = scratch("help");
    create(&schema, &db);
    let out = adtb(&[db.to_str().unwrap()], "\\help\n");
    assert!(out.status.success(), "{out:?}");
    let help = stdout(&out);
    for command in ["\\begin", "\\commit", "\\rollback", "\\help", "\\q"] {
        assert!(
            help.iter().any(|l| l.starts_with(command)),
            "{command} in {help:?}"
        );
    }
}

#[test]
fn verify_of_a_sound_file_prints_nothing_and_succeeds() {
    let (_dir, schema, db) = scratch("verify");
    create(&schema, &db);
    seed(&db);
    let out = adtb(&["verify", db.to_str().unwrap()], "");
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).is_empty(), "{out:?}");
}

#[test]
fn verify_exits_1_on_a_finding_and_2_when_the_file_refuses_open() {
    let (_dir, schema, db) = scratch("verify-damage");
    create(&schema, &db);
    seed(&db);
    let sound = std::fs::read(&db).unwrap();
    let log = PathBuf::from(format!("{}-log", db.display()));
    let segments: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&log)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let restore_log = || {
        for (path, bytes) in &segments {
            std::fs::write(path, bytes).unwrap();
        }
    };
    let last = sound.len() / 8192 - 1;
    let mut flipped = sound.clone();
    flipped[last * 8192 + 300] ^= 0x10;
    std::fs::write(&db, &flipped).unwrap();
    restore_log();
    let out = adtb(&["verify", db.to_str().unwrap()], "");
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert!(
        stdout(&out).iter().any(|r| r.starts_with("Checksum")),
        "{out:?}"
    );
    for copy in 0..2 {
        let mut flipped = sound.clone();
        flipped[copy * 8192 + 300] ^= 0x10;
        std::fs::write(&db, &flipped).unwrap();
        restore_log();
        let out = adtb(&["verify", db.to_str().unwrap()], "");
        let named = format!("where: \"page {copy} fails its checksum\"");
        assert!(stdout(&out).iter().any(|r| r.contains(&named)), "{out:?}");
        let out = adtb(&["verify", db.to_str().unwrap()], "");
        assert!(stdout(&out).is_empty(), "the first run wrote it: {out:?}");
    }
    std::fs::write(&db, &sound).unwrap();
    restore_log();
    let (path, bytes) = segments.iter().max().expect("a log has a segment");
    let base = path.file_name().unwrap().to_str().unwrap();
    let end = u64::from_str_radix(base, 16).unwrap() + bytes.len() as u64 + 512;
    std::fs::write(path, [&bytes[..], &[0; 512]].concat()).unwrap();
    let out = adtb(&["verify", db.to_str().unwrap()], "");
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    let named = format!("the log segment file that ends at LSN {end} is not of the segment size");
    assert!(stdout(&out).iter().any(|r| r.contains(&named)), "{out:?}");
    restore_log();
    let mut flipped = sound;
    flipped[..2 * 8192].fill(0x5a);
    std::fs::write(&db, &flipped).unwrap();
    let out = adtb(&["verify", db.to_str().unwrap()], "");
    assert_eq!(Some(2), out.status.code(), "{out:?}");
    assert_eq!(
        "DB: the file is corrupt: neither copy of the file header verifies\n",
        stderr(&out).replace(db.to_str().unwrap(), "DB")
    );
}

#[test]
fn verify_exits_2_while_another_process_holds_the_file() {
    let (_dir, schema, db) = scratch("verify-held");
    create(&schema, &db);
    let mut holder = std::process::Command::new(env!("CARGO_BIN_EXE_adtb"))
        .arg(db.to_str().unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the shell starts");
    let mut input = holder.stdin.take().expect("a piped stdin");
    input.write_all(b"count(u for u in users)\n\n").unwrap();
    input.flush().unwrap();
    let mut first = [0u8; 1];
    holder
        .stdout
        .take()
        .expect("a piped stdout")
        .read_exact(&mut first)
        .expect("the holder has opened the file");
    let out = adtb(&["verify", db.to_str().unwrap()], "");
    drop(input);
    holder.wait().unwrap();
    assert_eq!(Some(2), out.status.code(), "{out:?}");
    assert_eq!(
        "DB: the file is locked by another process\n",
        stderr(&out).replace(db.to_str().unwrap(), "DB")
    );
}

#[test]
fn verify_of_a_missing_file_exits_2_and_says_why() {
    let (_dir, _, db) = scratch("verify-missing");
    let out = adtb(&["verify", db.to_str().unwrap()], "");
    assert_eq!(Some(2), out.status.code(), "{out:?}");
    assert_eq!(
        "DB: the file does not exist\n",
        stderr(&out).replace(db.to_str().unwrap(), "DB")
    );
}

#[test]
fn backup_restore_and_verify_of_a_backup_exit_as_documented() {
    let (_dir, schema, file) = scratch("backup_tool");
    create(&schema, &file);
    seed(&file);
    let dir = file.parent().unwrap();
    let (target, copy) = (dir.join("nested/bk"), dir.join("copy.adt"));
    let target_arg = target.to_str().unwrap();
    let copy_arg = copy.to_str().unwrap();
    let schema_arg = schema.to_str().unwrap();
    let file_arg = file.to_str().unwrap();
    let ran = adtb(
        &["backup", file_arg, target_arg, "--schema", schema_arg],
        "",
    );
    assert_eq!(Some(0), ran.status.code(), "{ran:?}");
    let again = adtb(
        &["backup", file_arg, target_arg, "--schema", schema_arg],
        "",
    );
    assert_eq!(Some(2), again.status.code(), "{again:?}");
    let proved = adtb(&["verify", target_arg, "--schema", schema_arg], "");
    assert_eq!(Some(0), proved.status.code(), "{proved:?}");
    assert!(target.join("proof").exists());
    let at_point = adtb(
        &["restore", target_arg, copy_arg, "--before-version", "1"],
        "",
    );
    assert_eq!(Some(2), at_point.status.code(), "{at_point:?}");
    let restored = adtb(&["restore", target_arg, copy_arg], "");
    assert_eq!(Some(0), restored.status.code(), "{restored:?}");
    let over = adtb(&["restore", target_arg, copy_arg], "");
    assert_eq!(Some(2), over.status.code(), "{over:?}");
    let clean = adtb(&["verify", copy_arg, "--schema", schema_arg], "");
    assert_eq!(Some(0), clean.status.code(), "{clean:?}");
    let pages = target.join("pages");
    let part = std::fs::read_dir(&pages)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[5000] ^= 1;
    std::fs::write(&part, bytes).unwrap();
    let damaged = adtb(&["verify", target_arg, "--schema", schema_arg], "");
    assert_eq!(Some(2), damaged.status.code(), "{damaged:?}");
    assert!(
        String::from_utf8_lossy(&damaged.stderr).contains("pages/"),
        "{damaged:?}"
    );
}

#[test]
fn a_subcommand_refuses_a_path_nfc_changes_before_it_opens_a_file() {
    let (_dir, schema, file) = scratch("decomposed");
    create(&schema, &file);
    let dir = file.parent().unwrap();
    let decomposed = dir.join("cafe\u{301}");
    std::fs::create_dir(&decomposed).unwrap();
    std::fs::write(decomposed.join("notes.adt"), "").unwrap();
    let before = tree(dir);
    let (db, missing) = (file.to_str().unwrap(), dir.join("missing"));
    let key = ["--encrypt-with", missing.to_str().unwrap()];
    let cases: [(&[&str], &str, &[&str]); 5] = [
        (&["backup", db], "new", &["--verify"]),
        (&["dump", db], "new", &key),
        (&["migrate", db], "notes.adt", &[]),
        (&["register", db], "notes.adt", &[]),
        (
            &["audit", "archive", db, "--through", "1", "--to"],
            "new",
            &[],
        ),
    ];
    for (command, name, flags) in cases {
        let path = decomposed.join(name);
        let path = path.to_str().unwrap();
        let ran = adtb(&[command, &[path], flags].concat(), "");
        let why = "the path is not in Unicode NFC, the form a text of the language is read in";
        assert_eq!(
            format!("{}: {why}\n", std::path::absolute(path).unwrap().display()),
            stderr(&ran)
        );
        assert_eq!(Some(2), ran.status.code(), "{command:?}: {ran:?}");
        assert_eq!(before, tree(dir), "{command:?}");
    }
}

#[test]
fn dump_and_restore_of_a_dump_exit_as_documented_and_keep_the_rows() {
    let (_dir, schema, file) = scratch("dump_tool");
    create(&schema, &file);
    seed(&file);
    let dir = file.parent().unwrap();
    let (target, copy) = (dir.join("nested/dump"), dir.join("copy.adt"));
    let args = [file.to_str().unwrap(), target.to_str().unwrap()];
    let schema_arg = schema.to_str().unwrap();
    let ran = adtb(&["dump", args[0], args[1], "--schema", schema_arg], "");
    assert_eq!(Some(0), ran.status.code(), "{ran:?}");
    let again = adtb(&["dump", args[0], args[1], "--schema", schema_arg], "");
    assert_eq!(Some(2), again.status.code(), "{again:?}");
    let restored = adtb(&["restore", args[1], copy.to_str().unwrap()], "");
    assert_eq!(Some(0), restored.status.code(), "{restored:?}");
    assert_eq!(stdout(&run(&file, SIGN_INS)), stdout(&run(&copy, SIGN_INS)));
    assert_eq!(3, stdout(&run(&copy, SIGN_INS)).len());
}

#[test]
fn a_dump_encrypted_from_a_passphrase_file_restores_from_standard_input() {
    let (_dir, schema, file) = scratch("dump_encrypted");
    create(&schema, &file);
    seed(&file);
    let dir = file.parent().unwrap();
    std::fs::write(dir.join("key"), "s3\ncafe\u{301}\n").unwrap();
    let at = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let (db, schema) = (at("db.adt"), at("schema.adt"));
    let dump = ["dump", &db, &at("dump"), "--encrypt-with", &at("key")];
    let ran = adtb(&[&dump[..], &["--schema", &schema]].concat(), "");
    assert_eq!(Some(0), ran.status.code(), "{ran:?}");
    let refused = adtb(&["restore", &at("dump"), &at("plain.adt")], "");
    assert_eq!(Some(2), refused.status.code(), "{refused:?}");
    let encrypted = "the dump is encrypted: its restore needs a passphrase";
    assert_eq!(format!("{}: {encrypted}\n", at("dump")), stderr(&refused));
    assert!(!dir.join("plain.adt").exists());
    let restore = [
        "restore",
        &at("dump"),
        &at("copy.adt"),
        "--decrypt-with",
        "-",
    ];
    let wrong = adtb(&restore, "s3\ncafe\n");
    assert_eq!(Some(2), wrong.status.code(), "{wrong:?}");
    let damaged = "the dump's part `manifest` is damaged";
    assert_eq!(format!("{}: {damaged}\n", at("dump")), stderr(&wrong));
    assert!(!dir.join("copy.adt").exists());
    let restored = adtb(&restore, "s3\ncafe\u{301}\n");
    assert_eq!(Some(0), restored.status.code(), "{restored:?}");
    let rows = stdout(&run(&dir.join("copy.adt"), SIGN_INS));
    assert_eq!(stdout(&run(&file, SIGN_INS)), rows);
    assert_eq!(3, rows.len());
}

#[test]
fn a_passphrase_that_cannot_be_read_or_is_empty_is_refused_before_anything_is_written() {
    let (_dir, schema, file) = scratch("dump_passphrase");
    create(&schema, &file);
    let dir = file.parent().unwrap();
    let at = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    std::fs::write(at("empty"), "").unwrap();
    std::fs::write(at("newline"), "\n").unwrap();
    std::fs::write(at("latin1"), b"caf\xe9").unwrap();
    let (empty, none) = (
        "the passphrase is empty",
        "No such file or directory (os error 2)",
    );
    let cases = [
        ("dump", at("empty"), "", empty),
        ("dump", at("newline"), "", empty),
        ("dump", "-".to_owned(), "", empty),
        ("dump", "-".to_owned(), "\n", empty),
        ("dump", at("none"), "", none),
        ("dump", at("."), "", "Is a directory (os error 21)"),
        ("dump", at("latin1"), "", "the passphrase is not UTF-8 text"),
        ("restore", "-".to_owned(), "", empty),
        ("restore", at("none"), "", none),
    ];
    for (tool, path, stdin, cause) in cases {
        let flag = if tool == "dump" {
            "--encrypt-with"
        } else {
            "--decrypt-with"
        };
        let ran = adtb(&[tool, &at("db.adt"), &at("out"), flag, &path], stdin);
        assert_eq!(
            Some(2),
            ran.status.code(),
            "{tool} {path} {stdin:?}: {ran:?}"
        );
        assert_eq!(format!("{flag} {path}: {cause}\n"), stderr(&ran));
        assert!(!dir.join("out").exists(), "{tool} {path}");
    }
}

#[test]
fn the_old_passphrase_flags_are_rejected_by_the_parser() {
    for (tool, flag) in [("dump", "--encrypt"), ("restore", "--decrypt")] {
        let ran = adtb(&[tool, "a", "b", flag, "s3cret"], "");
        assert_eq!(Some(2), ran.status.code(), "{ran:?}");
        let unexpected = format!("error: unexpected argument '{flag}' found");
        assert_eq!(Some(unexpected.as_str()), stderr(&ran).lines().next());
    }
}

#[test]
fn restore_reads_a_relative_source_from_the_working_directory() {
    let (_dir, schema, file) = scratch("restore_relative");
    let dir = file.parent().unwrap().to_owned();
    create(&schema, &file);
    seed(&file);
    let back_up = |from: &Path, to: &Path| {
        let args = [
            "backup",
            from.to_str().unwrap(),
            to.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ];
        let ran = adtb(&args, "");
        assert_eq!(Some(0), ran.status.code(), "{ran:?}");
    };
    back_up(&file, &dir.join("bk"));
    let empty = dir.join("empty.adt");
    create(&schema, &empty);
    back_up(&empty, &dir.join("out/bk"));
    let restored = std::process::Command::new(env!("CARGO_BIN_EXE_adtb"))
        .args(["restore", "bk", "out/new.adt"])
        .current_dir(&dir)
        .output()
        .expect("the shell starts");
    assert_eq!(Some(0), restored.status.code(), "{restored:?}");
    let names = run(&dir.join("out/new.adt"), "from u in users select u.name");
    assert_eq!(2, stdout(&names).len(), "{names:?}");
}

#[test]
fn restore_prints_the_listed_damage_and_exits_zero() {
    let (_dir, schema, file) = scratch("restore_damage");
    let dir = file.parent().unwrap().to_owned();
    create(&schema, &file);
    seed(&file);
    let target = dir.join("bk");
    let args = [
        "backup",
        file.to_str().unwrap(),
        target.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
    ];
    let ran = adtb(&args, "");
    assert_eq!(Some(0), ran.status.code(), "{ran:?}");
    let at = target.join("manifest");
    let text = String::from_utf8(std::fs::read(&at).unwrap()).unwrap();
    let body = text
        .trim_end_matches('\0')
        .rsplit_once("checksum ")
        .unwrap()
        .0;
    let body = format!("{body}damaged 3\n");
    let sealed = format!(
        "{body}checksum {}\n",
        adtb_store::storage::manifest_hash(&body)
    );
    let mut bytes = sealed.into_bytes();
    bytes.resize(bytes.len().next_multiple_of(4096), 0);
    std::fs::write(&at, bytes).unwrap();
    let copy = dir.join("copy.adt");
    let out = adtb(
        &["restore", target.to_str().unwrap(), copy.to_str().unwrap()],
        "",
    );
    assert_eq!(Some(0), out.status.code(), "{out:?}");
    assert_eq!(vec!["page 3 was copied damaged".to_owned()], stdout(&out));
}

#[test]
fn restore_to_the_backups_end_position_succeeds() {
    let (_dir, schema, file) = scratch("restore_end");
    let dir = file.parent().unwrap().to_owned();
    create(&schema, &file);
    seed(&file);
    let target = dir.join("bk");
    let args = [
        "backup",
        file.to_str().unwrap(),
        target.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
    ];
    let ran = adtb(&args, "");
    assert_eq!(Some(0), ran.status.code(), "{ran:?}");
    let text = String::from_utf8(std::fs::read(target.join("manifest")).unwrap()).unwrap();
    let end = text
        .lines()
        .find_map(|l| l.strip_prefix("end "))
        .unwrap()
        .to_owned();
    let copy = dir.join("copy.adt");
    let out = adtb(
        &[
            "restore",
            target.to_str().unwrap(),
            copy.to_str().unwrap(),
            "--to-position",
            &end,
        ],
        "",
    );
    assert_eq!(Some(0), out.status.code(), "{out:?}");
}

#[test]
fn compact_refuses_a_target_on_another_file_system_and_a_file_another_process_holds() {
    let (_dir, schema, file) = scratch("compact_refused");
    create(&schema, &file);
    let file_arg = file.to_str().unwrap();
    let elsewhere = adtb(&["compact", file_arg, "--into", "/proc/copy.adt"], "");
    assert_eq!(Some(2), elsewhere.status.code(), "{elsewhere:?}");
    assert_eq!(
        "DB: the compaction target `/proc/copy.adt` is on another file system than the database\n",
        stderr(&elsewhere).replace(file_arg, "DB")
    );
    let mut holder = std::process::Command::new(env!("CARGO_BIN_EXE_adtb"))
        .arg(file_arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the shell starts");
    let mut input = holder.stdin.take().expect("a piped stdin");
    input.write_all(b"count(u for u in users)\n\n").unwrap();
    input.flush().unwrap();
    let mut first = [0u8; 1];
    holder
        .stdout
        .take()
        .expect("a piped stdout")
        .read_exact(&mut first)
        .expect("the holder has opened the file");
    let copy = file.parent().unwrap().join("copy.adt");
    let held = adtb(&["compact", file_arg, "--into", copy.to_str().unwrap()], "");
    drop(input);
    holder.wait().unwrap();
    assert_eq!(Some(2), held.status.code(), "{held:?}");
    assert_eq!(
        "DB: the file is locked by another process\n",
        stderr(&held).replace(file_arg, "DB")
    );
    assert!(
        !copy.exists(),
        "a refused compaction wrote {}",
        copy.display()
    );
}

#[test]
fn register_runs_the_command_on_the_file_and_prints_the_bundles_row() {
    let (dir, schema, file) = scratch("register");
    create(&schema, &file);
    let hash = run(&file, "from m in catalog::migrations select m.hash");
    let hash = stdout(&hash);
    let [hash] = hash.as_slice() else {
        panic!("one migration: {hash:?}");
    };
    let bundle = dir.join("web.adb");
    std::fs::write(
        &bundle,
        format!(
            "bundle web-1.0 pins 1 ({}) edition \"2026-10\"\nimport test\nquery names () -> Set Text = from u in users select u.name\n",
            hash.trim_start_matches("0x")
        ),
    )
    .unwrap();
    let out = adtb(
        &["register", file.to_str().unwrap(), bundle.to_str().unwrap()],
        "",
    );
    assert_eq!(Some(0), out.status.code(), "{out:?}");
    let printed = stdout(&out);
    let [row] = printed.as_slice() else {
        panic!("one row: {out:?}");
    };
    let (head, tail) = row
        .split_once(", renewed: ")
        .expect("the row states when it was renewed");
    assert_eq!(
        format!(
            "Bundle {{ id: bundles.key(1), name: \"web-1.0\", family: \"web\", owner: \"owner\", pins: migrations.key(1), hash: {hash}, edition: \"2026-10\", catalog: None, hides_new: False, lease: None"
        ),
        head
    );
    assert_eq!(
        Some("priority: Regular, memory_share: None, workers: None, state: Active }"),
        tail.split_once(", ").map(|(_, after)| after)
    );
    let names = run(&file, "from b in catalog::bundles select b.name");
    assert_eq!(vec![r#""web-1.0""#], stdout(&names));
}

#[test]
fn register_refuses_a_file_that_is_not_a_bundle() {
    let (_dir, schema, file) = scratch("register_refused");
    create(&schema, &file);
    let out = adtb(
        &["register", file.to_str().unwrap(), schema.to_str().unwrap()],
        "",
    );
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        "BUNDLE: expected `bundle`, found `module`\n",
        stderr(&out).replace(schema.to_str().unwrap(), "BUNDLE")
    );
    let names = run(&file, "count(b for b in catalog::bundles)");
    assert_eq!(vec!["0"], stdout(&names));
}

#[test]
fn migrate_runs_the_command_and_prints_a_row_per_version_produced() {
    let (dir, schema, file) = scratch("migrate");
    create(&schema, &file);
    let notes = dir.join("0002-notes.adt");
    std::fs::write(
        &notes,
        "module test\nadd type Note = { id: Key notes, body: Text }\nadd relation notes : Note key id generate sequence\n",
    )
    .unwrap();
    let gap = dir.join("0003-gap.adt");
    std::fs::write(&gap, "module test\nadd type Tag = { name: Text }\n").unwrap();
    let file_arg = file.to_str().unwrap();
    let refused = adtb(&["migrate", file_arg, gap.to_str().unwrap()], "");
    assert_eq!(Some(1), refused.status.code(), "{refused:?}");
    assert_eq!(
        "the first migration of the set above version 1 is 3, not 2\n",
        stderr(&refused)
    );
    let out = adtb(&["migrate", file_arg, notes.to_str().unwrap()], "");
    assert_eq!(Some(0), out.status.code(), "{out:?}");
    let applied = run(
        &file,
        "from m in catalog::migrations where m.version == catalog::migrations.key(2) select m.applied",
    );
    let [applied] = stdout(&applied).try_into().expect("one instant");
    let text = r"module test\nadd type Note = { id: Key notes, body: Text }\nadd relation notes : Note key id generate sequence\n";
    assert_eq!(
        vec![format!(
            "Migration {{ version: migrations.key(2), hash: 0x9e15e61d8a023dbc11d734458c7c1e0a453e2b0d20ec76a38693bf22d1105bc9, text: \"{text}\", applied: {applied} }}"
        )],
        stdout(&out)
    );
    let versions = run(&file, "count(m for m in catalog::migrations)");
    assert_eq!(vec!["2"], stdout(&versions));
    run(&file, r#"insert notes { body: "kept" }"#);
}

/// Returns the `seq` and the digest, in lowercase hex, of each `Export` row of `db`.
fn exports(db: &Path) -> Vec<(i64, String)> {
    let out = run(
        db,
        "from a in catalog::audit.Export select { digest: a.digest, seq: a.seq }",
    );
    (stdout(&out).iter())
        .map(|row| {
            let (digest, seq) = (row.strip_prefix("{ digest: 0x"))
                .and_then(|r| r.strip_suffix(") }"))
                .and_then(|r| r.split_once(", seq: audit.key("))
                .unwrap_or_else(|| panic!("an `Export` row prints as written: {row}"));
            (seq.parse().unwrap(), digest.to_owned())
        })
        .collect()
}

/// Returns the head digest a line of `adtb ledger digest` states, as security.md lays out a
/// `digest`: the block number, the epoch and the LSN as eight little-endian bytes each, then the
/// hash, in lowercase hex.
fn stated_digest(line: &str) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    let ["block", n, "", "position", at, "", hash] = words.as_slice() else {
        panic!("`block N  position E/L  HASH`: {line}");
    };
    let (epoch, lsn) = at.split_once('/').unwrap();
    let le = |n: &str| -> String {
        let n: u64 = n.parse().unwrap();
        n.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect()
    };
    assert_eq!(64, hash.len(), "a hash is 32 bytes: {line}");
    format!("{}{}{}{hash}", le(n), le(epoch), le(lsn))
}

/// Contract: `adtb ledger digest` prints the head digest it exports and records in an `Export`
/// row, and `adtb audit archive` archives through a row of an exported block and refuses one
/// past it, naming the export, with exit status 1.
#[test]
fn ledger_digest_records_what_it_prints_and_audit_archive_reaches_only_that_far() {
    let (dir, schema, db) = scratch("ledger-digest");
    create(&schema, &db);
    let digest = || {
        let out = adtb(&["ledger", "digest", db.to_str().unwrap()], "");
        assert!(out.status.success(), "{out:?}");
        let lines = stdout(&out);
        let [line] = lines.as_slice() else {
            panic!("one line: {out:?}")
        };
        stated_digest(line)
    };
    let first = digest();
    let [(seq, recorded)] = exports(&db).try_into().unwrap();
    assert_eq!(first, recorded, "the export records the digest it printed");
    let path = dir.join("a.txt");
    let archive = |n: i64| {
        let through = n.to_string();
        let args = [
            "audit",
            "archive",
            db.to_str().unwrap(),
            "--through",
            &through,
            "--to",
        ];
        adtb(&[&args[..], &[path.to_str().unwrap()]].concat(), "")
    };
    let out = archive(seq);
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    let block = u64::from_le_bytes(hex_bytes(&first[..16]).try_into().unwrap());
    assert_eq!(
        format!(
            "row {seq} of catalog::audit lies in block {}, past block {block}, whose digest the \
             last export, row {seq} of catalog::audit, holds\n",
            block + 1
        ),
        stderr(&out)
    );
    let second = digest();
    let out = archive(seq);
    assert!(out.status.success(), "{out:?}");
    let exported = exports(&db);
    assert_eq!(second, exported[exported.len() - 1].1);
    assert!(path.exists(), "the archive is written");
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// Contract: `adtb ledger verify` prints how many rows lie past the digest's block, here those the
/// commands after it wrote, and no finding, and exits 0 against the digest `adtb ledger digest`
/// printed, with the archive `adtb audit archive` wrote and, for a digest printed after the
/// archive, without it; it prints the finding and exits 1 against an edited digest or, without the
/// archive, one printed before it, and exits 2 naming a digest file it cannot read.
#[test]
fn ledger_verify_exits_0_on_the_exported_digest_1_on_an_edited_one_and_2_on_none() {
    let (dir, schema, db) = scratch("ledger-verify");
    create(&schema, &db);
    let file = db.to_str().unwrap();
    let digest = || {
        let out = adtb(&["ledger", "digest", file], "");
        assert!(out.status.success(), "{out:?}");
        stdout(&out).concat()
    };
    let verify = |line: &str, archives: &[&Path]| {
        let path = dir.join("digest.txt");
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let mut args = vec!["ledger", "verify", file, "--digest", path.to_str().unwrap()];
        for a in archives {
            args.extend(["--archive", a.to_str().unwrap()]);
        }
        adtb(&args, "")
    };
    let unvouched = |line: &str, rows: &str| {
        let block = line.split(' ').nth(1).unwrap();
        let state = if rows.starts_with("1 ") {
            "it states"
        } else {
            "they state"
        };
        format!(
            "{rows} past block {block}, the digest's: the digest does not vouch for what {state}"
        )
    };
    let first = digest();
    let out = verify(&first, &[]);
    assert_eq!(
        (Some(0), vec![unvouched(&first, "1 row lies in an entry")]),
        (out.status.code(), stdout(&out)),
        "{out:?}"
    );
    let [(seq, _)] = exports(&db).try_into().unwrap();
    let second = digest();
    let archive = dir.join("a.txt");
    let through = seq.to_string();
    let args = ["audit", "archive", file, "--through", &through, "--to"];
    let out = adtb(&[&args[..], &[archive.to_str().unwrap()]].concat(), "");
    assert!(out.status.success(), "{out:?}");
    let removed = second.split(' ').nth(1).unwrap();
    let out = verify(&second, &[]);
    assert_eq!(
        (
            Some(1),
            vec![
                format!(
                    "blocks 0 to {removed}: they are gone, and only a `Truncate` row past the block of the \
                 digest given accounts for that, so the digest does not cover the archive: give \
                 the archives, or a digest exported after it"
                ),
                unvouched(&second, "2 rows lie in entries")
            ]
        ),
        (out.status.code(), stdout(&out)),
        "{out:?}"
    );
    let third = digest();
    let archives = [archive.as_path()];
    for (line, archives, rows) in [
        (&second, &archives[..], "3 rows lie in entries"),
        (&third, &archives[..], "1 row lies in an entry"),
        (&third, &[], "1 row lies in an entry"),
    ] {
        let out = verify(line, archives);
        assert_eq!(
            (Some(0), vec![unvouched(line, rows)]),
            (out.status.code(), stdout(&out)),
            "{out:?}"
        );
    }
    let (kept, last) = third.split_at(third.len() - 1);
    let edited = format!("{kept}{}", if last == "0" { "1" } else { "0" });
    let block = edited.split(' ').nth(1).unwrap();
    let out = verify(&edited, &[]);
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    assert_eq!(
        vec![
            format!("block {block}: its digest differs from the digest given"),
            unvouched(&edited, "1 row lies in an entry"),
        ],
        stdout(&out)
    );
    let none = dir.join("none.txt");
    let args = ["ledger", "verify", file, "--digest", none.to_str().unwrap()];
    let out = adtb(&args, "");
    assert_eq!(Some(2), out.status.code(), "{out:?}");
    assert_eq!(
        format!(
            "{}: No such file or directory (os error 2)\n",
            none.display()
        ),
        stderr(&out)
    );
}

/// Returns the bytes of every file under `dir`, by path.
fn tree(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(tree(&path));
        } else {
            out.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    out
}

/// Set the permissions of `db`, its log directory and each segment in it: `file` for the files
/// and `dir` for the directory.
fn permit(db: &Path, file: u32, dir: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let set = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let log = PathBuf::from(format!("{}-log", db.display()));
    set(&log, 0o755);
    for entry in std::fs::read_dir(&log).unwrap() {
        set(&entry.unwrap().path(), file);
    }
    set(&log, dir);
    set(db, file);
}

/// Contract: `adtb ledger verify` runs on a file its user may only read and changes no byte of
/// the file or its log, whether it finds something or not; on a file that needs recovery it exits
/// 2 naming the command that recovers it, and answers once that command ran.
#[test]
fn ledger_verify_reads_a_read_only_file_and_refuses_one_that_needs_recovery() {
    let (dir, schema, db) = scratch("ledger-read-only");
    create(&schema, &db);
    let out = adtb(&["ledger", "digest", db.to_str().unwrap()], "");
    assert!(out.status.success(), "{out:?}");
    let line = stdout(&out).concat();
    let (kept, last) = line.split_at(line.len() - 1);
    let edited = format!("{kept}{}", if last == "0" { "1" } else { "0" });
    let (good, bad) = (dir.join("good.txt"), dir.join("bad.txt"));
    std::fs::write(&good, line).unwrap();
    std::fs::write(&bad, edited).unwrap();
    let verify = |db: &Path, digest: &Path| {
        let (db, digest) = (db.to_str().unwrap(), digest.to_str().unwrap());
        adtb(&["ledger", "verify", db, "--digest", digest], "")
    };

    permit(&db, 0o444, 0o555);
    let before = tree(&dir);
    for (digest, status) in [(&good, 0), (&bad, 1)] {
        let out = verify(&db, digest);
        assert_eq!(Some(status), out.status.code(), "{out:?}");
        assert!(before == tree(&dir), "status {status}: a file changed");
    }
    permit(&db, 0o644, 0o755);

    let torn = dir.join("torn.adt");
    let options = adtb::OpenOptions::default();
    let open = adtb::open(&db, &adtb::Log::default(), &options).unwrap();
    open.query_text(
        r#"insert users { name: "cy" }"#,
        &[],
        &adtb::CallOptions::default(),
    )
    .unwrap();
    std::fs::copy(&db, &torn).unwrap();
    let logs = |db: &Path| PathBuf::from(format!("{}-log", db.display()));
    std::fs::create_dir(logs(&torn)).unwrap();
    for entry in std::fs::read_dir(logs(&db)).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), logs(&torn).join(entry.file_name())).unwrap();
    }
    open.close().unwrap();
    let before = tree(&dir);
    let out = verify(&torn, &good);
    assert_eq!(Some(2), out.status.code(), "{out:?}");
    let at = torn.display();
    assert_eq!(
        format!(
            "{at}: the file needs recovery, which writes it; run `adtb {at} -c 1` to recover it, \
             then verify again\n"
        ),
        stderr(&out)
    );
    assert!(before == tree(&dir), "the refused verify changed a file");
    run(&torn, "1");
    let out = verify(&torn, &good);
    assert_eq!(Some(0), out.status.code(), "{out:?}");
}

/// Returns the migration log directory and the bundle file `shop-1.0` of the code generator's
/// shop fixture, which pins version 3 with that version's hash.
fn shop() -> (PathBuf, PathBuf) {
    let at = Path::new(env!("CARGO_MANIFEST_DIR")).join("../adtb-codegen-tests/fixtures/shop");
    (at.join("log"), at.join("shop-1.0.adb"))
}

const SHOP_HASH: &str = "22906797ba63eccd8495de3d1dc2122e8b2a406b98e10522994f222b14bb572b";

#[test]
fn describe_refuses_a_bundle_pinning_a_hash_its_log_does_not_give_and_writes_nothing() {
    let dir = Scratch::new("shell", "describe-hash");
    let (log, bundle) = shop();
    let text = std::fs::read_to_string(&bundle).unwrap();
    let stated = format!("3{}", &SHOP_HASH[1..]);
    let pinned = text.replacen(SHOP_HASH, &stated, 1);
    assert_ne!(text, pinned, "the fixture pins version 3 with {SHOP_HASH}");
    let wrong = dir.join("shop-1.0.adb");
    std::fs::write(&wrong, pinned).unwrap();
    let to = dir.join("shop.json");
    let out = adtb(
        &[
            "describe",
            "--log",
            log.to_str().unwrap(),
            wrong.to_str().unwrap(),
            "--out",
            to.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(Some(2), out.status.code(), "{out:?}");
    assert_eq!(
        format!(
            "{}: the bundle pins version 3 with hash {stated}, and the log gives {SHOP_HASH}\n",
            wrong.display()
        ),
        stderr(&out)
    );
    assert!(!to.exists(), "a refused bundle writes no descriptor");
}
