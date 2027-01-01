//! The runner's command line over corpora in a scratch workspace.

use std::fs;
use std::path::Path;
use std::process::Command;

use adtb_testkit::scratch::Scratch;

const SCRIPTS: &str = "crates/adtb-sim/scripts";

/// The signal the heap cap aborts with.
const SIGABRT: i32 = 6;

/// Returns a workspace holding both corpora, each file of `files` written at its path.
fn workspace(label: &str, files: &[(&str, &str)]) -> Scratch {
    let scratch = Scratch::new("runner-cli", label);
    fs::create_dir_all(scratch.join("conformance")).expect("the conformance corpus is made");
    fs::create_dir_all(scratch.join(SCRIPTS)).expect("the scripts corpus is made");
    for (path, text) in files {
        let path = scratch.join(path);
        fs::create_dir_all(path.parent().expect("a file lies in a directory"))
            .expect("the directory is made");
        fs::write(path, text).expect("the case is written");
    }
    scratch
}

/// Run the runner in `dir` with `args`, returning its exit code and stdout.
fn runner(dir: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_adtb-conformance"))
        .args(args)
        .arg("--no-color")
        .current_dir(dir)
        .output()
        .expect("the runner starts");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let code = out
        .status
        .code()
        .unwrap_or_else(|| panic!("killed: {stderr}"));
    (
        code,
        String::from_utf8(out.stdout).expect("stdout is UTF-8") + &stderr,
    )
}

const ROWS: &str = "schema
  module test
  type T = { id: I64, n: I64 }
  relation ts : T key id
run
  insert ts { id: 1, n: 1 }
  insert ts { id: 2, n: 2 }
query
  from t in ts select t.n
----
1
3

# the end
";

#[test]
fn a_query_with_other_rows_fails_showing_them_as_a_diff() {
    let ws = workspace("diff", &[("conformance/q.test", ROWS)]);
    let (code, out) = runner(&ws, &["--reference"]);
    assert_eq!(
        "  FAIL q\n\n0 passed, 1 failed, 0 updated, 0 skipped\n\nq\n  conformance/q.test:8: \
         reference: got [1, 2]\n      1\n    - 3\n    + 2\n",
        out
    );
    assert_eq!(1, code);
}

#[test]
fn update_writes_the_rows_got_and_the_case_then_passes() {
    let ws = workspace("update", &[("conformance/q.test", ROWS)]);
    let (code, out) = runner(&ws, &["--update", "--file-name", "conformance"]);
    assert_eq!(
        "  UPDATED q\n\n0 passed, 0 failed, 1 updated, 0 skipped\n",
        out
    );
    assert_eq!(0, code);
    let written = fs::read_to_string(ws.join("conformance/q.test")).expect("the case reads");
    assert_eq!(ROWS.replace("----\n1\n3\n", "----\n1\n2\n"), written);
    let (code, out) = runner(&ws, &["--file-name", "conformance"]);
    assert_eq!("\n1 passed, 0 failed, 0 updated, 0 skipped\n", out);
    assert_eq!(0, code);
}

#[test]
fn update_writes_the_rows_of_an_engine_script() {
    let script = "migrate
  module test
  add module test
  add type T = { id: I64, n: I64 }
  add relation ts : T key id
run
  insert ts { id: 1, n: 7 }
query
  from t in ts select t.n
----
8
";
    let path = format!("{SCRIPTS}/area/s.test");
    let ws = workspace("update-script", &[(&path, script)]);
    let (code, out) = runner(&ws, &["--update", "--file-name", &path]);
    assert_eq!(
        "  UPDATED area/s\n\n0 passed, 0 failed, 1 updated, 0 skipped\n",
        out
    );
    assert_eq!(0, code);
    let written = fs::read_to_string(ws.join(&path)).expect("the script reads");
    assert_eq!(script.replace("----\n8\n", "----\n7\n"), written);
}

#[test]
fn update_leaves_a_case_whose_difference_states_no_rows() {
    let refused = "schema
  module test
  type T = { id: I64 }
  relation ts : T key id
error KeyViolation
  insert ts { id: 1 }
";
    let ws = workspace("update-refusal", &[("conformance/e.test", refused)]);
    let (code, out) = runner(&ws, &["--reference", "--update"]);
    assert_eq!(
        "  FAIL e\n\n0 passed, 1 failed, 0 updated, 0 skipped\n\ne\n  conformance/e.test:5: \
         reference: succeeds with (), not refused with KeyViolation\n",
        out
    );
    assert_eq!(1, code);
    let kept = fs::read_to_string(ws.join("conformance/e.test")).expect("the case reads");
    assert_eq!(refused, kept);
}

#[test]
fn update_all_writes_the_reason_the_reference_refuses_with_and_the_case_then_passes() {
    let refused = "schema
  module test
  type T = { id: I64 }
  relation ts : T key id
run
  insert ts { id: 1 }
error Invalid
  insert ts { id: 1 }
";
    let ws = workspace("update-all-reason", &[("conformance/e.test", refused)]);
    let (code, out) = runner(&ws, &["--reference", "--update=all"]);
    assert_eq!(
        "  UPDATED e\n\n0 passed, 0 failed, 1 updated, 0 skipped\n",
        out
    );
    assert_eq!(0, code);
    let written = fs::read_to_string(ws.join("conformance/e.test")).expect("the case reads");
    assert_eq!(
        refused.replace("error Invalid", "error KeyViolation"),
        written
    );
    let (code, out) = runner(&ws, &["--file-name", "conformance"]);
    assert_eq!("\n1 passed, 0 failed, 0 updated, 0 skipped\n", out);
    assert_eq!(0, code);
}

#[test]
fn update_all_writes_the_refusal_and_the_plan_of_an_engine_script() {
    let script = "migrate
  module test
  add module test
  add type T = { id: I64, n: I64 }
  add relation ts : T key id
run
  insert ts { id: 1, n: 7 }
  insert ts { id: 2, n: 8 }
plan
  explain analyze from t in ts select t.n
----
{\"format\": 1, \"root\": {\"actual\": {\"rows\": 3}}}
error Invalid { detail: \"x\" }
  insert ts { id: 1, n: 7 }
";
    let path = format!("{SCRIPTS}/area/s.test");
    let ws = workspace("update-all-script", &[(&path, script)]);
    let (code, out) = runner(&ws, &["--update=all", "--file-name", &path]);
    assert_eq!(
        "  UPDATED area/s\n\n0 passed, 0 failed, 1 updated, 0 skipped\n",
        out
    );
    assert_eq!(0, code);
    let written = fs::read_to_string(ws.join(&path)).expect("the script reads");
    let want = script
        .replace(
            "{\"format\": 1, \"root\": {\"actual\": {\"rows\": 3}}}",
            "{\"format\":1,\"root\":{\"actual\":{\"rows\":2}}}",
        )
        .replace(
            "error Invalid { detail: \"x\" }",
            "error KeyViolation { relation: \"test::ts\", key: \"ts.key(1)\" }",
        );
    assert_eq!(want, written);
    let (code, out) = runner(&ws, &["--file-name", &path]);
    assert_eq!("\n1 passed, 0 failed, 0 updated, 0 skipped\n", out);
    assert_eq!(0, code);
}

#[test]
fn include_skips_each_case_whose_name_lacks_the_pattern() {
    let ws = workspace(
        "include",
        &[
            ("conformance/one/kept.test", ROWS),
            ("conformance/two/left.test", ROWS),
        ],
    );
    let (code, out) = runner(&ws, &["--reference", "--include", "one/"]);
    assert!(
        out.ends_with("\n0 passed, 1 failed, 0 updated, 1 skipped\n\none/kept\n  conformance/one/kept.test:8: reference: got [1, 2]\n      1\n    - 3\n    + 2\n"),
        "{out}"
    );
    assert_eq!(1, code);
}

#[test]
fn an_include_that_selects_no_case_is_a_usage_error() {
    let ws = workspace("include-none", &[("conformance/one/kept.test", ROWS)]);
    let (code, out) = runner(&ws, &["--reference", "--include", "two/"]);
    assert_eq!("adtb-conformance: `--include two/` selects no case\n", out);
    assert_eq!(2, code);
}

#[test]
fn a_file_name_runs_only_that_case() {
    let ws = workspace(
        "file-name",
        &[
            ("conformance/a.test", ROWS),
            ("conformance/b.test", &ROWS.replace("3\n", "2\n")),
        ],
    );
    let (code, out) = runner(&ws, &["--reference", "--file-name", "conformance/b.test"]);
    assert_eq!("\n1 passed, 0 failed, 0 updated, 0 skipped\n", out);
    assert_eq!(0, code);
}

#[test]
fn fail_fast_stops_after_the_first_failing_case() {
    let ws = workspace(
        "fail-fast",
        &[("conformance/a.test", ROWS), ("conformance/b.test", ROWS)],
    );
    let (code, out) = runner(&ws, &["--reference", "--fail-fast"]);
    assert!(
        out.starts_with(
            "  FAIL a\n\n0 passed, 1 failed, 0 updated, 0 skipped\nstopped at the first failure\n"
        ),
        "{out}"
    );
    assert_eq!(1, code);
}

#[test]
fn a_file_name_outside_both_corpora_is_a_usage_error() {
    let ws = workspace("outside", &[("elsewhere/a.test", ROWS)]);
    let (code, out) = runner(&ws, &["--file-name", "elsewhere/a.test"]);
    assert_eq!(
        "adtb-conformance: elsewhere/a.test: under neither `conformance` nor \
         `crates/adtb-sim/scripts` of the working directory\n",
        out
    );
    assert_eq!(2, code);
}

#[test]
fn a_stray_file_among_the_engine_scripts_fails() {
    let ws = workspace("stray", &[(&format!("{SCRIPTS}/area/notes.txt"), "")]);
    let (code, out) = runner(&ws, &["--file-name", SCRIPTS]);
    assert!(
        out.contains("\nscripts/area/notes.txt: not a `.test` script\n"),
        "{out}"
    );
    assert_eq!(1, code);
}

#[test]
fn update_with_only_the_engine_is_refused_for_conformance_files() {
    let ws = workspace("update-engine", &[("conformance/q.test", ROWS)]);
    let (code, out) = runner(&ws, &["--engine", "--update", "--file-name", "conformance"]);
    assert_eq!(
        "adtb-conformance: `--update` takes the reference's outcome; the engine never writes \
         what a conformance file expects\n",
        out
    );
    assert_eq!(2, code);
    let kept = fs::read_to_string(ws.join("conformance/q.test")).expect("the case reads");
    assert_eq!(ROWS, kept);
}

#[test]
fn update_with_only_the_engine_and_no_file_name_is_refused() {
    let ws = workspace("update-engine-all", &[("conformance/q.test", ROWS)]);
    let (code, out) = runner(&ws, &["--engine", "--update"]);
    assert_eq!(
        "adtb-conformance: `--update` takes the reference's outcome; the engine never writes \
         what a conformance file expects\n",
        out
    );
    assert_eq!(2, code);
    let kept = fs::read_to_string(ws.join("conformance/q.test")).expect("the case reads");
    assert_eq!(ROWS, kept);
}

#[test]
fn a_rowsort_difference_shows_both_sides_sorted() {
    let sorted = "schema
  module test
  type T = { id: I64 }
  relation ts : T key id
run
  insert ts { id: 1 }
  insert ts { id: 2 }
  insert ts { id: 3 }
query rowsort
  from t in ts select t.id
----
3
2
9
";
    let ws = workspace("rowsort", &[("conformance/r.test", sorted)]);
    let (code, out) = runner(&ws, &["--reference"]);
    assert!(
        out.ends_with("reference: got [1, 2, 3]\n    + 1\n      2\n      3\n    - 9\n"),
        "{out}"
    );
    assert_eq!(1, code);
}

#[test]
fn a_record_with_its_fields_in_another_order_than_declared_fails_on_both_sides() {
    let fields = "schema
  module test
  type T = { n: I64, id: I64 }
  relation ts : T key id
run
  insert ts { id: 1, n: 2 }
query
  from t in ts select t
----
T { n: 2, id: 1 }
query
  from t in ts select t
----
T { id: 1, n: 2 }
query rowsort
  from t in ts select t
----
T { id: 1, n: 2 }
";
    let ws = workspace("field-order", &[("conformance/f.test", fields)]);
    let (code, out) = runner(&ws, &["--file-name", "conformance"]);
    assert_eq!(
        "  FAIL f\n\n0 passed, 1 failed, 0 updated, 0 skipped\n\nf\n  \
         conformance/f.test:11: reference: got [T { n: 2, id: 1 }]\n    - T { id: 1, n: 2 }\n    + T { n: 2, id: 1 }\n  \
         conformance/f.test:15: reference: got [T { n: 2, id: 1 }]\n    - T { id: 1, n: 2 }\n    + T { n: 2, id: 1 }\n  \
         conformance/f.test:11: engine: got [T { n: 2, id: 1 }]\n    - T { id: 1, n: 2 }\n    + T { n: 2, id: 1 }\n  \
         conformance/f.test:15: engine: got [T { n: 2, id: 1 }]\n    - T { id: 1, n: 2 }\n    + T { n: 2, id: 1 }\n",
        out
    );
    assert_eq!(1, code);
}

#[test]
fn a_call_of_an_ordered_query_compares_its_rows_in_order() {
    let script = "schema
  module app
  type T = { id: I64, n: I64 }
  relation ts : T key id
run
  insert ts { id: 1, n: 1 }
  insert ts { id: 2, n: 2 }
loose app
  import app
  query down () -> Set I64 = from t in ts select t.n order by t.n desc
reopen

call app 1
----
2
1

call app 1 rowsort
----
1
2

call app 1
----
1
2
";
    let path = format!("{SCRIPTS}/area/c.test");
    let ws = workspace("call-order", &[(&path, script)]);
    let (code, out) = runner(&ws, &["--file-name", &path]);
    assert_eq!(
        "  FAIL area/c\n\n0 passed, 1 failed, 0 updated, 0 skipped\n\narea/c\n  \
         scripts/area/c.test:23: the rows differ\n    - 1\n      2\n    + 1\n",
        out
    );
    assert_eq!(1, code);
}

#[test]
fn a_result_in_no_stated_order_compares_as_a_multiset_and_one_ordered_in_order() {
    let script = "schema
  module app
  type T = { id: I64, n: I64 }
  relation ts : T key id
run
  insert ts { id: 1, n: 1 }
  insert ts { id: 2, n: 2 }
loose app
  import app
  query all () -> Set I64 = from t in ts select t.n
reopen

call app 1
----
2
1

query
  from t in ts select t.n
----
2
1

query
  from t in ts select t.n order by t.n
----
2
1
";
    let path = format!("{SCRIPTS}/area/u.test");
    let ws = workspace("unordered", &[(&path, script)]);
    let (code, out) = runner(&ws, &["--file-name", &path]);
    assert_eq!(
        "  FAIL area/u\n\n0 passed, 1 failed, 0 updated, 0 skipped\n\narea/u\n  \
         scripts/area/u.test:24: the rows differ\n    - 2\n      1\n    + 2\n",
        out
    );
    assert_eq!(1, code);
}

/// An export puts in place the trace of each case that passes, whole, and none of a case that
/// fails, even one an earlier export left, and writes no file the cases read; and a comparison names each case selected whose trace is
/// absent and each trace of no case selected.
#[test]
fn an_export_leaves_the_traces_of_the_cases_that_pass_and_a_comparison_wants_each_by_name() {
    let passes = ROWS.replace("\n3\n", "\n2\n");
    let ws = workspace(
        "export",
        &[
            ("conformance/a/passes.test", &passes),
            ("conformance/a/fails.test", ROWS),
            ("conformance/a/read.csv", "n\n1\n"),
            ("traces/conformance/a/fails.test/trace.json", "{}"),
            ("traces/conformance/gone.test/trace.json", "{}"),
        ],
    );
    let written = || fs::metadata(ws.join("conformance/a/read.csv")).and_then(|m| m.modified());
    let before = written().expect("the file is there");
    let selected = ["--file-name", "conformance"];
    let (code, out) = runner(
        &ws,
        &[&["--parity", "--export", "traces"], &selected[..]].concat(),
    );
    assert_eq!(1, code, "{out}");
    assert_eq!(before, written().expect("the file is there"));
    let trace = |case: &str| ws.join("traces/conformance").join(case).join("trace.json");
    assert_eq!(
        (true, false),
        (
            trace("a/passes.test").exists(),
            trace("a/fails.test").exists()
        )
    );
    fs::remove_dir_all(ws.join("traces/conformance/gone.test")).expect("the stale trace goes");
    let compare = ["--parity", "--compare", "traces", "--observed", "rust"];
    let named = |args: &[&str]| -> Vec<String> {
        let (code, out) = runner(&ws, &[&compare[..], args].concat());
        assert_eq!(1, code, "{out}");
        (out.lines())
            .filter(|l| l.ends_with("no trace is in place") || l.contains("a trace of no case"))
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        vec!["conformance/a/fails.test: no trace is in place"],
        named(&selected)
    );
    assert_eq!(
        vec![
            "conformance/a/fails.test: no trace is in place",
            "conformance/a/passes.test: a trace of no case selected that exports one",
        ],
        named(&["--file-name", "conformance/a/fails.test"])
    );
}

/// Run the runner's `engine-case` over `file` in `dir` with `cap` bytes of heap.
fn engine_case(dir: &Path, file: &str, cap: Option<&str>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_adtb-conformance"));
    command
        .args(["engine-case", "conformance", file])
        .current_dir(dir);
    if let Some(cap) = cap {
        command.env("ADTB_TEST_HEAP_CAP", cap);
    }
    command.output().expect("the runner starts")
}

#[test]
fn an_engine_case_that_selects_no_file_fails() {
    let ws = workspace("engine-case-missing", &[]);
    let out = engine_case(&ws, "conformance/none.test", None);
    assert_eq!(Some(2), out.status.code());
    assert_eq!(
        "adtb-conformance engine-case: conformance/none.test selects 0 cases, not one: \
         conformance/none.test: No such file or directory (os error 2); no cases under \
         conformance/none.test\n",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!("", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn the_engine_case_child_aborts_at_its_heap_cap() {
    use std::os::unix::process::ExitStatusExt;
    let ws = workspace("engine-case-cap", &[("conformance/q.test", ROWS)]);
    let out = engine_case(&ws, "conformance/q.test", Some("1"));
    assert_eq!(Some(SIGABRT), out.status.signal(), "{out:?}");
}
