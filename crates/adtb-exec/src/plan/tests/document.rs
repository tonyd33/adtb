use adtb_lang::ids::{CatCtorId, Stored};
use adtb_testkit::Rng;

use crate::plan::explain::{Actual, Arm, Node, Pruned};

/// Characters a drawn text takes: plain, escaped by the writer and outside ASCII.
const CHARS: &[char] = &[
    'a', 'Z', '0', ' ', '"', '\\', '\n', '\r', '\t', '\u{1}', '/', 'é', '→',
];

fn text(rng: &mut Rng) -> String {
    (0..rng.below(6)).map(|_| *rng.pick(CHARS)).collect()
}

fn ctor(rng: &mut Rng) -> Option<CatCtorId> {
    (rng.below(3) > 0).then(|| Stored::<CatCtorId>::new(rng.next_u64() >> 1).id())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "permanent: an estimate is any finite number"
)]
fn node(rng: &mut Rng, depth: u32, reached: &mut [u32; 6]) -> Node {
    let mut n = Node::new(&text(rng), text(rng), Vec::new());
    if rng.below(2) == 0 {
        reached[0] += 1;
        let x = rng.next_u64() as f64 / ((rng.below(1000) + 1) as f64);
        n = n.estimated(Some(if rng.below(4) == 0 { -x } else { x }));
    }
    if depth < 3 {
        for _ in 0..rng.below(3) {
            reached[1] += 1;
            n.children.push(node(rng, depth + 1, reached));
        }
        for _ in 0..rng.below(3) {
            reached[2] += 1;
            let child = node(rng, depth + 1, reached);
            n.arms.push(Arm {
                ctor: ctor(rng),
                name: text(rng),
                child,
            });
        }
    }
    for _ in 0..rng.below(3) {
        reached[3] += 1;
        n.pruned.push(Pruned {
            ctor: ctor(rng),
            name: text(rng),
            at_start: rng.below(2) == 0,
        });
    }
    if rng.below(2) == 0 {
        reached[4] += 1;
        n = n.reading((0..=rng.below(2)).map(|_| text(rng)).collect());
    }
    if rng.below(2) == 0 {
        reached[5] += 1;
        n.actual = Some(Actual {
            rows: rng.next_u64(),
            loops: rng.below(10),
            time_us: rng.next_u64() >> 3,
            storage: text(rng),
        });
    }
    n
}

/// A document reads back as holding the node that wrote it and no other: a node of other
/// estimates or actuals differs from it, and shares its shape.
#[test]
fn a_plan_document_holds_the_node_it_was_written_from_and_no_other() {
    let mut rng = Rng::new(0x0d0c_0001);
    let mut reached = [0u32; 6];
    let mut last = Node::new("Scan", String::new(), Vec::new());
    for i in 0..400 {
        let n = node(&mut rng, 0, &mut reached);
        let extra = [(
            "replanned",
            crate::plan::explain::json_text(&text(&mut rng)),
        )];
        let members: &[(&str, String)] = if i % 2 == 0 { &extra } else { &[] };
        let document = n.document(members);
        assert_eq!(
            Some(true),
            n.written(&document, false),
            "draw {i}: {document}"
        );
        assert_eq!(
            Some(true),
            n.written(&document, true),
            "draw {i}: {document}"
        );
        assert_eq!(
            Some(last == n),
            last.written(&document, false),
            "draw {i}: {document}"
        );
        let quarter = n.clone().estimated(Some(0.25)).document(&[]);
        let half = n.clone().estimated(Some(0.5));
        let held = (half.written(&quarter, false), half.written(&quarter, true));
        assert_eq!((Some(false), Some(true)), held, "draw {i}: {quarter}");
        last = n;
    }
    for (what, count) in ["estimate", "child", "arm", "pruned", "reads", "actual"]
        .iter()
        .zip(reached)
    {
        assert!(count >= 20, "the draws reach {what} only {count} times");
    }
}

/// A document of another format, or no JSON, holds no node; one naming a member this release
/// does not write holds another node.
#[test]
fn a_foreign_document_holds_no_node_and_a_foreign_member_another_node() {
    let n = Node::new("Scan", "users.User", Vec::new());
    let document = n.document(&[]);
    let unread = [
        document.replace("\"format\": 1", "\"format\": 2"),
        document.replace("\"estimate\": null", "\"estimate\": true"),
        format!("{document} {{}}"),
        document[..document.len() - 1].to_string(),
    ];
    for (i, f) in unread.iter().enumerate() {
        assert_ne!(*f, document, "case {i} changes the document");
        assert_eq!(None, n.written(f, true), "case {i}: {f}");
    }
    let other = [
        document.replace("\"kind\"", "\"shape\""),
        document.replace("\"pruned\": []", "\"pruned\": [], \"cost\": 3"),
    ];
    for (i, f) in other.iter().enumerate() {
        assert_ne!(*f, document, "case {i} changes the document");
        assert_eq!(Some(false), n.written(f, true), "case {i}: {f}");
    }
}
