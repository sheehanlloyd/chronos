//! A tiny recursive-descent parser for the debugger's `print` expressions.
//!
//! Supported: identifiers, integer literals, field access (`.` and `->`), array
//! indexing (`[]`), and unary `*` (dereference) and `&` (address-of). Arithmetic
//! and function calls are intentionally unsupported (stated in the README).

use crate::error::{CoreError, Result};

/// An expression AST node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    /// A variable name.
    Ident(String),
    /// An integer literal.
    Int(i64),
    /// `*e` — dereference.
    Deref(Box<Expr>),
    /// `&e` — address-of.
    AddrOf(Box<Expr>),
    /// `e.field`.
    Field(Box<Expr>, String),
    /// `e->field`.
    Arrow(Box<Expr>, String),
    /// `e[index]`.
    Index(Box<Expr>, Box<Expr>),
}

/// Parse a complete expression, erroring on trailing input.
pub fn parse(input: &str) -> Result<Expr> {
    let tokens = lex(input)?;
    let mut p = Parser { tokens, pos: 0 };
    let e = p.parse_unary()?;
    if p.pos != p.tokens.len() {
        return Err(CoreError::Unexpected(format!(
            "unexpected trailing input in expression: {input:?}"
        )));
    }
    Ok(e)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Int(i64),
    Star,
    Amp,
    Dot,
    Arrow,
    LBracket,
    RBracket,
    LParen,
    RParen,
}

fn lex(input: &str) -> Result<Vec<Tok>> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut toks = Vec::new();
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b' ' | b'\t' => i += 1,
            b'*' => {
                toks.push(Tok::Star);
                i += 1;
            }
            b'&' => {
                toks.push(Tok::Amp);
                i += 1;
            }
            b'.' => {
                toks.push(Tok::Dot);
                i += 1;
            }
            b'[' => {
                toks.push(Tok::LBracket);
                i += 1;
            }
            b']' => {
                toks.push(Tok::RBracket);
                i += 1;
            }
            b'(' => {
                toks.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                toks.push(Tok::RParen);
                i += 1;
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                toks.push(Tok::Arrow);
                i += 2;
            }
            b'0'..=b'9' => {
                let start = i;
                let mut radix = 10;
                if c == b'0' && i + 1 < bytes.len() && (bytes[i + 1] | 0x20) == b'x' {
                    radix = 16;
                    i += 2;
                }
                let digits_start = if radix == 16 { start + 2 } else { start };
                while i < bytes.len() && (bytes[i] as char).is_ascii_alphanumeric() {
                    i += 1;
                }
                let text = &input[digits_start..i];
                let value = i64::from_str_radix(text, radix)
                    .map_err(|_| CoreError::Unexpected(format!("bad integer literal: {text:?}")))?;
                toks.push(Tok::Int(value));
            }
            _ if c == b'_' || (c as char).is_ascii_alphabetic() => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i] == b'_' || (bytes[i] as char).is_ascii_alphanumeric())
                {
                    i += 1;
                }
                toks.push(Tok::Ident(input[start..i].to_string()));
            }
            other => {
                return Err(CoreError::Unexpected(format!(
                    "unexpected character in expression: {:?}",
                    other as char
                )))
            }
        }
    }
    Ok(toks)
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        match self.peek() {
            Some(Tok::Star) => {
                self.pos += 1;
                Ok(Expr::Deref(Box::new(self.parse_unary()?)))
            }
            Some(Tok::Amp) => {
                self.pos += 1;
                Ok(Expr::AddrOf(Box::new(self.parse_unary()?)))
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr> {
        let mut e = self.parse_primary()?;
        loop {
            match self.peek() {
                Some(Tok::Dot) => {
                    self.pos += 1;
                    e = Expr::Field(Box::new(e), self.expect_ident()?);
                }
                Some(Tok::Arrow) => {
                    self.pos += 1;
                    e = Expr::Arrow(Box::new(e), self.expect_ident()?);
                }
                Some(Tok::LBracket) => {
                    self.pos += 1;
                    let idx = self.parse_unary()?;
                    self.expect(Tok::RBracket)?;
                    e = Expr::Index(Box::new(e), Box::new(idx));
                }
                _ => return Ok(e),
            }
        }
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.peek().cloned() {
            Some(Tok::Ident(name)) => {
                self.pos += 1;
                Ok(Expr::Ident(name))
            }
            Some(Tok::Int(v)) => {
                self.pos += 1;
                Ok(Expr::Int(v))
            }
            Some(Tok::LParen) => {
                self.pos += 1;
                let e = self.parse_unary()?;
                self.expect(Tok::RParen)?;
                Ok(e)
            }
            other => Err(CoreError::Unexpected(format!(
                "expected an identifier, literal, or '(', found {other:?}"
            ))),
        }
    }

    fn expect_ident(&mut self) -> Result<String> {
        match self.peek().cloned() {
            Some(Tok::Ident(name)) => {
                self.pos += 1;
                Ok(name)
            }
            other => Err(CoreError::Unexpected(format!(
                "expected a field name, found {other:?}"
            ))),
        }
    }

    fn expect(&mut self, tok: Tok) -> Result<()> {
        if self.peek() == Some(&tok) {
            self.pos += 1;
            Ok(())
        } else {
            Err(CoreError::Unexpected(format!("expected {tok:?}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_identifiers_and_literals() {
        assert_eq!(parse("n").unwrap(), Expr::Ident("n".into()));
        assert_eq!(parse("42").unwrap(), Expr::Int(42));
        assert_eq!(parse("0x1f").unwrap(), Expr::Int(31));
    }

    #[test]
    fn parses_deref_field_and_index() {
        // *ptr
        assert_eq!(
            parse("*ptr").unwrap(),
            Expr::Deref(Box::new(Expr::Ident("ptr".into())))
        );
        // p->value
        assert_eq!(
            parse("p->value").unwrap(),
            Expr::Arrow(Box::new(Expr::Ident("p".into())), "value".into())
        );
        // s.tag[3]
        assert_eq!(
            parse("s.tag[3]").unwrap(),
            Expr::Index(
                Box::new(Expr::Field(Box::new(Expr::Ident("s".into())), "tag".into())),
                Box::new(Expr::Int(3))
            )
        );
    }

    #[test]
    fn rejects_arithmetic() {
        assert!(parse("a + b").is_err());
        assert!(parse("").is_err());
    }
}
