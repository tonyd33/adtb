use adtb_lang::ids::engine_ctor as k;

use crate::catalog::{self, engine_schema};
use crate::exec::Val;
use crate::write::request_marks::Marks;
use crate::write::{EngineRow, Rot};

use super::{REQUEST, marks};

/// A stored row of `catalog::requests` whose client, number or reply is not of its type, or that
/// is no row of its constructor, is rot naming the relation.
#[test]
fn a_request_row_not_of_its_type_is_rot() {
    let schema = engine_schema();
    let request = EngineRow::new(&schema, k::REQUEST, REQUEST).unwrap();
    let good = [
        Val::Bytes([7; 16].into()),
        Val::Int(4),
        Val::Bytes([8; 32].into()),
        Val::ctor(0, vec![Val::Int(2), Val::Int(4096)]),
        Val::Int(3),
        Val::Int(1_000),
        Val::none(),
    ];
    assert_eq!(
        marks(&request, &[request.row(good.clone())]).map(|m| m.into_iter().collect::<Vec<_>>()),
        Ok(vec![(
            vec![7; 16],
            Marks {
                low: 5,
                recorded: 0
            }
        )])
    );
    let wrong = [
        (0, Val::Int(7), "client"),
        (1, Val::text("4"), "number"),
        (6, Val::Int(1), "reply"),
    ];
    let mut bad: Vec<(Val, String)> = (wrong.into_iter())
        .map(|(at, v, what)| {
            let mut fields = good.clone();
            fields[at] = v;
            (request.row(fields), what.to_owned())
        })
        .collect();
    bad.push((Val::ctor(9, Vec::new()), "constructor".to_owned()));
    for (row, what) in bad {
        let Err(Rot::Catalog(catalog::Rot::CatalogRow { row: named, detail })) =
            marks(&request, &[request.row(good.clone()), row.clone()])
        else {
            panic!("a row with a wrong {what} is not rot");
        };
        assert_eq!(
            (named.as_str(), detail),
            (
                "catalog::requests",
                format!("is {row}, whose client, number or reply is not of its type")
            ),
            "a row with a wrong {what}"
        );
    }
}
