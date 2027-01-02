use std::collections::BTreeSet;

use adtb_exec::exec::Allotment;
use adtb_lang::evolve::Source;
use adtb_testkit::wire_values::{Asked, gen_type, gen_value};
use adtb_testkit::{Rng, profile};
use adtb_wire::wire::{Limits, Reader, Space, Type, Writer, decode, encode};

use super::{copied, from_wire, structure};

/// Contract: a set read from the wire with its type, and the engine's copy of it, take no more memory
/// together than is asked for before. For the values that is at most [`Allotment::COPIES`] times what
/// their call counts for while it waits.
#[test]
fn both_copies_of_a_value_take_what_is_asked_for_and_at_most_three_times_what_its_call_waits_with()
{
    let limits = Limits {
        bytes: 1 << 20,
        items: 1 << 16,
    };
    let schema = (Source::default().schema()).expect("the prelude builds");
    let mut copies = 0;
    for seed in 0..profile::deep(400) {
        let mut rng = Rng::new(seed);
        let elem = gen_type(&mut rng, 1);
        let mut rows = BTreeSet::new();
        for _ in 0..*rng.pick(&[1, 5, 9, 12, 100, 1100]) {
            let mut w = Writer::new();
            encode(&elem, &gen_value(&mut rng, &elem), &mut w).expect("a value of its type");
            rows.insert(w.into_bytes());
        }
        let ty = Type::Set(Box::new(elem));
        let mut w = Writer::new();
        ty.write(&mut w).expect("the type is described");
        w.uvarint(rows.len() as u64);
        rows.iter().for_each(|row| w.fixed(row));
        let (bytes, taken) = (w.into_bytes(), structure(&ty));
        let read = |asked: &Asked| {
            let mut r = Reader::new(&bytes, limits).within(asked);
            let ty = Type::read(&mut r).expect("the type reads");
            let types = asked.0.get();
            let v = decode(&ty, &mut r).expect("the set reads");
            asked.take(copied(&v)).expect("no bound");
            (from_wire(&schema, &taken, &ty, &v), types)
        };
        read(&Asked::default());

        let asked = Asked::default();
        let before = adtb_heap_cap::live();
        adtb_heap_cap::take_peak();
        let (made, types) = read(&asked);
        let took = adtb_heap_cap::take_peak() - before;
        let asked = asked.0.get();
        assert!(
            took <= asked,
            "seed {seed}: {took} of {asked} bytes: {ty:?}"
        );
        if let Some(made) = made {
            let most = Allotment::COPIES * made.size();
            assert!(asked - types <= most, "seed {seed}: {asked} bytes: {ty:?}");
            copies += usize::from(rows.len() > 64);
        }
    }
    profile::assert_reached("large sets copied", copies, 10);
}
