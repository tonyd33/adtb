use std::{fs, path::Path};

use adtb_lang::kernel::FileFormat::{self, Csv, Ndjson};
use adtb_reference::{Value, textual::print};
use adtb_sys::runtime::OpKind;
use adtb_testkit::fixture::Fixture;

use crate::beneath_tests::{Reader, scratch};
use crate::{Disk, Error, Flat, Host as _, Record, scan};

/// Returns the text of each record of the file `f` in `at`, its number, and its row printed or why
/// it has none.
fn given(
    format: FileFormat,
    at: &Path,
    host: &mut Reader,
) -> Result<Vec<(String, i64, String)>, Error> {
    let fx = Fixture::new("type W = { i: I64, t: Text, o: Option Text }\nrelation ws : W key i\n");
    let row = &fx.schema().relation(fx.rel("ws")).elem;
    let flat = Flat::of(fx.schema(), format, row).expect("the row has a form in a file");
    let mut out = Vec::new();
    let mut each = |r: Record<'_, Value>| {
        let printed = |v| print(fx.schema(), &v, row).expect("a row prints");
        let row = r.row.map_or_else(|why| why, printed);
        out.push((r.raw.into_owned(), r.line, row));
        Ok(())
    };
    let disk = Disk::confined(at, Vec::new(), Vec::new());
    scan(host, &disk, false, &flat, "f", &mut each)?
        .1
        .map(|()| out)
}

/// A record is the one written wherever in it a block of the file ends, and so is the one after a
/// quote nothing closes, for which the file is read again.
#[test]
fn a_record_laid_over_the_end_of_a_block_at_any_byte_is_read_as_written() {
    let dir = scratch("blocks");
    let mut host = Reader::new(&dir);
    let csv = [
        (
            "2,\"x\"\"\"\",y\r\n\n\r,\"\"é😀\",\"\"",
            r#"W { i: 2, t: "x\"\",y\r\n\n\r,\"é😀", o: Some { value: "" } }"#,
        ),
        ("3,,", r#"W { i: 3, t: "", o: None }"#),
        ("4,\"b,c", "byte QUOTE: a quoted cell is not closed"),
        ("5,d,e", r#"W { i: 5, t: "d", o: Some { value: "e" } }"#),
    ];
    let json = [
        (
            r#"{"i":"2","t":"x\"\",\r\n\u00e9\ud83d\ude00é😀","z":[1e5,{"q":null}],"o":{"Some":{"value":"\\"}}}"#,
            r#"W { i: 2, t: "x\"\",\r\né😀é😀", o: Some { value: "\\" } }"#,
        ),
        (
            r#"{"o":"None","i":"3","t":""}"#,
            r#"W { i: 3, t: "", o: None }"#,
        ),
    ];
    for (format, le, head, tail, wrote) in [
        (Csv, "\n", "i,t,o\n1,", ",", &csv[..]),
        (Csv, "\r\n", "i,t,o\r\n1,", ",", &csv),
        (Csv, "\r", "\u{feff}i,t,o\r1,", ",", &csv),
        (Ndjson, "\n", r#"{"i":"1","t":""#, r#""}"#, &json),
        (Ndjson, "\r\n", r#"{"i":"1","t":""#, r#""}"#, &json),
    ] {
        let texts: Vec<&str> = wrote.iter().map(|(text, _)| *text).collect();
        let over = texts.join(&le.repeat(2));
        for at in 0..=over.len() {
            let pad = "p".repeat(Reader::BLOCK - at - head.len() - tail.len() - le.len());
            let text = format!("{head}{pad}{tail}{le}{over}{}", &le[..le.len() * (at % 2)]);
            let quote = text.find("\"b,c").unwrap_or_default().to_string();
            let want = (2..).zip(wrote).map(|(line, (text, row))| {
                let row = row.replace("QUOTE", &quote);
                ((*text).to_owned(), line, row)
            });
            fs::write(dir.join("f"), &text).expect("the file is written");
            let got = given(format, &dir, &mut host).expect("the file is read");
            assert_eq!(want.collect::<Vec<_>>(), got[1..], "{format:?} {le:?} {at}");
        }
    }
    fs::remove_dir_all(&dir).expect("the scratch directory removed");
}

#[test]
fn a_file_that_changes_between_its_two_readings_fails_the_scan() {
    let dir = scratch("changes");
    let mut host = Reader::new(&dir);
    let file = dir.join("f");
    fs::write(&file, "i,t,o\n1,a,\n2,\"b\n").expect("the file is written");
    let change = move || fs::write(file, "i,t,o\n9,a,\n2,\"b\n").expect("the file is rewritten");
    host.1 = Some((OpKind::Read, Box::new(change)));
    let changed = Err(Error::Changed("f".to_owned()));
    assert_eq!(changed, given(Csv, &dir, &mut host));
    fs::remove_dir_all(&dir).expect("the scratch directory removed");
}
