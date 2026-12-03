//! Tokenizer for the query language.

use std::fmt;

use crate::error::{QueryError, Span};

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    /// Bare word: field name, keyword, stage name or unquoted value.
    Ident(String),
    /// Backtick-quoted field name, never treated as a keyword.
    QuotedIdent(String),
    Str(String),
    Int(i64),
    Float(f64),
    /// Duration literal in nanoseconds, e.g. `15m`.
    Duration(i64),
    Eq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
    Match,
    NotMatch,
    Pipe,
    LParen,
    RParen,
    Comma,
    Minus,
    Star,
    Eof,
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenKind::Ident(s) => write!(f, "`{s}`"),
            TokenKind::QuotedIdent(s) => write!(f, "`{s}`"),
            TokenKind::Str(s) => write!(f, "string {s:?}"),
            TokenKind::Int(i) => write!(f, "number {i}"),
            TokenKind::Float(x) => write!(f, "number {x}"),
            TokenKind::Duration(_) => f.write_str("duration"),
            TokenKind::Eq => f.write_str("'='"),
            TokenKind::NotEq => f.write_str("'!='"),
            TokenKind::Lt => f.write_str("'<'"),
            TokenKind::Le => f.write_str("'<='"),
            TokenKind::Gt => f.write_str("'>'"),
            TokenKind::Ge => f.write_str("'>='"),
            TokenKind::Match => f.write_str("'~'"),
            TokenKind::NotMatch => f.write_str("'!~'"),
            TokenKind::Pipe => f.write_str("'|'"),
            TokenKind::LParen => f.write_str("'('"),
            TokenKind::RParen => f.write_str("')'"),
            TokenKind::Comma => f.write_str("','"),
            TokenKind::Minus => f.write_str("'-'"),
            TokenKind::Star => f.write_str("'*'"),
            TokenKind::Eof => f.write_str("end of query"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    pub fn is_keyword(&self, kw: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(s) if s.eq_ignore_ascii_case(kw))
    }
}

pub fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '@'
}

pub fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '@')
}

/// Splits a query into tokens. The final token is always [`TokenKind::Eof`].
pub fn tokenize(src: &str) -> Result<Vec<Token>, QueryError> {
    let mut lx = Lexer {
        src,
        chars: src.char_indices().peekable(),
    };
    let mut out = Vec::new();
    loop {
        let tok = lx.next_token()?;
        let eof = tok.kind == TokenKind::Eof;
        out.push(tok);
        if eof {
            return Ok(out);
        }
    }
}

struct Lexer<'a> {
    src: &'a str,
    chars: std::iter::Peekable<std::str::CharIndices<'a>>,
}

impl Lexer<'_> {
    fn pos(&mut self) -> usize {
        self.chars.peek().map_or(self.src.len(), |(i, _)| *i)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.chars.peek().map(|(_, ch)| *ch) == Some(c) {
            self.chars.next();
            true
        } else {
            false
        }
    }

    fn next_token(&mut self) -> Result<Token, QueryError> {
        while self.chars.peek().is_some_and(|(_, c)| c.is_whitespace()) {
            self.chars.next();
        }
        let start = self.pos();
        let Some((_, c)) = self.chars.next() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                span: Span::new(start, start),
            });
        };
        let kind = match c {
            '|' => TokenKind::Pipe,
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            ',' => TokenKind::Comma,
            '-' => TokenKind::Minus,
            '*' => TokenKind::Star,
            '~' => TokenKind::Match,
            '=' => {
                self.eat('=');
                TokenKind::Eq
            }
            '!' => {
                if self.eat('=') {
                    TokenKind::NotEq
                } else if self.eat('~') {
                    TokenKind::NotMatch
                } else {
                    return Err(QueryError::new(
                        "expected '=' or '~' after '!'",
                        Span::new(start, start + 1),
                    )
                    .with_help("use `not` to negate an expression"));
                }
            }
            '<' => {
                if self.eat('=') {
                    TokenKind::Le
                } else if self.eat('>') {
                    TokenKind::NotEq
                } else {
                    TokenKind::Lt
                }
            }
            '>' => {
                if self.eat('=') {
                    TokenKind::Ge
                } else {
                    TokenKind::Gt
                }
            }
            '"' | '\'' => TokenKind::Str(self.string(c, start)?),
            '`' => {
                let name = self.string('`', start)?;
                if name.is_empty() {
                    return Err(QueryError::new(
                        "empty quoted field name",
                        Span::new(start, self.pos()),
                    ));
                }
                TokenKind::QuotedIdent(name)
            }
            c if c.is_ascii_digit() => self.number(start)?,
            c if is_ident_start(c) => {
                while self
                    .chars
                    .peek()
                    .is_some_and(|(_, c)| is_ident_continue(*c))
                {
                    self.chars.next();
                }
                TokenKind::Ident(self.src[start..self.pos()].to_owned())
            }
            other => {
                let end = start + other.len_utf8();
                let mut err = QueryError::new(
                    format!("unexpected character {other:?}"),
                    Span::new(start, end),
                );
                if other == '/' {
                    err = err.with_help("quote values that contain '/', e.g. path=\"/api/v1\"");
                }
                return Err(err);
            }
        };
        Ok(Token {
            kind,
            span: Span::new(start, self.pos()),
        })
    }

    fn string(&mut self, quote: char, start: usize) -> Result<String, QueryError> {
        let mut out = String::new();
        loop {
            match self.chars.next() {
                None => {
                    return Err(QueryError::new(
                        "unterminated string",
                        Span::new(start, self.src.len()),
                    )
                    .with_help(format!("add a closing {quote}")));
                }
                Some((_, c)) if c == quote => return Ok(out),
                Some((i, '\\')) => match self.chars.next() {
                    Some((_, 'n')) => out.push('\n'),
                    Some((_, 't')) => out.push('\t'),
                    Some((_, 'r')) => out.push('\r'),
                    Some((_, c @ ('\\' | '"' | '\'' | '`'))) => out.push(c),
                    // note: other escapes pass through so regexes like "\d+" need no doubling
                    Some((_, c)) => {
                        out.push('\\');
                        out.push(c);
                    }
                    None => {
                        return Err(QueryError::new(
                            "unterminated string",
                            Span::new(i, self.src.len()),
                        ));
                    }
                },
                Some((_, c)) => out.push(c),
            }
        }
    }

    fn number(&mut self, start: usize) -> Result<TokenKind, QueryError> {
        let mut is_float = false;
        while let Some(&(_, c)) = self.chars.peek() {
            if c.is_ascii_digit() || c == '_' {
                self.chars.next();
            } else if c == '.' && !is_float {
                is_float = true;
                self.chars.next();
            } else if (c == 'e' || c == 'E') && !self.src[start..self.pos()].contains(['e', 'E']) {
                // only an exponent if followed by a digit or sign, otherwise it is a unit
                let rest = &self.src[self.pos() + 1..];
                if rest.starts_with(|d: char| d.is_ascii_digit() || d == '-' || d == '+') {
                    is_float = true;
                    self.chars.next();
                    if self
                        .chars
                        .peek()
                        .is_some_and(|(_, c)| *c == '-' || *c == '+')
                    {
                        self.chars.next();
                    }
                } else {
                    break;
                }
            } else if c.is_alphabetic() {
                return self.duration(start);
            } else {
                break;
            }
        }
        let text: String = self.src[start..self.pos()]
            .chars()
            .filter(|c| *c != '_')
            .collect();
        let span = Span::new(start, self.pos());
        if is_float {
            text.parse::<f64>()
                .map(TokenKind::Float)
                .map_err(|_| QueryError::new(format!("invalid number {text:?}"), span))
        } else {
            text.parse::<i64>()
                .map(TokenKind::Int)
                .map_err(|_| QueryError::new(format!("number {text} is too large"), span))
        }
    }

    fn duration(&mut self, start: usize) -> Result<TokenKind, QueryError> {
        while self.chars.peek().is_some_and(|(_, c)| c.is_alphanumeric()) {
            self.chars.next();
        }
        let text = &self.src[start..self.pos()];
        let span = Span::new(start, self.pos());
        logq_core::time::parse_duration(text)
            .map(TokenKind::Duration)
            .map_err(|e| {
                QueryError::new(format!("invalid duration {text:?}: {}", e.reason), span)
                    .with_help("durations look like 30s, 15m, 1h30m; units: ns us ms s m h d w")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<TokenKind> {
        tokenize(src).unwrap().into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn operators_and_idents() {
        use TokenKind::*;
        assert_eq!(
            kinds("level=error and status>=500 | head 10"),
            vec![
                Ident("level".into()),
                Eq,
                Ident("error".into()),
                Ident("and".into()),
                Ident("status".into()),
                Ge,
                Int(500),
                Pipe,
                Ident("head".into()),
                Int(10),
                Eof
            ]
        );
        assert_eq!(
            kinds("a != b <> c !~ d"),
            vec![
                Ident("a".into()),
                NotEq,
                Ident("b".into()),
                NotEq,
                Ident("c".into()),
                NotMatch,
                Ident("d".into()),
                Eof
            ]
        );
    }

    #[test]
    fn literals() {
        use TokenKind::*;
        assert_eq!(
            kinds(r#""a\"b" 'c' `x-y`"#),
            vec![
                Str("a\"b".into()),
                Str("c".into()),
                QuotedIdent("x-y".into()),
                Eof
            ]
        );
        assert_eq!(
            kinds("1.5 2e3 1_000"),
            vec![Float(1.5), Float(2000.0), Int(1000), Eof]
        );
        assert_eq!(
            kinds("-15m 1h30m"),
            vec![
                Minus,
                Duration(900_000_000_000),
                Duration(5_400_000_000_000),
                Eof
            ]
        );
        assert_eq!(kinds(r#""\d+""#), vec![Str("\\d+".into()), Eof]);
        assert_eq!(kinds("http.status"), vec![Ident("http.status".into()), Eof]);
    }

    #[test]
    fn spans_are_byte_offsets() {
        let toks = tokenize("ab  >= 'x'").unwrap();
        assert_eq!((toks[1].span.start, toks[1].span.end), (4, 6));
        assert_eq!((toks[2].span.start, toks[2].span.end), (7, 10));
        assert_eq!((toks[3].span.start, toks[3].span.end), (10, 10));
    }

    #[test]
    fn errors() {
        let e = tokenize("msg = \"oops").unwrap_err();
        assert_eq!((e.span.start, e.span.end), (6, 11));
        assert!(e.message.contains("unterminated"));
        let e = tokenize("path=/api").unwrap_err();
        assert!(e.help.unwrap().contains("quote"));
        let e = tokenize("a ! b").unwrap_err();
        assert_eq!(e.span.start, 2);
        let e = tokenize("x > 10parsecs").unwrap_err();
        assert!(e.message.contains("invalid duration"));
        assert!(tokenize("99999999999999999999").is_err());
        assert!(tokenize("``").is_err());
    }
}
