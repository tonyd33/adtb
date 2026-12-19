//! Which code compiles only for tests: code under a `cfg` that implies `test` or the feature
//! `testing`.

use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::{Attribute, Expr, ImplItem, Item, Meta, Token, TraitItem};

/// Returns whether `attrs` compile what they annotate only for tests: a `cfg` that implies `test`
/// or the feature `testing`. A `cfg` that does not parse implies neither.
pub(crate) fn gated(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .filter_map(|attr| attr.parse_args::<Meta>().ok())
        .any(|meta| for_tests(&meta))
}

/// Returns whether a `cfg` among `attrs` names the feature `testing` anywhere in its predicate
/// under an even number of `not`, or does not parse.
pub(crate) fn names_testing(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .any(|attr| {
            attr.parse_args::<Meta>()
                .map_or(true, |meta| testing_in(&meta, false))
        })
}

fn testing_in(meta: &Meta, negated: bool) -> bool {
    match meta {
        Meta::Path(_) => false,
        Meta::NameValue(pair) => {
            !negated
                && pair
                    .path
                    .get_ident()
                    .is_some_and(|i| i.unraw() == "feature")
                && matches!(&pair.value, Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) if s.value() == "testing")
        }
        Meta::List(list) => {
            let negated = negated != list.path.get_ident().is_some_and(|i| i.unraw() == "not");
            list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .map_or(true, |arms| arms.iter().any(|arm| testing_in(arm, negated)))
        }
    }
}

fn for_tests(meta: &Meta) -> bool {
    let arms = |list: &syn::MetaList| {
        list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .map(|arms| arms.into_iter().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::NameValue(pair) => {
            pair.path.is_ident("feature")
                && matches!(&pair.value, Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) if s.value() == "testing")
        }
        Meta::List(list) if list.path.is_ident("all") => arms(list).iter().any(for_tests),
        Meta::List(list) if list.path.is_ident("any") => {
            let arms = arms(list);
            !arms.is_empty() && arms.iter().all(for_tests)
        }
        Meta::List(_) => false,
    }
}

/// Returns the attributes of `item`, none for a kind of item without them.
pub(crate) fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

/// Returns the attributes of `item`, none for a kind of item without them.
pub(crate) fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
    match item {
        ImplItem::Const(i) => &i.attrs,
        ImplItem::Fn(i) => &i.attrs,
        ImplItem::Type(i) => &i.attrs,
        ImplItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

/// Returns the attributes of `item`, none for a kind of item without them.
pub(crate) fn trait_item_attrs(item: &TraitItem) -> &[Attribute] {
    match item {
        TraitItem::Const(i) => &i.attrs,
        TraitItem::Fn(i) => &i.attrs,
        TraitItem::Type(i) => &i.attrs,
        TraitItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

/// Returns the attributes of `expr`, none for a kind of expression without them.
pub(crate) fn expr_attrs(expr: &Expr) -> &[Attribute] {
    macro_rules! attrs_of {
        ($($kind:ident),*) => {
            match expr {
                $(Expr::$kind(e) => &e.attrs,)*
                _ => &[],
            }
        };
    }
    attrs_of!(
        Array, Assign, Async, Await, Binary, Block, Break, Call, Cast, Closure, Const, Continue,
        Field, ForLoop, Group, If, Index, Infer, Let, Lit, Loop, Macro, Match, MethodCall, Paren,
        Path, Range, RawAddr, Reference, Repeat, Return, Struct, Try, TryBlock, Tuple, Unary,
        Unsafe, While, Yield
    )
}
