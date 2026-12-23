//! The notices a server pushes on stream 0.

use adtb_wire::wire::{self, Ctor, Field, Limits, Reader, Type};

/// Returns the prelude sum `Notice`, its constructors with their ids.
fn notice() -> Type {
    let bundle = ("bundle", Type::Text);
    let at = ("at", Type::Instant);
    let ctors = [
        (109, "LeaseExpiring", vec![bundle.clone(), at.clone()]),
        (110, "ShuttingDown", vec![at]),
        (
            111,
            "ConstructorEnabled",
            vec![("relation", Type::Text), ("ctor", Type::Text)],
        ),
        (112, "BundleRetired", vec![bundle.clone()]),
        (
            113,
            "BlockingMigration",
            vec![bundle.clone(), ("version", Type::I64)],
        ),
        (114, "UpgradeRequired", vec![bundle]),
    ];
    let ctors = ctors.into_iter().map(|(tag, name, fields)| Ctor {
        tag,
        name: name.to_owned(),
        fields: (fields.into_iter())
            .map(|(name, ty)| Field {
                name: name.to_owned(),
                ty,
            })
            .collect(),
    });
    Type::Sum {
        name: "Notice".to_owned(),
        ctors: ctors.collect(),
    }
}

/// Check that `body` is a Push body: one value of the prelude sum `Notice`, as bytes.
///
/// Errors: those of the primitives and of decoding a value.
pub(crate) fn check(body: &[u8]) -> Result<(), wire::Error> {
    let limits = Limits {
        bytes: body.len(),
        items: body.len().saturating_add(1),
    };
    let mut r = Reader::new(body, limits);
    let value = r.bytes()?;
    r.finish()?;
    let mut v = Reader::new(value, limits);
    wire::decode(&notice(), &mut v)?;
    v.finish()
}
