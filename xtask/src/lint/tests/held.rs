use super::tests::rule;
use super::*;

/// The edits the search makes, in this order.
const EDITS: [&str; 12] = [
    "first run",
    "none",
    "text",
    "new file",
    "a gate of a module",
    "swapped files",
    "query",
    "module",
    "torn records",
    "undone while it ran",
    "unparsed",
    "removed file",
];

const KINDS: [&str; 3] = ["function_item", "struct_item", "enum_item"];

/// A tree with queries and sources, removed on drop.
struct Tree(Workspace);

impl Tree {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("xtask-lint-held-{}", std::process::id()));
        let target = root.join("target");
        let tree = Self(Workspace { root, target });
        tree.write("lint/counts.tql", &counts(KINDS[0]));
        tree.write("lint/Wanted.tql", &module(KINDS[0]));
        let imports = "import Wanted (wanted);\nmain = wanted | arr range;\n";
        tree.write("lint/imports.tql", imports);
        let named = "in_b n = case filename n of { Just f -> f ~ r\"/b\\.rs$\"; Nothing -> False; };\n\
                     main = descendants_of_kind :function_item | keep in_b | arr range;\n";
        tree.write("lint/named.tql", named);
        tree.write(&of("lib.rs"), "mod a;\nmod b;\nfn f() {}\n");
        for name in ["a", "b", "c"] {
            let text = format!("fn {name}() {{}}\nstruct S;\n");
            tree.write(&of(&format!("{name}.rs")), &text);
        }
        tree
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.root.join(file);
        std::fs::create_dir_all(path.parent().expect("a file under a directory"))
            .expect("the tree is written");
        std::fs::write(&path, text).expect("the tree is written");
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.0.root.join(file)).expect("the tree is read")
    }

    /// Make `edit` where it changes one source, on `file`, and to `text`.
    fn edit(&self, edit: &str, file: &str, text: &str, below: &mut impl FnMut(usize) -> usize) {
        match edit {
            "first run" | "none" => {}
            "text" | "undone while it ran" => self.write(file, text),
            "new file" => self.write(&of("d.rs"), text),
            "a gate of a module" => {
                let library = self.read(&of("lib.rs"));
                self.write(&of("lib.rs"), &format!("#[cfg(test)]\n{library}"));
            }
            "swapped files" => {
                let [b, c] = ["b.rs", "c.rs"].map(|file| self.read(&of(file)));
                self.write(&of("b.rs"), &c);
                self.write(&of("c.rs"), &b);
            }
            "query" => self.write("lint/counts.tql", &counts(KINDS[1 + below(2)])),
            "module" => self.write("lint/Wanted.tql", &module(KINDS[1 + below(2)])),
            "torn records" => {
                let dir = self.0.target.join("nodes/held");
                for record in std::fs::read_dir(&dir).expect("records are kept") {
                    let path = record.expect("a record is listed").path();
                    let whole = std::fs::read(&path).expect("a record is read");
                    std::fs::write(&path, &whole[..below(whole.len())]).expect("it is torn");
                }
            }
            "unparsed" => self.write(file, "fn (\n"),
            "removed file" => {
                std::fs::remove_file(self.0.root.join(of("d.rs"))).expect("it is removed");
            }
            _ => unreachable!("{edit} is an edit"),
        }
    }

    /// Returns what `rules` find with the results held, how many ran, and how many there are.
    ///
    /// Fail when a whole run finds anything else.
    fn compared(&self, rules: &[Rule], at: &str) -> (Result<Tally, String>, usize, usize) {
        let root = &self.0.root;
        let files = rule_files(root, rules).expect("each rule has files");
        let whole = tally(root, rules, &files, None);
        let mut held = held(&self.0, rules, &files).expect("the records open");
        let found = tally(root, rules, &files, Some(&mut held));
        assert_eq!(found, whole, "{at}");
        let ran = held.added();
        held.keep().expect("the results are kept");
        (found, ran, files.iter().map(BTreeSet::len).sum())
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0.root) {
            eprintln!("the tree {} stays: {e}", self.0.root.display());
        }
    }
}

fn of(file: &str) -> String {
    format!("crates/a/src/{file}")
}

fn counts(kind: &str) -> String {
    format!("main = do {{ n <- collect (descendants_of_kind :{kind}) | arr length; return n; }};\n")
}

fn module(kind: &str) -> String {
    format!("module Wanted (wanted) for rust;\nwanted = descendants_of_kind :{kind};\n")
}

#[test]
fn a_run_on_held_results_finds_what_a_whole_run_does_after_each_edit() {
    let tree = Tree::new();
    let about = |query: &str, row: &str, kind, include: &[&str], within| Rule {
        include: include.iter().map(|file| of(file)).collect(),
        within,
        ..rule(query, &[(row, kind)])
    };
    let shipped = Some(Within::Shipped);
    // The last is the only one that reads the sources for their gates.
    let rules = [
        about("counts.tql", "counted", Kind::Ratchet, &["*.rs"], None),
        about("imports.tql", "imported", Kind::Zero, &["*.rs"], None),
        about(
            "imports.tql",
            "again",
            Kind::Zero,
            &["b.rs", "lib.rs"],
            None,
        ),
        about("named.tql", "named", Kind::Zero, &["*.rs"], None),
        about("counts.tql", "shipped", Kind::Ratchet, &["*.rs"], shipped),
    ];
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed >> 33).expect("31 bits fit") % n
    };
    let (mut reused, mut outcomes) = (0, BTreeSet::new());
    for edit in EDITS {
        let file = of(["a.rs", "b.rs", "c.rs"][below(3)]);
        let before = tree.read(&file);
        let text = format!("fn n() {{}}\nenum E {{}}\n{before}");
        tree.edit(edit, &file, &text, &mut below);
        if edit == "unparsed" {
            let (found, _, _) = tree.compared(&rules[..4], edit);
            let refused = format!(
                "lint: rule 0 (counts.tql): tql cannot parse 1 files:\n{file}:1: does not parse"
            );
            assert_eq!(found, Err(refused));
            tree.write(&file, &before);
        }
        if edit == "undone while it ran" {
            let root = &tree.0.root;
            let files = rule_files(root, &rules).expect("each rule has files");
            let mut held = held(&tree.0, &rules, &files).expect("the records open");
            tree.write(&file, &before);
            tally(root, &rules, &files, Some(&mut held)).expect("every source parses");
            tree.write(&file, &text);
            assert!(held.added() > 0, "{edit}");
            held.keep().expect("the results are kept");
        }
        let (found, ran, all) = tree.compared(&rules, edit);
        println!("{edit}: ran {ran} of {all}");
        match edit {
            "first run" => assert_eq!(ran, 3 * 4, "a second rule of a query runs nothing"),
            "none" => assert_eq!(ran, 0),
            _ => {}
        }
        reused += usize::from(ran < all);
        outcomes.insert(format!("{found:?}"));
    }
    println!("{reused} runs reused a result, {} outcomes", outcomes.len());
    assert!(reused >= 9 && outcomes.len() >= 6);
}
