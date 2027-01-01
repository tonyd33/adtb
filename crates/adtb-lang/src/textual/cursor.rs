use std::str::Chars;

use super::read::{P, ParseError};
use crate::lex::escape;

/// A reader of text in the textual syntax, its place always between two characters.
pub(super) struct Reader<'s> {
    src: &'s str,
    rest: Chars<'s>,
}

/// A place of a [`Reader`] to go back to.
#[derive(Clone)]
pub(super) struct Mark<'s>(Chars<'s>);

impl<'s> Reader<'s> {
    pub(super) fn new(src: &'s str) -> Reader<'s> {
        Reader {
            src,
            rest: src.chars(),
        }
    }

    pub(super) fn fail<T>(&self, message: impl Into<String>) -> P<T> {
        Err(ParseError {
            offset: self.src.len() - self.rest.as_str().len(),
            message: message.into(),
        })
    }

    pub(super) fn mark(&self) -> Mark<'s> {
        Mark(self.rest.clone())
    }

    /// Go back to `at` and fail there.
    pub(super) fn fail_at<T>(&mut self, at: Mark<'s>, message: impl Into<String>) -> P<T> {
        self.reset(at);
        self.fail(message)
    }

    pub(super) fn reset(&mut self, at: Mark<'s>) {
        self.rest = at.0;
    }

    /// Returns the text read since `at`.
    pub(super) fn since(&self, at: &Mark<'s>) -> &'s str {
        let from = at.0.as_str();
        &from[..from.len() - self.rest.as_str().len()]
    }

    pub(super) fn peek(&self) -> Option<char> {
        self.rest.clone().next()
    }

    /// Read the character an escape names, past its backslash, or why it names none.
    pub(super) fn escape(&mut self) -> Result<char, &'static str> {
        escape(&mut self.rest)
    }

    /// Consume the characters up to the first that is not `of` the run, and return them.
    pub(super) fn run(&mut self, of: impl Fn(char) -> bool) -> &'s str {
        let at = self.mark();
        self.rest = self.rest.as_str().trim_start_matches(of).chars();
        self.since(&at)
    }

    /// Consume `s` exactly, with no whitespace before it.
    pub(super) fn glued(&mut self, s: &str) -> bool {
        let rest = self.rest.as_str().strip_prefix(s);
        if let Some(rest) = rest {
            self.rest = rest.chars();
        }
        rest.is_some()
    }
}
