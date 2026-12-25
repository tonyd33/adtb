use std::sync::Arc;

use adtb_lang::pattern::Pattern;
use adtb_lang::textual::{self, Form};

use super::super::value::Val;
use super::super::{Error, Fault};
use super::unicode::{self, Case, Collator};
use super::{mistyped, text};

#[derive(Clone, Debug)]
pub(crate) enum TextOp {
    ConcatText,
    ConcatBytes,
    BytesLen,
    ScalarLen,
    StartsWith,
    EndsWith,
    Contains,
    ToBytes,
    Utf8,
    GraphemeLen,
    Case(Case),
    Matches(Arc<Pattern>),
    Collate(Arc<Collator>),
    ParseUuid,
    ToText(Arc<Form>),
    Print(Arc<Form>),
    Parse(Arc<Form>),
}

impl TextOp {
    pub(super) fn apply(&self, xs: &[&Val]) -> Result<Result<Val, Fault>, Error> {
        let v = match self {
            TextOp::ConcatText => {
                let (a, b) = (text(xs[0])?, text(xs[1])?);
                let joined = format!("{a}{b}");
                // NFC text followed by NFC text that starts with ASCII is NFC.
                if b.chars().next().is_none_or(|c| c.is_ascii()) {
                    Val::Text(Arc::from(joined))
                } else {
                    Val::Text(Arc::from(unicode::nfc(&joined)))
                }
            }
            TextOp::ConcatBytes => {
                let mut out = bytes(xs[0])?.to_vec();
                out.extend_from_slice(bytes(xs[1])?);
                Val::Bytes(Arc::from(out))
            }
            TextOp::BytesLen => length(match xs[0] {
                Val::Text(t) => t.len(),
                other => bytes(other)?.len(),
            }),
            TextOp::ScalarLen => length(text(xs[0])?.chars().count()),
            TextOp::StartsWith => Val::bool(text(xs[0])?.starts_with(text(xs[1])?)),
            TextOp::EndsWith => Val::bool(text(xs[0])?.ends_with(text(xs[1])?)),
            TextOp::Contains => Val::bool(text(xs[0])?.contains(text(xs[1])?)),
            TextOp::ToBytes => Val::Bytes(Arc::from(text(xs[0])?.as_bytes())),
            TextOp::Utf8 => match std::str::from_utf8(bytes(xs[0])?) {
                Ok(t) => Val::some(Val::text(&unicode::nfc(t))),
                Err(_) => Val::none(),
            },
            TextOp::GraphemeLen => length(unicode::graphemes(text(xs[0])?)),
            TextOp::Case(c) => Val::Text(Arc::from(unicode::case(text(xs[0])?, *c))),
            TextOp::Matches(p) => Val::bool(p.is_match(text(xs[0])?)),
            TextOp::Collate(c) => Val::SortKey(Arc::from(c.key(text(xs[0])?))),
            TextOp::ParseUuid => match textual::parse_uuid(text(xs[0])?) {
                Some(b) => Val::Bytes(Arc::from(b)),
                None => return Ok(Err(Fault::InvalidText)),
            },
            TextOp::ToText(f) => Val::Text(Arc::from(textual::to_text(xs[0], f)?)),
            TextOp::Print(f) => Val::Text(Arc::from(textual::print(xs[0], f)?)),
            TextOp::Parse(f) => match textual::parse(text(xs[0])?, f) {
                Ok(v) => Val::some(v),
                Err(_) => Val::none(),
            },
        };
        Ok(Ok(v))
    }
}

fn bytes(v: &Val) -> Result<&[u8], Error> {
    match v {
        Val::Bytes(b) | Val::SortKey(b) => Ok(b),
        other => Err(mistyped("bytes", other)),
    }
}

/// Returns the length `n` as an `I64` value.
fn length(n: usize) -> Val {
    Val::Int(i64::try_from(n).expect("a length in memory fits an i64"))
}
