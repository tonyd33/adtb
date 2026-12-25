//! Define source spans and diagnostics.

use std::fmt;
use std::ops::Range;

mod file_id;

pub use file_id::FileId;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Span {
        Span {
            start: start as u32,
            end: end as u32,
        }
    }

    pub fn to(self, other: Span) -> Span {
        Span {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    pub fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }
}

impl fmt::Debug for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.start, self.end)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagKind {
    Invalid,
    Denied,
    /// A body expands past this build's limits; the qualified name of the declaration it belongs
    /// to, `None` for ad hoc text or a registered body.
    PastLimits {
        object: Option<String>,
    },
    /// The text spent past its allowance; every later charge of it fails too.
    Spent,
    /// A guarantee of the checker or the normaliser does not hold.
    Internal,
    /// A lookup reached a name a refused declaration left poisoned; nothing reports it.
    Poisoned,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diag {
    pub span: Span,
    pub message: String,
    pub kind: DiagKind,
}

/// A 1-based line and column, the column counted in characters (Unicode scalar values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

impl Diag {
    pub fn new(span: Span, message: impl Into<String>) -> Diag {
        Diag {
            span,
            message: message.into(),
            kind: DiagKind::Invalid,
        }
    }

    pub(crate) fn internal(span: Span, message: impl Into<String>) -> Diag {
        Diag {
            span,
            message: message.into(),
            kind: DiagKind::Internal,
        }
    }

    pub(crate) fn denied(span: Span, message: impl Into<String>) -> Diag {
        Diag {
            span,
            message: message.into(),
            kind: DiagKind::Denied,
        }
    }

    pub(crate) fn poisoned(span: Span) -> Diag {
        Diag {
            span,
            message: String::new(),
            kind: DiagKind::Poisoned,
        }
    }

    /// Returns where the span starts.
    pub fn line_col(&self, src: &str) -> LineCol {
        let upto = &src[..(self.span.start as usize).min(src.len())];
        let line = upto.matches('\n').count() + 1;
        let start = upto.rfind('\n').map_or(0, |i| i + 1);
        LineCol {
            line,
            col: upto[start..].chars().count() + 1,
        }
    }

    pub fn render(&self, src: &str) -> String {
        let LineCol { line, col } = self.line_col(src);
        format!("{line}:{col}: {}", self.message)
    }
}

/// A diagnostic in one of several source files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiag {
    pub file: FileId,
    pub diag: Diag,
}
