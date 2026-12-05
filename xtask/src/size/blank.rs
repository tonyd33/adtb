//! A production source with the code it compiles only for tests blanked out, so the tool counts
//! only its production tokens.

use std::ops::Range;

use syn::spanned::Spanned;
use syn::visit::Visit;

use crate::cfg::{expr_attrs, gated, impl_item_attrs, item_attrs, trait_item_attrs};

/// The byte ranges of the nodes a parsed source compiles only for tests, outermost only.
#[derive(Default)]
pub(super) struct TestCode {
    ranges: Vec<Range<usize>>,
}

impl TestCode {
    fn skip(&mut self, node: &impl Spanned) {
        let range = node.span().byte_range();
        if !range.is_empty() {
            self.ranges.push(range);
        }
    }

    /// Returns `text` with each byte of the test code and of a comma after it, a newline aside,
    /// made a space, none when it holds no test code. A range indexes `text` at its offset plus
    /// `shift`.
    pub(super) fn blank(self, text: &str, shift: isize) -> Result<Option<String>, String> {
        if self.ranges.is_empty() {
            return Ok(None);
        }
        let mut bytes = text.as_bytes().to_vec();
        for range in self.ranges {
            let place = |at: usize| {
                at.checked_add_signed(shift)
                    .filter(|&at| at <= bytes.len())
                    .ok_or_else(|| format!("a node spanning {range:?} lies outside the source"))
            };
            let (start, mut end) = (place(range.start)?, place(range.end)?);
            let rest = &bytes[end..];
            let gap = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
            if rest.get(gap) == Some(&b',') {
                end += gap + 1;
            }
            for byte in &mut bytes[start..end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
        }
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| "blanking its test code split a character".to_owned())
    }
}

impl<'ast> Visit<'ast> for TestCode {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if gated(item_attrs(item)) {
            self.skip(item);
        } else {
            syn::visit::visit_item(self, item);
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if gated(impl_item_attrs(item)) {
            self.skip(item);
        } else {
            syn::visit::visit_impl_item(self, item);
        }
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if gated(trait_item_attrs(item)) {
            self.skip(item);
        } else {
            syn::visit::visit_trait_item(self, item);
        }
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        match stmt {
            syn::Stmt::Expr(expr, _) if gated(expr_attrs(expr)) => self.skip(stmt),
            _ => syn::visit::visit_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if gated(expr_attrs(expr)) {
            self.skip(expr);
        } else {
            syn::visit::visit_expr(self, expr);
        }
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if gated(&local.attrs) {
            self.skip(local);
        } else {
            syn::visit::visit_local(self, local);
        }
    }

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        if gated(&mac.attrs) {
            self.skip(mac);
        } else {
            syn::visit::visit_stmt_macro(self, mac);
        }
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if gated(&field.attrs) {
            self.skip(field);
        } else {
            syn::visit::visit_field(self, field);
        }
    }

    fn visit_field_value(&mut self, field: &'ast syn::FieldValue) {
        if gated(&field.attrs) {
            self.skip(field);
        } else {
            syn::visit::visit_field_value(self, field);
        }
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if gated(&variant.attrs) {
            self.skip(variant);
        } else {
            syn::visit::visit_variant(self, variant);
        }
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if gated(&arm.attrs) {
            self.skip(arm);
        } else {
            syn::visit::visit_arm(self, arm);
        }
    }
}
