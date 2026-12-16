//! Token-level SQL utilities built on sqlparser's tokenizer.
//!
//! pgdelta tokenizes every source with sqlparser's PostgreSQL tokenizer
//! (so quoting rules, dollar-quoting and comments behave exactly like the
//! parser's view of the text), then splits statements and drives its own
//! small grammars for the PostgreSQL-specific forms sqlparser-rs cannot
//! parse. See `docs/parser.md` for the full rationale and the verified
//! support matrix.

use crate::naming;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Token, Word};
use std::ops::Range;

/// A single SQL statement: its tokens (whitespace stripped) plus
/// helpers.
#[derive(Debug, Clone)]
pub(crate) struct StatementTokens {
    /// The statement's tokens.
    pub tokens: Vec<Token>,
    /// Byte range of the original statement, without the semicolon.
    pub range: Range<usize>,
}

impl StatementTokens {
    /// Best-effort reconstruction of the statement text for diagnostics.
    pub fn text(&self) -> String {
        join_tokens(&self.tokens)
    }
}

/// Tokenizes `sql` and splits it into statements at top-level semicolons.
///
/// Semicolons inside string literals, quoted identifiers or dollar-quoted
/// strings are single tokens and never split statements. Whitespace is
/// dropped (comments are not semantically relevant to the catalog model).
///
/// A backslash that starts a statement begins a psql meta-command, which
/// runs to the end of its line and has no semicolon (psql docs, "Meta-
/// Commands"). `pg_dump` 17.6+/18 writes `\restrict <key>` and
/// `\unrestrict <key>` lines; they are skipped like the session `SET`s.
pub(crate) fn split_statements(
    sql: &str,
) -> Result<Vec<StatementTokens>, sqlparser::tokenizer::TokenizerError> {
    let mut statements = Vec::new();
    let mut current = Vec::new();
    let mut start = 0;
    let mut end = 0;
    let mut meta_command_line: Option<u64> = None;
    let mut location = Location::new(1, 1);
    let mut chars = sql.char_indices().peekable();
    let mut offset = |target| {
        while location < target {
            match chars.next() {
                Some((_, '\n')) => location = Location::new(location.line + 1, 1),
                Some(_) => location.column += 1,
                None => break,
            }
        }
        chars.peek().map_or(sql.len(), |&(index, _)| index)
    };
    for tok in
        sqlparser::tokenizer::Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location()?
    {
        if matches!(tok.token, Token::Whitespace(_)) {
            continue;
        }
        if meta_command_line == Some(tok.span.start.line) {
            continue;
        }
        meta_command_line = None;
        if current.is_empty() && tok.token == Token::Backslash {
            meta_command_line = Some(tok.span.start.line);
            continue;
        }
        if tok.token == Token::SemiColon {
            if !current.is_empty() {
                statements.push(StatementTokens {
                    tokens: std::mem::take(&mut current),
                    range: start..end,
                });
            }
        } else {
            if current.is_empty() {
                start = offset(tok.span.start);
            }
            end = offset(tok.span.end);
            current.push(tok.token);
        }
    }
    if !current.is_empty() {
        statements.push(StatementTokens {
            tokens: current,
            range: start..end,
        });
    }
    Ok(statements)
}

/// Maximum supported parenthesis/bracket nesting depth. Deeper input is
/// rejected before it reaches the recursive expression/type parsers, which
/// would otherwise overflow the thread stack on hostile input.
pub(crate) const MAX_NESTING_DEPTH: usize = 128;

/// Checks the maximum nesting depth of a tokenized source.
///
/// String literals and dollar-quoted bodies are single tokens, so brackets
/// inside data never count toward the limit. Returns the first depth that
/// exceeds [`MAX_NESTING_DEPTH`].
pub(crate) fn check_nesting(statements: &[StatementTokens]) -> std::result::Result<(), usize> {
    for statement in statements {
        let mut depth = 0usize;
        for token in &statement.tokens {
            match token {
                Token::LParen | Token::LBracket => {
                    depth += 1;
                    if depth > MAX_NESTING_DEPTH {
                        return Err(depth);
                    }
                }
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Joins tokens back into SQL text that sqlparser can re-parse.
///
/// Spacing follows adjacency rules (no space around `.`/`::`, none before
/// `,`/`)`/`]`, none after `(`/`[`). The output is not meant to be
/// pretty — it feeds the type/expression lifts, which re-parse it with
/// sqlparser itself.
pub(crate) fn join_tokens(tokens: &[Token]) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    let mut prev_needs_space = false;
    for tok in tokens {
        let no_space_before = matches!(
            tok,
            Token::Comma | Token::RParen | Token::RBracket | Token::Period | Token::DoubleColon
        );
        let no_space_after_prev = matches!(
            tok,
            Token::LParen | Token::LBracket | Token::Period | Token::DoubleColon
        );
        if prev_needs_space && !no_space_before && !no_space_after_prev {
            out.push(' ');
        }
        match tok {
            Token::SingleQuotedString(value) => {
                let _ = write!(out, "'{}'", value.replace('\'', "''"));
            }
            Token::Word(word) if word.quote_style == Some('"') => {
                out.push_str(&naming::quote_ident(&word.value));
            }
            _ => {
                let _ = write!(out, "{tok}");
            }
        }
        prev_needs_space = !matches!(
            tok,
            Token::LParen | Token::LBracket | Token::Period | Token::DoubleColon
        );
    }
    out
}

/// Joins tokens into canonical SQL text: unquoted words are folded to lower
/// case (PostgreSQL docs §4.1.1, "unquoted names are always folded to lower
/// case") while quoted identifiers keep their exact spelling and quotes.
/// Spacing is identical to [`join_tokens`]. Used for clause bodies that are
/// stored verbatim but must compare equal between a SQL source and
/// PostgreSQL's own deparse of the same object (notably `EXCLUDE`).
pub(crate) fn join_tokens_canonical(tokens: &[Token]) -> String {
    let folded: Vec<Token> = tokens
        .iter()
        .map(|tok| match tok {
            Token::Word(w) if w.quote_style.is_none() => Token::Word(Word {
                value: w.value.to_ascii_lowercase(),
                quote_style: None,
                keyword: w.keyword,
            }),
            other => other.clone(),
        })
        .collect();
    join_tokens(&folded)
}

/// Tokenises arbitrary SQL text and renders it in canonical form (see
/// [`join_tokens_canonical`]). Used when PostgreSQL deparses a clause with
/// `pg_get_constraintdef` and pgdelta must compare it with a SQL source.
pub(crate) fn normalize_sql_text(text: &str) -> String {
    match sqlparser::tokenizer::Tokenizer::new(&PostgreSqlDialect {}, text).tokenize() {
        Ok(tokens) => {
            // Statement cursors never see whitespace tokens; strip them here
            // too so both sides render identically.
            let tokens: Vec<Token> = tokens
                .into_iter()
                .filter(|token| !matches!(token, Token::Whitespace(_)))
                .collect();
            join_tokens_canonical(&tokens)
        }
        Err(_) => text.to_owned(),
    }
}

/// A simple token cursor over a statement.
pub(crate) struct Cursor<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// Creates a cursor over `tokens`.
    pub fn new(tokens: &'a [Token]) -> Self {
        Cursor { tokens, pos: 0 }
    }

    /// Current position.
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// Advances `n` tokens without inspecting them.
    pub fn advance(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.tokens.len());
    }

    /// Peeks at the current token without consuming it.
    pub fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    /// Peeks `n` tokens ahead.
    pub fn peek_nth(&self, n: usize) -> Option<&'a Token> {
        self.tokens.get(self.pos + n)
    }

    /// Consumes and returns the current token.
    pub fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos);
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    /// True when the current token is the (case-insensitive) unquoted
    /// word `word`.
    pub fn at_word(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    }

    /// If the current token is the word `word`, consumes it and returns
    /// true.
    pub fn eat_word(&mut self, word: &str) -> bool {
        if self.at_word(word) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Consumes `w1 w2` if both match; returns false (position unchanged)
    /// otherwise.
    pub fn eat_words2(&mut self, w1: &str, w2: &str) -> bool {
        if self.at_word(w1)
            && matches!(self.peek_nth(1), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(w2))
        {
            self.pos += 2;
            true
        } else {
            false
        }
    }

    /// Consumes all of `words` if they match consecutively.
    pub fn eat_words(&mut self, words: &[&str]) -> bool {
        let start = self.pos;
        for w in words {
            if !self.eat_word(w) {
                self.pos = start;
                return false;
            }
        }
        true
    }

    /// True when the current token is `(`.
    pub fn at_lparen(&self) -> bool {
        matches!(self.peek(), Some(Token::LParen))
    }

    /// Consumes a `(` if present.
    pub fn eat_lparen(&mut self) -> bool {
        if self.at_lparen() {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Consumes a `)` if present.
    pub fn eat_rparen(&mut self) -> bool {
        if matches!(self.peek(), Some(Token::RParen)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Consumes an `=` token if present.
    pub fn eat_equals(&mut self) -> bool {
        if matches!(self.peek(), Some(Token::Eq)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Consumes a `,` if present.
    pub fn eat_comma(&mut self) -> bool {
        if matches!(self.peek(), Some(Token::Comma)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Parses a possibly-qualified identifier (parts joined with `.`).
    ///
    /// Unquoted parts fold to lower case; quoted parts keep their case
    /// (PostgreSQL docs §4.1.1). Returns the folded parts.
    pub fn parse_object_name(&mut self) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        if let Some(Token::Word(w)) = self.peek() {
            parts.push(naming::fold_ident(&w.value, w.quote_style.is_some()));
            self.pos += 1;
        } else {
            return None;
        }
        while matches!(self.peek(), Some(Token::Period)) {
            self.pos += 1;
            match self.next() {
                Some(Token::Word(w)) => {
                    parts.push(naming::fold_ident(&w.value, w.quote_style.is_some()));
                }
                // `t.*` never appears in DDL positions we parse.
                _ => return None,
            }
        }
        Some(parts)
    }

    /// Parses a single (unqualified) identifier.
    pub fn parse_ident(&mut self) -> Option<String> {
        match self.peek() {
            Some(Token::Word(w)) => {
                let folded = naming::fold_ident(&w.value, w.quote_style.is_some());
                self.pos += 1;
                Some(folded)
            }
            _ => None,
        }
    }

    /// Consumes tokens until one of the boundary words (matched
    /// case-insensitively at depth 0), a top-level `,`/`)`, or the end,
    /// returning the smart-joined text. The boundary token is not
    /// consumed.
    ///
    /// Depth counts parentheses and brackets. A boundary word inside
    /// grouping does not terminate the capture (needed for expressions
    /// that contain keywords, e.g. `CAST(x AS integer)`). Only unquoted
    /// words act as boundaries.
    pub fn capture_until_words(&mut self, boundaries: &[&str]) -> String {
        let start = self.pos;
        let mut depth = 0usize;
        loop {
            match self.peek() {
                None => break,
                Some(Token::LParen | Token::LBracket) => {
                    depth += 1;
                    self.pos += 1;
                }
                Some(Token::RParen | Token::RBracket) => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    self.pos += 1;
                }
                Some(Token::Word(w))
                    if depth == 0
                        && w.quote_style.is_none()
                        && boundaries.iter().any(|b| w.value.eq_ignore_ascii_case(b)) =>
                {
                    break;
                }
                Some(Token::Comma) if depth == 0 => break,
                _ => self.pos += 1,
            }
        }
        join_tokens(&self.tokens[start..self.pos])
    }

    /// Captures all remaining tokens as joined SQL text and advances to the
    /// end. Used for function bodies, view queries and partition bounds,
    /// whose grammars are deliberately kept verbatim.
    pub fn capture_rest(&mut self) -> String {
        let out = join_tokens(&self.tokens[self.pos..]);
        self.pos = self.tokens.len();
        out
    }

    /// True when the remaining tokens are exhausted.
    pub fn is_empty(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    /// The statement's tokens (for diagnostics and lifts).
    pub fn tokens(&self) -> &'a [Token] {
        self.tokens
    }

    /// Captures a parenthesised list of identifiers: consumes `(`, then
    /// comma-separated identifiers, then `)`. Returns `None` on a shape
    /// mismatch (consuming nothing).
    pub fn parse_ident_list_paren(&mut self) -> Option<Vec<String>> {
        let start = self.pos;
        if !self.eat_lparen() {
            return None;
        }
        let mut out = Vec::new();
        loop {
            let Some(ident) = self.parse_ident() else {
                self.pos = start;
                return None;
            };
            out.push(ident);
            if self.eat_comma() {
                continue;
            }
            if self.eat_rparen() {
                break;
            }
            self.pos = start;
            return None;
        }
        Some(out)
    }

    /// Captures a balanced `(...)` group (both parens consumed) and
    /// returns the smart-joined inner text.
    pub fn capture_paren_group(&mut self) -> Option<String> {
        if !self.at_lparen() {
            return None;
        }
        let start = self.pos;
        self.pos += 1;
        let mut depth = 1usize;
        while let Some(tok) = self.peek() {
            if matches!(tok, Token::LParen | Token::LBracket) {
                depth += 1;
            } else if matches!(tok, Token::RParen | Token::RBracket) {
                depth -= 1;
                if depth == 0 {
                    let inner = join_tokens(&self.tokens[start + 1..self.pos]);
                    self.pos += 1;
                    return Some(inner);
                }
            }
            self.pos += 1;
        }
        None
    }
}

/// Parses a signed integer literal from the current token.
pub(crate) fn eat_i64(cursor: &mut Cursor) -> Option<i64> {
    let negative = if matches!(cursor.peek(), Some(Token::Plus)) {
        cursor.pos += 1;
        false
    } else if matches!(cursor.peek(), Some(Token::Minus)) {
        cursor.pos += 1;
        true
    } else {
        false
    };
    match cursor.peek() {
        Some(Token::Number(n, _)) => {
            let magnitude: i128 = n.parse().ok()?;
            let value = i64::try_from(if negative { -magnitude } else { magnitude }).ok()?;
            cursor.pos += 1;
            Some(value)
        }
        _ => None,
    }
}

/// Parses a string literal (single-quoted) token value.
#[allow(dead_code)]
pub(crate) fn eat_string_literal(cursor: &mut Cursor) -> Option<String> {
    match cursor.peek() {
        Some(Token::SingleQuotedString(s)) => {
            let s = s.clone();
            cursor.pos += 1;
            Some(s)
        }
        _ => None,
    }
}
