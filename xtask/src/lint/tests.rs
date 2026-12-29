use super::*;

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/lint/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("the fixture {} is read: {e}", path.display()))
}

pub(super) fn rule(query: &str, rows: &[(&str, Kind)]) -> Rule {
    Rule {
        query: query.to_owned(),
        include: Vec::new(),
        exclude: Vec::new(),
        within: None,
        rows: rows
            .iter()
            .map(|&(row, kind)| {
                let declared = Row {
                    kind,
                    why: format!("{row} harms"),
                    fix: format!("{row} fixed"),
                };
                (row.to_owned(), declared)
            })
            .collect(),
    }
}

fn lines(problems: &[Problem]) -> Vec<&str> {
    problems.iter().map(|p| p.line.as_str()).collect()
}

fn sorted_lines(problems: &[Problem]) -> Vec<String> {
    let mut lines: Vec<String> = problems.iter().map(|p| p.line.clone()).collect();
    lines.sort();
    lines
}

fn fixture_text(name: &str) -> String {
    String::from_utf8(fixture(name)).expect("the fixture is UTF-8")
}

fn counts(entries: &[(&str, &str, u64)]) -> Counts {
    let mut counts = Counts::new();
    for &(row, file, n) in entries {
        counts
            .entry(row.to_owned())
            .or_default()
            .insert(file.to_owned(), n);
    }
    counts
}

/// Add the values of `output`, tql's JSON, to `tally`, as a run that holds no result does.
fn apply(
    rule: &Rule,
    known: &BTreeSet<&str>,
    output: &[u8],
    tally: &mut Tally,
) -> Result<(), String> {
    super::apply(rule, known, &results(output)?, tally)
}

fn applied(rule: &Rule, known: &[&str], name: &str) -> Result<Tally, String> {
    let mut tally = Tally::default();
    apply(
        rule,
        &known.iter().copied().collect(),
        &fixture(name),
        &mut tally,
    )
    .map(|()| tally)
}

#[test]
fn named_sites_are_findings_of_zero_rows_and_counts_of_ratchet_rows() {
    let house = rule(
        "house.tql",
        &[("em-dash", Kind::Zero), ("doc-verb", Kind::Ratchet)],
    );
    let tally = applied(&house, &["em-dash", "doc-verb", "bold"], "house.json");
    assert_eq!(
        tally,
        Ok(Tally {
            findings: vec![Problem::of(
                "em-dash",
                "crates/a/src/lib.rs:4: em-dash".to_owned()
            )],
            counts: counts(&[("doc-verb", "crates/a/src/lib.rs", 2)]),
        })
    );
}

#[test]
fn named_counts_feed_only_the_rows_of_their_rule() {
    let decode = rule("structure.tql", &[("decode_panics", Kind::Ratchet)]);
    let tally = applied(
        &decode,
        &["pub_fields", "crate_fields", "decode_panics"],
        "structure.json",
    );
    assert_eq!(
        tally,
        Ok(Tally {
            findings: Vec::new(),
            counts: counts(&[
                ("decode_panics", "crates/a/src/b.rs", 3),
                ("decode_panics", "crates/a/src/lib.rs", 17),
            ]),
        })
    );
}

#[test]
fn an_unnamed_count_belongs_to_the_one_row_of_its_rule() {
    let engine = rule("engine.tql", &[("engine_names", Kind::Ratchet)]);
    let tally = applied(&engine, &["engine_names"], "engine.json");
    assert_eq!(
        tally,
        Ok(Tally {
            findings: Vec::new(),
            counts: counts(&[
                ("engine_names", "crates/a/src/b.rs", 0),
                ("engine_names", "crates/a/src/lib.rs", 5),
            ]),
        })
    );
}

#[test]
fn unnamed_ranges_are_findings_on_their_first_line() {
    let prelude = rule("prelude.tql", &[("prelude_positions", Kind::Zero)]);
    let tally = applied(&prelude, &["prelude_positions"], "prelude.json");
    assert_eq!(
        tally,
        Ok(Tally {
            findings: [12, 21]
                .map(|line| Problem::of(
                    "prelude_positions",
                    format!("crates/a/src/lib.rs:{line}: prelude_positions")
                ))
                .into(),
            counts: Counts::new(),
        })
    );
}

#[test]
fn a_zero_row_count_above_zero_is_a_finding() {
    let engine = rule("engine.tql", &[("engine_names", Kind::Zero)]);
    let tally = applied(&engine, &["engine_names"], "engine.json");
    assert_eq!(
        tally,
        Ok(Tally {
            findings: vec![Problem::of(
                "engine_names",
                "crates/a/src/lib.rs: engine_names: 5 sites".to_owned()
            )],
            counts: Counts::new(),
        })
    );
}

#[test]
fn an_undeclared_name_is_refused() {
    let house = rule(
        "house.tql",
        &[("em-dash", Kind::Zero), ("doc-verb", Kind::Ratchet)],
    );
    assert_eq!(
        applied(&house, &["em-dash", "doc-verb"], "house.json"),
        Err("crates/a/src/lib.rs: the row bold is not declared".to_owned())
    );
}

#[test]
fn an_unnamed_value_of_a_rule_with_several_rows_is_refused() {
    let engine = rule("engine.tql", &[("a", Kind::Ratchet), ("b", Kind::Ratchet)]);
    assert_eq!(
        applied(&engine, &["a", "b"], "engine.json"),
        Err("crates/a/src/b.rs: an unnamed value of a rule with several rows".to_owned())
    );
}

fn repository() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository")
}

fn fixture_paths(names: &[&str]) -> BTreeSet<String> {
    names
        .iter()
        .map(|name| format!("xtask/src/lint/fixtures/{name}"))
        .collect()
}

#[test]
fn tql_output_for_a_file_that_does_not_parse_names_it() {
    let engine = rule("engine.tql", &[("engine_names", Kind::Ratchet)]);
    let files = fixture_paths(&["unparsed.rs.txt", "em_dash.rs.txt"]);
    let output = query(repository(), "engine.tql", &files, 1).expect("tql exits 0 or 2");
    let mut tally = Tally::default();
    assert_eq!(
        apply(
            &engine,
            &BTreeSet::from(["engine_names"]),
            &output,
            &mut tally
        ),
        Err(
            "tql cannot parse 1 files:\nxtask/src/lint/fixtures/unparsed.rs.txt:1: does not parse"
                .to_owned()
        )
    );
}

#[test]
fn an_em_dash_in_a_comment_or_string_is_a_finding() {
    let house = rule(
        "house.tql",
        &[
            ("em-dash", Kind::Zero),
            ("bold", Kind::Zero),
            ("section-sign", Kind::Zero),
            ("rule-id", Kind::Zero),
            ("doc-verb", Kind::Zero),
            ("expect-reason", Kind::Zero),
        ],
    );
    let files = fixture_paths(&["em_dash.rs.txt"]);
    let output = query(repository(), "house.tql", &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(&house, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    let file = "xtask/src/lint/fixtures/em_dash.rs.txt";
    assert_eq!(
        sorted_lines(&tally.findings),
        [1, 2, 3, 5, 6].map(|line| format!("{file}:{line}: em-dash"))
    );
}

#[test]
fn every_weak_refusal_form_is_a_finding_and_a_bound_or_exact_one_is_not() {
    let refusal = rule("refusal.tql", &[("weak_refusals", Kind::Zero)]);
    let files = fixture_paths(&["refusal.rs.txt"]);
    let output = query(repository(), "refusal.tql", &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(&refusal, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    let file = "xtask/src/lint/fixtures/refusal.rs.txt";
    let mut lines: Vec<u64> = (2..=18).collect();
    lines.extend([22, 26, 28]);
    let mut expected: Vec<String> = lines
        .iter()
        .map(|line| format!("{file}:{line}: weak_refusals"))
        .collect();
    expected.sort();
    assert_eq!(sorted_lines(&tally.findings), expected);
}

/// Returns each site the capability and serializer rules find in fixture `name`: each finding of
/// a zero row, and `FILE: ROW: N` for each ratchet row the file counts above zero.
fn capability_sites(name: &str) -> Vec<String> {
    let rules = [
        rule(
            "capabilities.tql",
            &[
                ("abandons_impls", Kind::Ratchet),
                ("unchecked_impls", Kind::Ratchet),
                ("stops_early_judgements", Kind::Ratchet),
                ("admitted_leaves", Kind::Ratchet),
                ("system_leaves", Kind::Ratchet),
                ("owner_authorities", Kind::Ratchet),
            ],
        ),
        rule(
            "capability-names.tql",
            &[("capability_renames", Kind::Zero)],
        ),
        rule(
            "serializer.tql",
            &[
                ("serializer_writes", Kind::Zero),
                ("changed_conflicts", Kind::Zero),
            ],
        ),
    ];
    let files = fixture_paths(&[name]);
    let mut tally = Tally::default();
    for r in &rules {
        let output = query(repository(), &r.query, &files, 1).expect("tql exits 0");
        apply(r, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    }
    let mut sites = sorted_lines(&tally.findings);
    for (row, files) in tally.counts {
        for (file, n) in files {
            if n > 0 {
                sites.push(format!("{file}: {row}: {n}"));
            }
        }
    }
    sites.sort();
    sites
}

#[test]
fn every_renamed_aliased_or_macro_made_capability_and_every_serializer_write_is_a_site() {
    let file = |name: &str| format!("xtask/src/lint/fixtures/{name}");
    for (name, expected) in [
        ("cap_aliased_impl.rs.txt", vec!["1: capability_renames"]),
        (
            "cap_reexport.rs.txt",
            vec!["1: capability_renames", "1: capability_renames"],
        ),
        ("cap_macro_impl.rs.txt", vec!["7: capability_renames"]),
        (
            "cap_judged.rs.txt",
            vec![
                "1: capability_renames",
                "3: capability_renames",
                " stops_early_judgements: 1",
            ],
        ),
        (
            "cap_serializer.rs.txt",
            vec![" serializer_writes: 2 sites", " changed_conflicts: 1 sites"],
        ),
    ] {
        let mut expected: Vec<String> = expected
            .into_iter()
            .map(|site| format!("{}:{site}", file(name)))
            .collect();
        expected.sort();
        assert_eq!(capability_sites(name), expected, "{name}");
    }
}

#[test]
fn the_files_of_a_rule_match_an_include_and_no_exclude() {
    let root = std::env::temp_dir().join(format!("xtask-lint-files-{}", std::process::id()));
    for file in [
        "crates/a/src/lib.rs",
        "crates/a/src/deep/x.rs",
        "crates/a/src/x_tests.rs",
        "crates/a/src/notes.md",
        "crates/a/target/debug/out.rs",
        "crates/a/src/.hidden/h.rs",
        "crates/b/tests/t.rs",
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("a file under a directory"))
            .expect("the scratch tree is written");
        std::fs::write(&path, "").expect("the scratch tree is written");
    }
    let strings = |patterns: &[&str]| patterns.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    let found = glob::files(
        &root,
        &strings(&["crates/*/src/**/*.rs", "crates/b/tests/**"]),
        &strings(&["**/*_tests.rs"]),
    );
    let missing = glob::files(&root, &strings(&["crates/*/benches/**"]), &[]);
    std::fs::remove_dir_all(&root).expect("the scratch tree is removed");
    assert_eq!(
        found,
        Ok(BTreeSet::from(
            [
                "crates/a/src/deep/x.rs",
                "crates/a/src/lib.rs",
                "crates/b/tests/t.rs"
            ]
            .map(String::from)
        ))
    );
    assert_eq!(
        missing,
        Err("the pattern \"crates/*/benches/**\" matches no file".to_owned())
    );
}

#[test]
fn the_base_allowlist_is_the_one_at_the_revision_and_empty_without_one() {
    let root = std::env::temp_dir().join(format!("xtask-lint-base-{}", std::process::id()));
    std::fs::create_dir_all(root.join("lint")).expect("the scratch repository is written");
    let jj = |args: &[&str]| {
        let status = Command::new("jj")
            .arg("-R")
            .arg(&root)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("jj starts");
        assert!(status.success(), "jj {args:?}: {status}");
    };
    let init = Command::new("jj")
        .args(["git", "init"])
        .arg(&root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("jj starts");
    assert!(init.success(), "jj git init: {init}");
    jj(&["describe", "-m", "empty"]);
    jj(&["new"]);
    std::fs::write(root.join(allowlist::PATH), "[r]\n\"a.rs\" = 2\n")
        .expect("the allowlist is written");
    jj(&["describe", "-m", "listed"]);
    jj(&["new"]);
    let listed = base(&root, "@-");
    let empty = base(&root, "@--");
    std::fs::remove_dir_all(&root).expect("the scratch repository is removed");
    assert_eq!(listed, Ok(counts(&[("r", "a.rs", 2)])));
    assert_eq!(empty, Ok(Counts::new()));
}

#[test]
fn a_ratchet_count_must_equal_its_entry() {
    let rules = [rule(
        "structure.tql",
        &[
            ("pub_fields", Kind::Ratchet),
            ("crate_fields", Kind::Ratchet),
        ],
    )];
    let found = counts(&[
        ("pub_fields", "same.rs", 3),
        ("pub_fields", "above.rs", 2),
        ("pub_fields", "unlisted.rs", 1),
        ("pub_fields", "below.rs", 1),
        ("pub_fields", "gone.rs", 0),
    ]);
    let listed = counts(&[
        ("pub_fields", "same.rs", 3),
        ("pub_fields", "above.rs", 1),
        ("pub_fields", "below.rs", 4),
        ("pub_fields", "gone.rs", 2),
        ("crate_fields", "vanished.rs", 1),
        ("doc-verb", "x.rs", 1),
    ]);
    assert_eq!(
        lines(&ratchet(&rules, &found, &listed)),
        [
            "lint/allowlist.toml: [doc-verb] is no ratchet row of lint/rules.toml",
            "vanished.rs: crate_fields has 0, allowed 1: stale, delete the entry",
            "above.rs: pub_fields has 2, allowed 1: remove the sites, do not raise the allowlist",
            "below.rs: pub_fields has 1, allowed 4: stale, lower the entry to 1",
            "gone.rs: pub_fields has 0, allowed 2: stale, delete the entry",
            "unlisted.rs: pub_fields has 1, allowed 0: remove the sites, do not raise the allowlist",
        ]
    );
}

#[test]
fn an_entry_may_not_rise_above_the_base() {
    let listed = counts(&[
        ("r", "same.rs", 2),
        ("r", "fell.rs", 1),
        ("r", "rose.rs", 3),
        ("r", "new.rs", 1),
    ]);
    let base = counts(&[
        ("r", "same.rs", 2),
        ("r", "fell.rs", 2),
        ("r", "rose.rs", 2),
    ]);
    assert_eq!(
        lines(&rises(&listed, &base, "main")),
        [
            "new.rs: r allows 1, the allowlist at main allows 0: a rise is a maintainer's act on main",
            "rose.rs: r allows 3, the allowlist at main allows 2: a rise is a maintainer's act on main",
        ]
    );
}

#[test]
fn a_rendered_allowlist_reads_back_without_its_zero_entries() {
    let found = counts(&[
        ("doc-verb", "a b.rs", 2),
        ("doc-verb", "c.rs", 0),
        ("empty", "d.rs", 0),
    ]);
    assert_eq!(
        allowlist::parse(&allowlist::render(&found)),
        Ok(counts(&[("doc-verb", "a b.rs", 2)]))
    );
}

#[test]
fn an_allowlist_entry_at_zero_is_refused() {
    assert_eq!(
        allowlist::parse("[r]\n\"a.rs\" = 1\n\"b.rs\" = 0\n"),
        Err("[r] lists b.rs at 0: delete the entry".to_owned())
    );
}

#[test]
fn globs_match_by_component() {
    for (pattern, path, matched) in [
        ("crates/*/src/**/*.rs", "crates/adtb/src/lib.rs", true),
        ("crates/*/src/**/*.rs", "crates/adtb/src/heap/row.rs", true),
        ("crates/*/src/**/*.rs", "crates/adtb/tests/a.rs", false),
        ("crates/*/src/**/*.rs", "crates/adtb/src/notes.md", false),
        ("**/tests/**", "crates/adtb-sim/tests/storage/main.rs", true),
        ("**/tests/**", "crates/adtb/src/tests.rs", false),
        ("**/*_tests.rs", "crates/adtb/src/exec/scan_tests.rs", true),
        ("**/*_tests.rs", "crates/adtb/src/exec/tests.rs", false),
        ("**/tests.rs", "tests.rs", true),
        (
            "crates/adtb/src/catalog/codec.rs",
            "crates/adtb/src/catalog/codec.rs",
            true,
        ),
        (
            "crates/adtb/src/catalog/codec.rs",
            "crates/adtb/src/catalog/codecs.rs",
            false,
        ),
    ] {
        assert_eq!(glob::matches(pattern, path), matched, "{pattern} on {path}");
    }
}

#[test]
fn a_row_without_a_why_or_a_fix_or_with_an_unknown_key_is_refused_by_its_rule_and_row() {
    assert_eq!(
        parse_rules(&fixture_text("rules_unexplained.toml")).map(|rules| rules.len()),
        Err([
            "lint/rules.toml: rule 0 (house.tql): the row blank_why has no why",
            "lint/rules.toml: rule 0 (house.tql): the row misspelled has the unknown key fixes",
            "lint/rules.toml: rule 0 (house.tql): the row misspelled has no fix",
            "lint/rules.toml: rule 0 (house.tql): the row no_fix has no fix",
            "lint/rules.toml: rule 1 (engine.tql): the row bare is a string, not a table of kind, why and fix",
        ]
        .join("\n"))
    );
}

#[test]
fn a_row_two_rules_explain_differently_is_refused() {
    assert_eq!(
        parse_rules(&fixture_text("rules_differ.toml")).map(|rules| rules.len()),
        Err("lint/rules.toml: rule 0 (engine.tql) and rule 1 (engine-var.tql) declare the row engine_names with a different kind, why or fix".to_owned())
    );
}

#[test]
fn each_failing_row_prints_its_why_and_fix_once_under_its_sites() {
    let rules = parse_rules(&fixture_text("rules_explained.toml")).expect("the fixture parses");
    let problems = [
        Problem::of("rise", "a.rs:3: rise".to_owned()),
        Problem::of("ratchet", "a.rs: ratchet has 2, allowed 1".to_owned()),
        Problem::of("rise", "b.rs:9: rise".to_owned()),
        Problem {
            row: None,
            line: "lint/allowlist.toml: [gone] is no ratchet row of lint/rules.toml".to_owned(),
        },
    ];
    assert_eq!(
        report(&rules, &problems),
        "lint/allowlist.toml: [gone] is no ratchet row of lint/rules.toml
a.rs: ratchet has 2, allowed 1
  why: A ratchet site holds what it should not.
  fix: Write the other form; a renamed form does not count.
a.rs:3: rise
b.rs:9: rise
  why: A rise lets the harm back in.
  fix: Remove the site; hiding it does not count.
"
    );
}

#[test]
fn every_write_lend_form_is_a_site_and_a_read_lend_or_a_private_or_checked_one_is_not() {
    let lends = rule("lends.tql", &[("write_lends", Kind::Zero)]);
    let files = fixture_paths(&["lends.rs.txt"]);
    let output = query(repository(), "lends.tql", &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(&lends, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    let file = "xtask/src/lint/fixtures/lends.rs.txt";
    let mut expected: Vec<String> = [
        3, 4, 5, 6, 7, 8, 21, 24, 25, 26, 27, 30, 34, 35, 37, 38, 39, 44, 46, 47, 48,
    ]
    .iter()
    .map(|line| format!("{file}:{line}: write_lends"))
    .collect();
    expected.sort();
    assert_eq!(sorted_lines(&tally.findings), expected);
}

/// Returns `FILE:LINE` of each site `query` finds for `row` in fixture `name`, sorted.
fn sites_of(query_file: &str, row: &str, name: &str) -> Vec<String> {
    sites_among(query_file, &[row], row, name)
}

/// Returns `FILE:LINE` of each site `query`, whose rows are `rows`, finds for `row` in fixture
/// `name`, sorted.
fn sites_among(query_file: &str, rows: &[&str], row: &str, name: &str) -> Vec<String> {
    let declared: Vec<(&str, Kind)> = rows.iter().map(|&row| (row, Kind::Zero)).collect();
    let found = rule(query_file, &declared);
    let files = fixture_paths(&[name]);
    let output = query(repository(), query_file, &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(&found, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    let suffix = format!(": {row}");
    let mut sites: Vec<String> = lines(&tally.findings)
        .into_iter()
        .filter_map(|line| line.strip_suffix(&suffix).map(str::to_owned))
        .collect();
    sites.sort();
    sites
}

fn lines_of(name: &str, lines: &[u64]) -> Vec<String> {
    let mut expected: Vec<String> = lines
        .iter()
        .map(|line| format!("xtask/src/lint/fixtures/{name}:{line}"))
        .collect();
    expected.sort();
    expected
}

#[test]
fn each_collection_constructor_called_or_passed_collect_to_vec_vec_and_a_kept_or_default_is_a_site()
{
    assert_eq!(
        sites_of(
            "write-collections.tql",
            "write_collections",
            "collections.rs.txt"
        ),
        lines_of(
            "collections.rs.txt",
            &[2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 15, 16, 19]
        )
    );
}

#[test]
fn a_testing_feature_gate_is_a_site_however_its_name_is_spelled_and_another_feature_is_not() {
    assert_eq!(
        sites_of("testing-gates.tql", "testing_gates", "testing_gates.rs.txt"),
        lines_of(
            "testing_gates.rs.txt",
            &[
                1, 3, 5, 6, 7, 9, 11, 13, 15, 17, 31, 34, 34, 34, 34, 35, 37, 37
            ]
        )
    );
}

#[test]
fn each_plain_pub_item_field_method_and_re_exported_name_is_exposed_outside_an_inline_gated_module()
{
    assert_eq!(
        sites_of(
            "testing-exposed.tql",
            "testing_gates",
            "testing_exposed.rs.txt"
        ),
        lines_of("testing_exposed.rs.txt", &[1, 3, 3, 6, 8, 8, 10, 14, 15])
    );
}

#[test]
fn a_module_a_gate_holds_its_file_and_every_file_below_it() {
    let root = std::env::temp_dir().join(format!("xtask-lint-gated-{}", std::process::id()));
    let gated_mod = "#[cfg(feature = \"testing\")]\n";
    for (file, text) in [
        (
            "crates/a/src/lib.rs",
            format!(
                "{gated_mod}pub mod testing;\n#[cfg(test)]\nmod tests;\nmod plain;\n\
                 #[cfg(any(test, feature = \"testing\"))]\nmod inline_gate {{ mod held; }}\n\
                 {gated_mod}#[path = \"elsewhere/aside.rs\"]\nmod aside;\nmod whole;\n\
                 #[cfg(not(any(test, feature = \"testing\")))]\nmod shipped;\n"
            ),
        ),
        ("crates/a/src/shipped.rs", String::new()),
        ("crates/a/src/testing/mod.rs", "mod child;\n".to_owned()),
        ("crates/a/src/testing/child.rs", "mod grand;\n".to_owned()),
        ("crates/a/src/testing/child/grand.rs", String::new()),
        ("crates/a/src/tests.rs", String::new()),
        ("crates/a/src/plain.rs", format!("{gated_mod}mod nested;\n")),
        ("crates/a/src/plain/nested.rs", String::new()),
        ("crates/a/src/inline_gate/held.rs", String::new()),
        ("crates/a/src/elsewhere/aside.rs", "mod sub;\n".to_owned()),
        ("crates/a/src/elsewhere/sub.rs", String::new()),
        (
            "crates/a/src/whole.rs",
            "#![cfg(feature = \"testing\")]\n".to_owned(),
        ),
        ("crates/b/src/lib.rs", format!("{gated_mod}mod gone;\n")),
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("a file under a directory"))
            .expect("the scratch tree is written");
        std::fs::write(&path, text).expect("the scratch tree is written");
    }
    let of = |pattern: &str, gate: gated::Gate| {
        let files = glob::files(&root, &[pattern.to_owned()], &[]).expect("the pattern matches");
        gated::Sources::new(&root).gated_files(&files, gate)
    };
    let a = of("crates/a/**/*.rs", cfg::names_testing);
    let tested = of("crates/a/**/*.rs", cfg::gated);
    let b = of("crates/b/**/*.rs", cfg::names_testing);
    std::fs::remove_dir_all(&root).expect("the scratch tree is removed");
    assert_eq!(
        a,
        Ok(BTreeSet::from(
            [
                "crates/a/src/elsewhere/aside.rs",
                "crates/a/src/elsewhere/sub.rs",
                "crates/a/src/inline_gate/held.rs",
                "crates/a/src/plain/nested.rs",
                "crates/a/src/testing/child.rs",
                "crates/a/src/testing/child/grand.rs",
                "crates/a/src/testing/mod.rs",
                "crates/a/src/whole.rs",
            ]
            .map(String::from)
        ))
    );
    let mut with_tests = a.expect("the tree parses");
    with_tests.insert("crates/a/src/tests.rs".to_owned());
    assert_eq!(tested, Ok(with_tests));
    assert_eq!(
        b,
        Err("crates/b/src/lib.rs: no file holds the module gone".to_owned())
    );
}

#[test]
fn an_ungated_engine_handle_written_as_a_type_rename_alias_or_self_receiver_is_a_site() {
    assert_eq!(
        sites_of(
            "engine-handles.tql",
            "engine_handles",
            "engine_handles.rs.txt"
        ),
        lines_of("engine_handles.rs.txt", &[1, 2, 3, 4, 5, 11])
    );
}

#[test]
fn a_detach_by_method_or_path_is_a_site() {
    assert_eq!(
        sites_of("gated-detach.tql", "gated_detach", "engine_handles.rs.txt"),
        lines_of("engine_handles.rs.txt", &[7, 8])
    );
}

#[test]
fn a_host_path_through_fs_in_place_in_a_use_or_macro_an_extern_std_or_a_path_method_is_a_site() {
    assert_eq!(
        sites_of("host-paths.tql", "host_paths", "host_paths.rs.txt"),
        lines_of(
            "host_paths.rs.txt",
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 17, 18, 20, 21, 22],
        )
    );
}

#[test]
fn each_held_wait_its_uses_each_leave_to_park_raw_park_waiter_and_own_stop_count_once() {
    let rows = [
        "held_wait_kinds",
        "held_waits",
        "own_threads",
        "raw_parks",
        "own_stops",
    ];
    let r = rule("worker-waits.tql", &rows.map(|row| (row, Kind::Ratchet)));
    let files = fixture_paths(&["worker_waits.rs.txt"]);
    let output = query(repository(), &r.query, &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(&r, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    let count = |row: &str| tally.counts[row].values().sum::<u64>();
    assert_eq!([2, 4, 3, 12, 4], rows.map(count));
}

#[test]
fn a_file_whose_changes_are_another_type_counts_only_those_of_lock() {
    let rows = [
        "held_wait_kinds",
        "held_waits",
        "own_threads",
        "raw_parks",
        "own_stops",
    ];
    let r = rule("worker-waits.tql", &rows.map(|row| (row, Kind::Ratchet)));
    let files = fixture_paths(&["own_changes.rs.txt", "other_changes.rs.txt"]);
    let output = query(repository(), &r.query, &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(&r, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    let counts: Vec<u64> = tally.counts["raw_parks"].values().copied().collect();
    assert_eq!(vec![1, 3], counts);
}

#[test]
fn a_loop_whose_header_does_not_end_it_is_a_site_unless_each_turn_charges() {
    assert_eq!(
        sites_of(
            "settling-loops.tql",
            "settling_loops",
            "settling_loops.rs.txt"
        ),
        lines_of(
            "settling_loops.rs.txt",
            &[2, 12, 15, 33, 34, 35, 38, 44, 49, 55, 60, 68]
        )
    );
}

#[test]
fn a_comparison_of_two_types_is_a_site_and_one_with_a_written_type_is_not() {
    assert_eq!(
        sites_of("type-equality.tql", "type_equality", "type_equality.rs.txt"),
        lines_of("type_equality.rs.txt", &[1, 2, 3, 4, 5, 5])
    );
}

#[test]
fn a_rank_made_by_path_or_value_or_under_a_rename_is_a_site() {
    assert_eq!(
        sites_of("rank-mints.tql", "rank_mints", "rank_mints.rs.txt"),
        lines_of("rank_mints.rs.txt", &[1, 2, 3, 4])
    );
}

#[test]
fn a_host_lock_by_path_import_glob_or_rename_outside_test_code_is_a_site() {
    assert_eq!(
        sites_of("host-locks.tql", "host_locks", "host_locks.rs.txt"),
        lines_of("host_locks.rs.txt", &[1, 2, 3, 4, 5, 6, 12, 22, 22, 24, 26])
    );
}

#[test]
fn a_stamp_mint_or_a_stamped_commit_by_path_value_method_or_rename_is_a_site() {
    assert_eq!(
        sites_of("stamp-mints.tql", "stamp_mints", "stamp_mints.rs.txt"),
        lines_of("stamp_mints.rs.txt", &[1, 2, 3, 4, 5, 6, 7])
    );
}

#[test]
fn a_read_past_the_statements_store_is_a_site_but_those_known() {
    assert_eq!(
        sites_of("raw-reads.tql", "raw_reads", "raw_reads.rs.txt"),
        lines_of("raw_reads.rs.txt", &[2, 3, 4, 5, 6])
    );
}

#[test]
fn a_raw_id_decode_by_path_qualified_path_value_macro_argument_rename_or_alias_is_a_site() {
    assert_eq!(
        sites_of("from-raw.tql", "from_raw", "fromraw.rs.txt"),
        lines_of("fromraw.rs.txt", &[1, 2, 4, 5, 6, 7, 10, 11])
    );
}

#[test]
fn an_id_from_raw_from_le_bytes_or_offset_from_a_constant_by_any_path_value_macro_argument_generic_macro_rename_or_alias_outside_a_test_gate_is_a_site()
 {
    assert_eq!(
        sites_of("id-from-raw.tql", "id_from_raw", "id_from_raw.rs.txt"),
        lines_of(
            "id_from_raw.rs.txt",
            &[
                1, 2, 4, 5, 6, 7, 8, 27, 30, 31, 32, 33, 36, 47, 48, 49, 52, 57, 58, 59, 60, 63
            ]
        )
    );
}

#[test]
fn a_position_reference_built_outside_type_def_by_path_value_macro_argument_self_rename_or_alias_is_a_site()
 {
    assert_eq!(
        sites_of("refs-new.tql", "refs_new", "refsnew.rs.txt"),
        lines_of("refsnew.rs.txt", &[1, 2, 4, 5, 6, 7, 8, 22, 27, 32, 50])
    );
}

#[test]
fn an_engine_module_spelled_in_a_const_pattern_comparison_or_list_is_a_site() {
    assert_eq!(
        sites_of("engine.tql", "engine_names", "engine.rs.txt"),
        lines_of(
            "engine.rs.txt",
            &[1, 2, 3, 5, 6, 7, 8, 9, 12, 13, 14, 15, 16]
        )
    );
}

#[test]
fn an_open_helper_closure_macro_or_alias_is_a_site_once_and_a_function_marked_test_is_not() {
    assert_eq!(
        sites_of("simtest.tql", "sim_test_opens", "tests/simtest.rs.txt"),
        lines_of("tests/simtest.rs.txt", &[1, 4, 7, 10, 15, 16, 27, 30, 31])
    );
}

#[test]
fn every_loose_refusal_form_is_a_site_and_the_test_file_forms_only_in_a_test_file() {
    assert_eq!(
        sites_of(
            "loose-refusals.tql",
            "loose_refusals",
            "tests/loose_refusals.rs.txt"
        ),
        lines_of(
            "tests/loose_refusals.rs.txt",
            &[
                1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 15, 18, 22, 25, 26, 27, 28, 29, 31
            ]
        )
    );
    assert_eq!(
        sites_of(
            "loose-refusals.tql",
            "loose_refusals",
            "loose_refusals.rs.txt"
        ),
        lines_of(
            "loose_refusals.rs.txt",
            &[3, 4, 5, 6, 9, 10, 11, 12, 13, 22, 25, 26, 27, 28, 29, 31]
        )
    );
}

#[test]
fn a_seed_or_case_loop_over_fixed_bounds_in_a_test_is_a_site_and_one_a_profile_sizes_is_not() {
    assert_eq!(
        sites_of(
            "literal-sweeps.tql",
            "literal_sweeps",
            "tests/literal_sweeps.rs.txt"
        ),
        lines_of("tests/literal_sweeps.rs.txt", &[2, 3, 4, 5, 6, 7, 8, 9, 12])
    );
    assert_eq!(
        sites_of(
            "literal-sweeps.tql",
            "literal_sweeps",
            "literal_sweeps.rs.txt"
        ),
        lines_of("literal_sweeps.rs.txt", &[7])
    );
}

#[test]
fn a_panic_by_any_path_macro_or_diverging_function_is_a_decode_panic_and_one_in_a_const_value_only_inside_a_closure_or_function()
 {
    let decode = rule("structure.tql", &[("decode_panics", Kind::Ratchet)]);
    let files = fixture_paths(&["decode.rs.txt"]);
    let output = query(repository(), "structure.tql", &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(
        &decode,
        &BTreeSet::from(["adtb_decode_panics"]),
        &output,
        &mut tally,
    )
    .expect("the fixture parses");
    assert_eq!(
        tally.counts,
        counts(&[("decode_panics", "xtask/src/lint/fixtures/decode.rs.txt", 13)])
    );
}

#[test]
fn every_house_row_reads_block_comments_doc_attributes_and_the_other_spellings() {
    let house = rule(
        "house.tql",
        &[
            ("em-dash", Kind::Zero),
            ("bold", Kind::Zero),
            ("section-sign", Kind::Zero),
            ("rule-id", Kind::Zero),
            ("doc-verb", Kind::Zero),
            ("expect-reason", Kind::Zero),
        ],
    );
    let files = fixture_paths(&["house.rs.txt"]);
    let output = query(repository(), "house.tql", &files, 1).expect("tql exits 0");
    let mut tally = Tally::default();
    apply(&house, &BTreeSet::new(), &output, &mut tally).expect("the fixture parses");
    let file = "xtask/src/lint/fixtures/house.rs.txt";
    let mut expected: Vec<String> = [
        (1, "em-dash"),
        (2, "em-dash"),
        (3, "em-dash"),
        (4, "bold"),
        (5, "bold"),
        (6, "section-sign"),
        (7, "rule-id"),
        (8, "doc-verb"),
        (9, "doc-verb"),
        (10, "bold"),
        (11, "expect-reason"),
        (12, "expect-reason"),
        (13, "expect-reason"),
        (14, "em-dash"),
    ]
    .iter()
    .map(|(line, row)| format!("{file}:{line}: {row}"))
    .collect();
    expected.sort();
    assert_eq!(sorted_lines(&tally.findings), expected);
}

const SIZE_ROWS: &[&str] = &["size_expects", "wide_size_expects", "split_reasons"];

#[test]
fn each_size_lint_named_in_an_expect_allow_or_cfg_attr_is_a_site_once_per_name() {
    assert_eq!(
        sites_among(
            "size-expects.tql",
            SIZE_ROWS,
            "size_expects",
            "size_expects.rs.txt"
        ),
        lines_of("size_expects.rs.txt", &[1, 2, 3, 3, 4, 5, 10])
    );
}

#[test]
fn a_size_lint_expected_or_allowed_anywhere_but_on_one_function_or_a_clippy_group_anywhere_is_a_wide_site()
 {
    assert_eq!(
        sites_among(
            "size-expects.tql",
            SIZE_ROWS,
            "wide_size_expects",
            "wide_size_expects.rs.txt"
        ),
        lines_of(
            "wide_size_expects.rs.txt",
            &[1, 6, 6, 10, 15, 26, 27, 30, 32, 33, 33, 35]
        )
    );
}

#[test]
fn a_reason_that_names_a_threshold_or_only_promises_a_split_is_a_site_and_one_naming_what_must_change_is_not()
 {
    assert_eq!(
        sites_among(
            "size-expects.tql",
            SIZE_ROWS,
            "split_reasons",
            "split_reasons.rs.txt"
        ),
        lines_of(
            "split_reasons.rs.txt",
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 23, 24]
        )
    );
}

#[test]
fn each_from_of_a_store_type_by_path_import_rename_into_or_from_macro_is_a_site() {
    assert_eq!(
        sites_of("store-froms.tql", "store_froms", "store_froms.rs.txt"),
        lines_of(
            "store_froms.rs.txt",
            &[5, 6, 7, 8, 9, 10, 11, 12, 13, 20, 20, 20]
        )
    );
}

#[test]
fn each_match_naming_the_kernel_kind_by_path_import_or_rename_is_a_site_and_another_kind_is_not() {
    assert_eq!(
        sites_of("kind-matches.tql", "kind_matches", "kind_matches.rs.txt"),
        lines_of("kind_matches.rs.txt", &[4, 5, 6, 7, 11, 11])
    );
    assert_eq!(
        sites_of("kind-matches.tql", "kind_matches", "kind_other.rs.txt"),
        Vec::<String>::new()
    );
}

#[test]
fn each_partial_dispatch_on_the_kernel_form_by_path_import_or_rename_is_a_site_and_a_full_match_is_not()
 {
    assert_eq!(
        sites_of("kind-matches.tql", "kind_matches", "kind_forms.rs.txt"),
        lines_of("kind_forms.rs.txt", &[5, 6, 8, 9, 10, 11, 12, 13, 17])
    );
}

#[test]
fn each_broken_variant_named_as_a_value_imported_or_renamed_outside_a_pattern_is_a_site() {
    assert_eq!(
        sites_of("api-broken.tql", "api_broken", "api_broken.rs.txt"),
        lines_of("api_broken.rs.txt", &[1, 2, 5, 6, 7, 8, 9])
    );
}

#[test]
fn each_schema_refusal_built_renamed_or_written_in_a_macro_outside_its_gate_is_a_site() {
    assert_eq!(
        sites_of(
            "schema-refusals.tql",
            "schema_refusals",
            "schema_refusals.rs.txt"
        ),
        lines_of("schema_refusals.rs.txt", &[1, 2, 3, 6, 7, 9])
    );
}

#[test]
fn each_internal_corrupt_or_storage_failure_built_renamed_or_written_in_a_macro_outside_a_test_gate_is_a_site()
 {
    assert_eq!(
        sites_of("error-causes.tql", "error_causes", "error_causes.rs.txt"),
        lines_of("error_causes.rs.txt", &[1, 2, 3, 4, 5, 6, 7, 14, 15])
    );
}

#[test]
fn each_naming_of_the_unchecked_write_of_a_restore_outside_a_test_gate_is_a_site() {
    assert_eq!(
        sites_of("restored-rows.tql", "restored_rows", "restored_rows.rs.txt"),
        lines_of("restored_rows.rs.txt", &[1, 2, 3, 4, 5])
    );
}

#[test]
fn each_damage_built_as_a_value_or_renamed_is_a_site_and_one_compared_matched_or_under_a_test_gate_is_not()
 {
    assert_eq!(
        sites_of("damage-builds.tql", "damage_builds", "damage_builds.rs.txt"),
        lines_of("damage_builds.rs.txt", &[1, 2, 3, 4, 5, 6, 15, 16, 17])
    );
}

#[test]
fn each_sort_or_ordered_collect_of_key_fields_is_a_site_and_one_of_other_names_is_not() {
    assert_eq!(
        sites_of("key-order.tql", "key_orders", "key_orders.rs.txt"),
        lines_of(
            "key_orders.rs.txt",
            &[
                1, 2, 3, 4, 5, 6, 7, 13, 14, 15, 16, 17, 18, 20, 21, 22, 23, 24, 25
            ]
        )
    );
}

/// Each fixture holds the sites its query allows the file, then one more.
#[test]
fn a_site_beside_the_one_each_function_of_a_known_file_is_allowed_is_a_site() {
    let files = [
        ("error", "adtb/src/api/cause", vec![4, 5]),
        ("restored", "adtb/src/write/restore", vec![2]),
        ("restored", "adtb/src/api/dump", vec![2]),
        ("damage", "adtb-store/src/mvcc/clog", vec![3]),
        ("damage", "adtb-store/src/faults/armed", vec![2]),
        ("key", "adtb-lang/src/schema/ty", vec![2]),
        ("key", "adtb-lang/src/evolve/ctor/mod", vec![2]),
        ("key", "adtb-lang/src/translate/walk", vec![2]),
    ];
    for (rule, file, lines) in files {
        let (query, row) = match rule {
            "error" => ("error-causes.tql", "error_causes"),
            "restored" => ("restored-rows.tql", "restored_rows"),
            "damage" => ("damage-builds.tql", "damage_builds"),
            _ => ("key-order.tql", "key_orders"),
        };
        let name = format!("known/crates/{file}.rs.txt");
        assert_eq!(sites_of(query, row, &name), lines_of(&name, &lines));
    }
}

#[test]
fn each_visible_child_module_of_a_file_is_a_site_unless_a_test_gate_marks_it() {
    assert_eq!(
        sites_of("facades.tql", "module_facades", "facades.rs.txt"),
        lines_of("facades.rs.txt", &[1, 2, 3, 4, 7, 9, 10])
    );
}

#[test]
fn each_star_of_a_visible_use_is_a_site_and_a_private_use_is_not() {
    assert_eq!(
        sites_of(
            "glob-reexports.tql",
            "glob_reexports",
            "glob_reexports.rs.txt"
        ),
        lines_of("glob_reexports.rs.txt", &[1, 2, 3, 4, 5, 10, 18])
    );
}

#[test]
fn each_parameter_of_a_function_that_is_a_tuple_or_taken_apart_as_one_is_a_site() {
    assert_eq!(
        sites_of(
            "tuple-parameters.tql",
            "tuple_parameters",
            "tuple_parameters.rs.txt"
        ),
        lines_of(
            "tuple_parameters.rs.txt",
            &[1, 2, 3, 4, 5, 6, 9, 14, 17, 20, 36, 37]
        )
    );
}
