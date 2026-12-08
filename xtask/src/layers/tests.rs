use std::path::Path;

use super::problems;
use crate::workspace::Workspace;

/// Each case under `tests/layers` is a workspace whose `expected` holds, a line each, the
/// problems the stage prints for it.
#[test]
fn each_case_prints_its_expected_problems() {
    let cases = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/layers");
    let mut ran = Vec::new();
    for entry in std::fs::read_dir(&cases).expect("the cases are listed") {
        let root = entry.expect("a case is listed").path();
        let name = root
            .file_name()
            .expect("a case has a name")
            .to_string_lossy()
            .into_owned();
        let expected =
            std::fs::read_to_string(root.join("expected")).expect("a case has expected lines");
        let expected: Vec<&str> = expected.lines().collect();
        let workspace = Workspace {
            target: root.join("target"),
            root,
        };
        let got = problems(&workspace, None, false).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(got, expected, "case {name}");
        ran.push(name);
    }
    let cases = [
        "alias",
        "edges",
        "glob",
        "include",
        "macros",
        "missing",
        "namespace",
        "reexport",
        "root",
        "shadow",
        "stale",
        "upward",
    ];
    for case in cases {
        assert!(ran.iter().any(|r| r == case), "case {case} ran: {ran:?}");
    }
}
