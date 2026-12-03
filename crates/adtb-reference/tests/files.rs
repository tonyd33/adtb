//! File scans of CSV and NDJSON files, loads from them, and ad hoc texts with temp relations,
//! driven through the front end.

use adtb_reference::{Abort, Rejection, Value};
use adtb_testkit::fixture::*;

const SCHEMA: &str = r"
type User = { id: Key users, name: Text }
relation users : User key id generate sequence
type Via = Email { addr: Text } | Phone { num: Text }
type Level = Low | High
type Point = { x: I32, y: I32 }
type Wide = { id: I64, name: Text, nick: Option Text, owner: Key users, level: Level,
              pos: Point, via: Via, amount: Decimal 2, ratio: F64 }
type Small = { id: I64, name: Text }
type Named = { name: Text }
type Identity { id: Key identities, user: Key users } = Google { gid: Text } | Apple { sub: Text }
relation identities : Identity key id generate sequence
relation outs : Small key id
type Nick = { id: I64, nick: Option Text }
type Contact = { id: I64, via: Via }
type Leveled = { id: I64, level: Level }
type Order = { user: Key users, n: I64 }
type Kinded = { user: Key users, kind: Tag Identity, ident: Text }
type Staged = { line: I64, id: I64, name: Text }
type Measure = { x: F64 }
type Pair = { a: I64, b: I64 }
relation out_rejects : RejectedRow key (load, line)
";

fn fixture() -> Fixture {
    let mut f = Fixture::new(SCHEMA);
    f.rows(
        "users",
        r#"[User { id: users.key(1), name: "ann" }, User { id: users.key(2), name: "bo" }]"#,
    );
    f
}

fn bad_input(r: Result<Value, Abort>) -> (String, i64, String) {
    match r {
        Err(Abort::Reject(Rejection::BadInput {
            source,
            line,
            detail,
        })) => (source, line, detail),
        other => panic!("not bad input: {other:?}"),
    }
}

fn names(f: &Fixture, scan: &str) -> Value {
    f.value(&format!("from r in {scan} select r.name"))
}

// CSV

#[test]
fn a_missing_column_is_bad_input_naming_the_file_row_and_column() {
    let mut f = fixture();
    f.files.put("s.csv", "id\n1\n");
    let (source, line, detail) = bad_input(f.eval(r#"read_csv("s.csv", Small)"#));
    assert_eq!("s.csv", source);
    assert_eq!(1, line);
    assert!(detail.contains("`name`"), "{detail}");
}

#[test]
fn a_cell_that_does_not_convert_is_bad_input_naming_its_row_and_column() {
    let mut f = fixture();
    f.files.put("s.csv", "id,name\n1,ann\nx,bo\n");
    let (source, line, detail) = bad_input(f.eval(r#"read_csv("s.csv", Small)"#));
    assert_eq!(("s.csv", 2), (source.as_str(), line));
    assert!(detail.contains("`id`"), "{detail}");
}

#[test]
fn tag_columns_set_for_another_constructor_are_a_conversion_failure() {
    let mut f = fixture();
    f.files.put(
        "v.csv",
        "id,via.tag,via.Email.addr,via.Phone.num\n1,Email,a@b.example,555\n",
    );
    let (_, line, detail) = bad_input(f.eval(r#"read_csv("v.csv", Contact)"#));
    assert_eq!(1, line);
    assert!(detail.contains("via.Phone.num"), "{detail}");
}

#[test]
fn a_tag_naming_no_constructor_is_a_conversion_failure() {
    let mut f = fixture();
    f.files.put("l.csv", "id,level\n1,Middle\n");
    bad_input(f.eval(r#"read_csv("l.csv", Leveled)"#));
}

#[test]
fn quoted_cells_hold_separators_quotes_and_line_breaks() {
    let mut f = fixture();
    f.files.put(
        "q.csv",
        "id,name\r\n1,\"a,b\"\r\n2,\"say \"\"hi\"\"\"\r\n3,\"two\nlines\"\r\n",
    );
    assert_eq!(
        texts(["a,b", "say \"hi\"", "two\nlines"]),
        names(&f, r#"read_csv("q.csv", Small)"#)
    );
}

#[test]
fn a_record_with_another_number_of_fields_than_the_header_does_not_convert() {
    let mut f = fixture();
    f.files.put("s.csv", "id,name\n1,ann,extra\n");
    let (_, line, _) = bad_input(f.eval(r#"read_csv("s.csv", Small)"#));
    assert_eq!(1, line);
}

#[test]
fn records_are_numbered_without_the_blank_lines() {
    let mut f = fixture();
    f.files.put("s.csv", "id,name\n\n1,ann\n\nx,bo\n");
    let (_, line, _) = bad_input(f.eval(r#"read_csv("s.csv", Small)"#));
    assert_eq!(2, line);
}

#[test]
fn a_byte_order_mark_after_the_start_is_text() {
    let mut f = fixture();
    f.files.put("s.csv", "id,name\n1,\u{feff}ann\n");
    assert_eq!(
        texts(["\u{feff}ann"]),
        names(&f, r#"read_csv("s.csv", Small)"#)
    );
}

#[test]
fn a_glob_reads_every_file_it_matches_as_one_relation() {
    let mut f = fixture();
    f.files.put("logs/a.csv", "id,name\n1,ann\n");
    f.files.put("logs/b.csv", "id,name\n2,bo\n");
    f.files.put("logs/c.txt", "id,name\n3,cy\n");
    f.files.put("other/d.csv", "id,name\n4,dee\n");
    assert_eq!(
        texts(["ann", "bo"]),
        names(&f, r#"read_csv("logs/*.csv", Small)"#)
    );
}

#[test]
fn a_glob_numbers_records_across_its_files_in_name_order() {
    let mut f = fixture();
    f.files.put("logs/a.csv", "id,name\n1,ann\n2,bo\n");
    f.files.put("logs/b.csv", "id,name\nx,cy\n");
    let (source, line, _) = bad_input(f.eval(r#"read_csv("logs/*.csv", Small)"#));
    assert_eq!(("logs/b.csv", 3), (source.as_str(), line));
}

#[test]
fn a_glob_star_matches_an_empty_run_and_question_one_byte() {
    let mut f = fixture();
    f.files.put("ab.csv", "id,name\n1,ann\n");
    f.files.put("a.csv", "id,name\n2,bo\n");
    assert_eq!(
        texts(["ann", "bo"]),
        names(&f, r#"read_csv("a*.csv", Small)"#)
    );
    assert_eq!(texts(["ann"]), names(&f, r#"read_csv("a?.csv", Small)"#));
    assert_eq!(set([]), f.value(r#"read_csv("a?*b.csv", Small)"#));
}

#[test]
fn a_file_that_cannot_be_read_is_bad_input_naming_it() {
    let mut f = fixture();
    let (source, _, _) = bad_input(f.eval(r#"read_csv("missing.csv", Small)"#));
    assert_eq!("missing.csv", source);
    f.files.put("bin.csv", vec![b'i', b'd', 0xff, b'\n']);
    let (source, _, detail) = bad_input(f.eval(r#"read_csv("bin.csv", Small)"#));
    assert_eq!("bin.csv", source);
    assert!(detail.contains("UTF-8"), "{detail}");
}

// Loads

#[test]
fn a_load_routes_a_tag_column_onto_constructors() {
    let mut f = fixture();
    f.files
        .put("i.csv", "user,kind,ident\n1,Google,g-1\n2,Apple,a-2\n");
    f.ok(r#"insert identities from (
              from r in read_csv("i.csv", Kinded)
              select match r.kind
                | Google -> Google { user: r.user, gid: r.ident }
                | Apple  -> Apple { user: r.user, sub: r.ident })"#);
    assert_eq!(
        texts(["g-1"]),
        f.value("from g in identities.Google select g.gid")
    );
    assert_eq!(
        texts(["a-2"]),
        f.value("from a in identities.Apple select a.sub")
    );
}

// NDJSON

#[test]
fn an_ndjson_scan_reads_the_json_mapping_of_every_value() {
    let mut f = fixture();
    f.files.put(
        "w.ndjson",
        r#"{"id": "1", "name": "ann", "nick": {"Some": {"value": "a"}}, "owner": "1", "level": "High", "pos": {"x": 3, "y": 4}, "via": {"Email": {"addr": "a@b.example"}}, "amount": "12.50", "ratio": 0.5}"#,
    );
    let w = f.one(r#"from r in read_ndjson("w.ndjson", Wide) select r"#);
    assert_eq!(Some(&Value::some(text("a"))), w.field("nick"));
    assert_eq!(Some(&key(1)), w.field("owner"));
    assert_eq!(f.value("High"), w.field("level").cloned().expect("a level"));
    assert_eq!(
        f.value("Point { x: 3, y: 4 }"),
        w.field("pos").cloned().expect("a point")
    );
    assert_eq!(
        f.value(r#"Email { addr: "a@b.example" }"#),
        w.field("via").cloned().expect("a via")
    );
    assert_eq!(
        f.value("12.50"),
        w.field("amount").cloned().expect("an amount")
    );
    assert_eq!(Some(&Value::F64(0.5)), w.field("ratio"));
}

#[test]
fn a_float_reads_nan_and_the_infinities_from_strings() {
    let mut f = fixture();
    f.files.put("f.ndjson", "{\"x\": \"NaN\"}\n{\"x\": 1.5}\n");
    assert_eq!(
        int(2),
        f.value(r#"count(r for r in read_ndjson("f.ndjson", Measure))"#)
    );
}

#[test]
fn a_number_for_a_scalar_written_as_a_string_does_not_convert() {
    let mut f = fixture();
    f.files.put("s.ndjson", "{\"id\": 1, \"name\": \"ann\"}\n");
    let (_, line, detail) = bad_input(f.eval(r#"read_ndjson("s.ndjson", Small)"#));
    assert_eq!(1, line);
    assert!(detail.contains("`id`"), "{detail}");
}

#[test]
fn a_line_that_is_not_json_does_not_convert() {
    let mut f = fixture();
    f.files.put(
        "s.ndjson",
        "{\"id\": \"1\", \"name\": \"ann\"}\n{\"id\": \n",
    );
    let (source, line, _) = bad_input(f.eval(r#"read_ndjson("s.ndjson", Small)"#));
    assert_eq!(("s.ndjson", 2), (source.as_str(), line));
}

#[test]
fn json_strings_take_their_escapes() {
    let mut f = fixture();
    f.files
        .put("e.ndjson", r#"{"id": "1", "name": "a\"b\\c\né😀"}"#);
    assert_eq!(
        texts(["a\"b\\c\n\u{e9}\u{1f600}"]),
        names(&f, r#"read_ndjson("e.ndjson", Small)"#)
    );
}

// Temp relations

#[test]
fn a_temp_relation_key_is_checked() {
    let mut f = fixture();
    match f.text(
        r#"temp relation stage : Small key id
           insert stage { id: 1, name: "ann" }
           insert stage { id: 1, name: "bo" }"#,
    ) {
        Err((3, Abort::Reject(Rejection::KeyViolation { relation, .. }))) => {
            assert_eq!("stage", relation);
        }
        other => panic!("{other:?}"),
    }
}
