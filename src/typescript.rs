//! Dependency-free, best-effort TypeScript/TSX outlines.
//!
//! Entries use the Rust outline's `L{line} signature` convention and 500-character
//! limit. Declaration lines point at `interface`/`type`/`enum`/`class`/`function`
//! or `const`, not a preceding decorator/export. Method lines point at the name.
//! Bodies are omitted; type aliases retain their RHS. Inline memo/forwardRef
//! callbacks end in `…` with their wrapper parentheses closed.
//!
//! This is a lexical outline, not a TS compiler. Only file-level declarations
//! and direct class methods (including callable fields) are visited; namespaces,
//! interface members, destructured bindings and arbitrary HOC/import aliases are
//! intentionally not expanded. Regex-vs-division and JSX-vs-angle syntax use
//! expression-context heuristics. Exotic ambiguous syntax, escaped identifiers,
//! and invalid/unbalanced input may be omitted rather than guessed. Unterminated
//! literals/groups fail closed. Nesting in templates/JSX is bounded at 64.

mod extract;
mod lexer;
mod parser;
#[cfg(test)]
mod tests;

use lexer::{LexState, Scanner};
use parser::Parser;

/// Extract concise top-level TS/TSX declarations in source order.
#[must_use]
pub(crate) fn symbols(source: &str) -> Vec<crate::symbols::Symbol> {
    let mut scanner = Scanner { source, pos: 0 };
    let mut state = LexState::default();
    let mut tokens = Vec::new();
    while let Some(token) = scanner.next(&mut state, 0) {
        tokens.push(token);
    }
    let parser = Parser::new(source, tokens);
    let mut output = Vec::new();
    let mut i = 0;
    while i < parser.tokens.len() {
        let next = parser.declaration(i, &mut output);
        // Always make progress, including on incomplete editor buffers.
        i = next
            .unwrap_or_else(|| parser.statement_end(i, parser.tokens.len()))
            .max(i + 1);
    }
    output
}
