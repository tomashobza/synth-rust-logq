//! Recursive-descent parser.
//!
//! ```text
//! query   := ( '*' | expr )? ( '|' stage )*
//! expr    := and ( 'or' and )*
//! and     := unary ( 'and'? unary )*          -- juxtaposition means AND
//! unary   := 'not' unary | primary
//! primary := '(' expr ')' | STRING | 'exists' '(' field ')'
//!          | field op literal | field ('~'|'!~') STRING
//!          | field 'not'? 'in' '(' literal (',' literal)* ')' | WORD
//! stage   := 'where' expr | 'stats' agg (',' agg)* ('by' key (',' key)*)?
//!          | 'sort' '-'? field (',' '-'? field)* | 'head' INT? | 'tail' INT?
//!          | 'fields' field (',' field)*
//! ```

use crate::ast::*;
use crate::error::{QueryError, Span, suggest};
use crate::lexer::{Token, TokenKind, tokenize};

const STAGES: &[&str] = &["where", "stats", "sort", "head", "tail", "limit", "fields"];
const AGGS: &[&str] = &[
    "count", "sum", "avg", "min", "max", "distinct", "p50", "p90", "p95", "p99",
];
const DEFAULT_HEAD: u64 = 10;

/// Parses a query string into an AST.
///
/// ```
/// let q = logq_query::parse("level=error status>=500 | stats count() by service | sort -count | head 3").unwrap();
/// assert_eq!(q.stages.len(), 3);
/// assert_eq!(
///     q.to_string(),
///     r#"level = "error" and status >= 500 | stats count() by service | sort -count | head 3"#
/// );
/// ```
pub fn parse(src: &str) -> Result<Query, QueryError> {
    let tokens = tokenize(src)?;
    let mut p = Parser { tokens, pos: 0 };
    p.query()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_at(&self, n: usize) -> &Token {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)]
    }

    fn bump(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn at(&self, kind: &TokenKind) -> bool {
        &self.peek().kind == kind
    }

    fn at_keyword(&self, kw: &str) -> bool {
        self.peek().is_keyword(kw)
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.at(kind) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: TokenKind, context: &str) -> Result<Token, QueryError> {
        if self.at(&kind) {
            Ok(self.bump())
        } else {
            Err(self.unexpected(&format!("expected {kind} {context}")))
        }
    }

    fn unexpected(&self, expected: &str) -> QueryError {
        let t = self.peek();
        QueryError::new(format!("{expected}, found {}", t.kind), t.span)
    }

    fn query(&mut self) -> Result<Query, QueryError> {
        let filter = match &self.peek().kind {
            TokenKind::Eof | TokenKind::Pipe => None,
            TokenKind::Star => {
                self.bump();
                None
            }
            _ => Some(self.expr()?),
        };
        let mut stages = Vec::new();
        loop {
            match &self.peek().kind {
                TokenKind::Eof => break,
                TokenKind::Pipe => {
                    self.bump();
                    stages.push(self.stage()?);
                }
                TokenKind::RParen => {
                    return Err(QueryError::new("unmatched ')'", self.peek().span));
                }
                _ => {
                    return Err(self
                        .unexpected("expected '|' or end of query")
                        .with_help("stages are separated by '|', e.g. `level=error | head 5`"));
                }
            }
        }
        Ok(Query { filter, stages })
    }

    fn expr(&mut self) -> Result<Expr, QueryError> {
        let mut left = self.and_expr()?;
        while self.at_keyword("or") {
            self.bump();
            let right = self.and_expr()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn starts_unary(&self) -> bool {
        let t = self.peek();
        match &t.kind {
            TokenKind::Ident(s) => !crate::ast::is_keyword(s) || s.eq_ignore_ascii_case("not"),
            TokenKind::QuotedIdent(_)
            | TokenKind::Str(_)
            | TokenKind::LParen
            | TokenKind::Int(_)
            | TokenKind::Float(_) => true,
            _ => false,
        }
    }

    fn and_expr(&mut self) -> Result<Expr, QueryError> {
        let mut left = self.unary()?;
        loop {
            if self.at_keyword("and") {
                self.bump();
            } else if !self.starts_unary() {
                break;
            }
            let right = self.unary()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, QueryError> {
        if self.at_keyword("not") {
            self.bump();
            let inner = self.unary()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, QueryError> {
        let tok = self.peek().clone();
        match &tok.kind {
            TokenKind::LParen => {
                self.bump();
                if self.at(&TokenKind::RParen) {
                    return Err(QueryError::new(
                        "empty parentheses",
                        tok.span.to(self.peek().span),
                    ));
                }
                let e = self.expr()?;
                if !self.at(&TokenKind::RParen) {
                    return Err(self.unexpected("expected ')'").with_help(format!(
                        "the '(' at offset {} is never closed",
                        tok.span.start
                    )));
                }
                self.bump();
                Ok(e)
            }
            TokenKind::Str(s) => {
                self.bump();
                Ok(Expr::Search(s.clone(), tok.span))
            }
            TokenKind::Int(_) | TokenKind::Float(_) => {
                self.bump();
                let text = match tok.kind {
                    TokenKind::Int(i) => i.to_string(),
                    TokenKind::Float(f) => f.to_string(),
                    _ => unreachable!(),
                };
                Ok(Expr::Search(text, tok.span))
            }
            TokenKind::Ident(name)
                if name.eq_ignore_ascii_case("exists")
                    && self.peek_at(1).kind == TokenKind::LParen =>
            {
                self.bump();
                self.bump();
                let field = self.field("inside exists()")?;
                self.expect(TokenKind::RParen, "to close exists(")?;
                Ok(Expr::Exists(field))
            }
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => self.comparison(),
            TokenKind::Eof | TokenKind::Pipe => Err(self.unexpected("expected an expression")),
            _ => Err(self.unexpected("expected a field, string or '('")),
        }
    }

    fn comparison(&mut self) -> Result<Expr, QueryError> {
        let start = self.peek().clone();
        let is_word = matches!(start.kind, TokenKind::Ident(_));
        let next = self.peek_at(1).kind.clone();
        let op = match next {
            TokenKind::Eq => Some(CmpOp::Eq),
            TokenKind::NotEq => Some(CmpOp::Ne),
            TokenKind::Lt => Some(CmpOp::Lt),
            TokenKind::Le => Some(CmpOp::Le),
            TokenKind::Gt => Some(CmpOp::Gt),
            TokenKind::Ge => Some(CmpOp::Ge),
            _ => None,
        };
        let is_in = self.peek_at(1).is_keyword("in")
            || (self.peek_at(1).is_keyword("not") && self.peek_at(2).is_keyword("in"));
        let is_match = matches!(next, TokenKind::Match | TokenKind::NotMatch);
        if op.is_none() && !is_in && !is_match {
            if is_word {
                let TokenKind::Ident(word) = self.bump().kind else {
                    unreachable!()
                };
                if crate::ast::is_keyword(&word) {
                    return Err(QueryError::new(
                        format!("expected an expression, found keyword `{word}`"),
                        start.span,
                    ));
                }
                return Ok(Expr::Search(word, start.span));
            }
            self.bump();
            return Err(self
                .unexpected("expected a comparison operator after field")
                .with_help("use =, !=, <, <=, >, >=, ~, !~ or in"));
        }
        let field = self.field("")?;
        if let Some(op) = op {
            let op_tok = self.bump();
            let value = self.literal(&format!("after '{}'", op.as_str()), op_tok.span)?;
            let span = start.span.to(self.tokens[self.pos - 1].span);
            return Ok(Expr::Compare {
                field,
                op,
                value,
                span,
            });
        }
        if is_match {
            let negated = self.bump().kind == TokenKind::NotMatch;
            let tok = self.peek().clone();
            let TokenKind::Str(pattern) = tok.kind else {
                return Err(self
                    .unexpected("expected a quoted regular expression")
                    .with_help("write patterns as strings, e.g. message ~ \"time(d )?out\""));
            };
            self.bump();
            return Ok(Expr::Regex {
                field,
                pattern,
                negated,
                span: start.span.to(tok.span),
            });
        }
        let negated = self.at_keyword("not");
        if negated {
            self.bump();
        }
        self.bump();
        self.expect(TokenKind::LParen, "after `in`")?;
        let mut values = Vec::new();
        loop {
            let at = self.peek().span;
            values.push(self.literal("in list", at)?);
            if self.eat(&TokenKind::Comma) {
                continue;
            }
            let close = self.peek().clone();
            if close.kind != TokenKind::RParen {
                return Err(self.unexpected("expected ',' or ')' in list"));
            }
            self.bump();
            return Ok(Expr::In {
                field,
                values,
                negated,
                span: start.span.to(close.span),
            });
        }
    }

    fn literal(&mut self, context: &str, anchor: Span) -> Result<Literal, QueryError> {
        let tok = self.peek().clone();
        let lit = match tok.kind {
            TokenKind::Str(s) => Literal::Str(s),
            TokenKind::Int(i) => Literal::Int(i),
            TokenKind::Float(f) => Literal::Float(f),
            TokenKind::Duration(d) => Literal::Duration(d),
            TokenKind::Minus => {
                self.bump();
                let num = self.peek().clone();
                let lit = match num.kind {
                    TokenKind::Int(i) => Literal::Int(-i),
                    TokenKind::Float(f) => Literal::Float(-f),
                    TokenKind::Duration(d) => Literal::Duration(-d),
                    _ => return Err(self.unexpected("expected a number or duration after '-'")),
                };
                self.bump();
                return Ok(lit);
            }
            TokenKind::Ident(ref w) => match w.to_ascii_lowercase().as_str() {
                "true" => Literal::Bool(true),
                "false" => Literal::Bool(false),
                "null" => Literal::Null,
                "and" | "or" | "not" | "in" | "by" | "as" => {
                    return Err(QueryError::new(
                        format!("expected a value {context}, found keyword `{w}`"),
                        tok.span,
                    )
                    .with_help(format!("quote it to match the word itself: \"{w}\"")));
                }
                _ => Literal::Str(w.clone()),
            },
            TokenKind::Eof | TokenKind::Pipe => {
                let span = Span::new(anchor.end, tok.span.end.max(anchor.end));
                return Err(QueryError::new(format!("expected a value {context}"), span));
            }
            _ => return Err(self.unexpected(&format!("expected a value {context}"))),
        };
        self.bump();
        Ok(lit)
    }

    fn field(&mut self, context: &str) -> Result<Field, QueryError> {
        let tok = self.peek().clone();
        let ctx = if context.is_empty() {
            String::new()
        } else {
            format!(" {context}")
        };
        match tok.kind {
            TokenKind::Ident(name) if crate::ast::is_keyword(&name) => Err(QueryError::new(
                format!("expected a field name{ctx}, found keyword `{name}`"),
                tok.span,
            )
            .with_help(format!(
                "quote field names that clash with keywords: `{name}`"
            ))),
            TokenKind::Ident(name) | TokenKind::QuotedIdent(name) => {
                self.bump();
                Ok(Field {
                    name,
                    span: tok.span,
                })
            }
            _ => Err(self.unexpected(&format!("expected a field name{ctx}"))),
        }
    }

    fn field_list(&mut self, context: &str) -> Result<Vec<Field>, QueryError> {
        let mut out = vec![self.field(context)?];
        while self.eat(&TokenKind::Comma) {
            out.push(self.field(context)?);
        }
        Ok(out)
    }

    fn stage(&mut self) -> Result<Stage, QueryError> {
        let tok = self.peek().clone();
        let TokenKind::Ident(name) = &tok.kind else {
            return Err(self
                .unexpected("expected a stage name after '|'")
                .with_help(format!("available stages: {}", STAGES.join(", "))));
        };
        let lname = name.to_ascii_lowercase();
        self.bump();
        let stage = match lname.as_str() {
            "where" => Stage::Where(self.expr()?),
            "stats" => self.stats()?,
            "sort" => {
                let mut keys = Vec::new();
                loop {
                    let descending = self.eat(&TokenKind::Minus);
                    let field = self.field("to sort by")?;
                    keys.push(SortKey { field, descending });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                Stage::Sort(keys)
            }
            "head" | "limit" => Stage::Head(self.count_arg(&lname)?),
            "tail" => Stage::Tail(self.count_arg(&lname)?),
            "fields" => Stage::Fields(self.field_list("to keep")?),
            _ => {
                let mut err = QueryError::new(format!("unknown stage `{name}`"), tok.span);
                err = match suggest(name, STAGES) {
                    Some(s) => err.with_help(format!("did you mean `{s}`?")),
                    None => err.with_help(format!("available stages: {}", STAGES.join(", "))),
                };
                return Err(err);
            }
        };
        Ok(stage)
    }

    fn count_arg(&mut self, stage: &str) -> Result<u64, QueryError> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Int(n) if n >= 0 => {
                self.bump();
                Ok(n as u64)
            }
            TokenKind::Pipe | TokenKind::Eof => Ok(DEFAULT_HEAD),
            _ => Err(self.unexpected(&format!(
                "expected a non-negative row count after `{stage}`"
            ))),
        }
    }

    fn stats(&mut self) -> Result<Stage, QueryError> {
        let mut aggs = vec![self.aggregation()?];
        while self.eat(&TokenKind::Comma) {
            aggs.push(self.aggregation()?);
        }
        let mut by = Vec::new();
        if self.at_keyword("by") {
            self.bump();
            loop {
                by.push(self.group_key()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        Ok(Stage::Stats { aggs, by })
    }

    fn aggregation(&mut self) -> Result<Aggregation, QueryError> {
        let tok = self.peek().clone();
        let TokenKind::Ident(name) = &tok.kind else {
            return Err(self
                .unexpected("expected an aggregation")
                .with_help("e.g. count(), sum(bytes), avg(latency), p99(latency)"));
        };
        let func = parse_agg_name(name).ok_or_else(|| {
            let err = QueryError::new(format!("unknown aggregation `{name}`"), tok.span);
            match suggest(name, AGGS) {
                Some(s) => err.with_help(format!("did you mean `{s}`?")),
                None => err.with_help(format!(
                    "available: {}, or pNN for any percentile",
                    AGGS.join(", ")
                )),
            }
        })?;
        self.bump();
        self.expect(TokenKind::LParen, &format!("after `{name}`"))?;
        let field = if self.at(&TokenKind::RParen) {
            None
        } else {
            Some(self.field(&format!("for {name}()"))?)
        };
        let close = self.expect(TokenKind::RParen, &format!("to close {name}("))?;
        if field.is_none() && func != AggFunc::Count {
            return Err(QueryError::new(
                format!("{name}() needs a field"),
                tok.span.to(close.span),
            )
            .with_help(format!("e.g. {name}(latency_ms)")));
        }
        let mut span = tok.span.to(close.span);
        let alias = if self.at_keyword("as") {
            self.bump();
            let f = self.field("after `as`")?;
            span = span.to(f.span);
            Some(f.name)
        } else {
            None
        };
        Ok(Aggregation {
            func,
            field,
            alias,
            span,
        })
    }

    fn group_key(&mut self) -> Result<GroupKey, QueryError> {
        if self.at_keyword("bin") && self.peek_at(1).kind == TokenKind::LParen {
            self.bump();
            self.bump();
            let field = self.field("inside bin()")?;
            self.expect(TokenKind::Comma, "between field and bin width")?;
            let tok = self.peek().clone();
            let width = match tok.kind {
                TokenKind::Duration(d) if d > 0 => BinWidth::Duration(d),
                TokenKind::Int(i) if i > 0 => BinWidth::Number(i as f64),
                TokenKind::Float(f) if f > 0.0 => BinWidth::Number(f),
                _ => {
                    return Err(self
                        .unexpected("expected a positive bin width")
                        .with_help("e.g. bin(_time, 5m) or bin(latency_ms, 100)"));
                }
            };
            self.bump();
            self.expect(TokenKind::RParen, "to close bin(")?;
            return Ok(GroupKey::Bin { field, width });
        }
        Ok(GroupKey::Field(self.field("to group by")?))
    }
}

fn parse_agg_name(name: &str) -> Option<AggFunc> {
    let lower = name.to_ascii_lowercase();
    Some(match lower.as_str() {
        "count" => AggFunc::Count,
        "sum" => AggFunc::Sum,
        "avg" | "mean" => AggFunc::Avg,
        "min" => AggFunc::Min,
        "max" => AggFunc::Max,
        "distinct" | "dc" => AggFunc::Distinct,
        "median" => AggFunc::Percentile(50.0),
        other => {
            let p: f64 = other.strip_prefix('p')?.parse().ok()?;
            if !(0.0..=100.0).contains(&p) {
                return None;
            }
            AggFunc::Percentile(p)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(src: &str) -> String {
        parse(src).unwrap().to_string()
    }

    #[test]
    fn precedence_and_implicit_and() {
        assert_eq!(roundtrip("a=1 b=2 or c=3"), "a = 1 and b = 2 or c = 3");
        assert_eq!(
            roundtrip("a=1 and (b=2 or c=3)"),
            "a = 1 and (b = 2 or c = 3)"
        );
        assert_eq!(roundtrip("not a=1 and b=2"), "not a = 1 and b = 2");
        assert_eq!(roundtrip("not (a=1 and b=2)"), "not (a = 1 and b = 2)");
        assert_eq!(
            roundtrip("a=1 or (b=2 or c=3)"),
            "a = 1 or (b = 2 or c = 3)"
        );
    }

    #[test]
    fn literal_kinds() {
        let q = parse(r#"x=true y=null z=-1.5 _time>-15m w=word s="str""#).unwrap();
        assert_eq!(
            q.to_string(),
            r#"x = true and y = null and z = -1.5 and _time > -15m and w = "word" and s = "str""#
        );
    }

    #[test]
    fn search_terms_and_special_forms() {
        assert_eq!(
            roundtrip(r#""connection reset" timeout 404"#),
            r#""connection reset" and "timeout" and "404""#
        );
        assert_eq!(
            roundtrip(r#"msg ~ "a.*b" path !~ '^/health'"#),
            r#"msg ~ "a.*b" and path !~ "^/health""#
        );
        assert_eq!(
            roundtrip("status in (500, 502) service not in (a, \"b c\")"),
            r#"status in (500, 502) and service not in ("a", "b c")"#
        );
        assert_eq!(
            roundtrip("exists(trace_id) and not exists(`user-id`)"),
            "exists(trace_id) and not exists(`user-id`)"
        );
    }

    #[test]
    fn stages() {
        assert_eq!(
            roundtrip(
                "| stats count(), avg(latency) as lat, p99.9(latency) by service, bin(_time, 5m)"
            ),
            "* | stats count(), avg(latency) as lat, p99.9(latency) by service, bin(_time, 5m)"
        );
        assert_eq!(
            roundtrip("* | sort -count, name | head | tail 3 | fields a, b"),
            "* | sort -count, name | head 10 | tail 3 | fields a, b"
        );
        assert_eq!(
            roundtrip("level=error | where status>=500 | limit 5"),
            r#"level = "error" | where status >= 500 | head 5"#
        );
        assert_eq!(roundtrip("*"), "*");
        assert_eq!(roundtrip(""), "*");
        assert_eq!(
            roundtrip("| stats median(x), dc(user)"),
            "* | stats p50(x), distinct(user)"
        );
    }

    fn err(src: &str) -> QueryError {
        parse(src).unwrap_err()
    }

    #[test]
    fn error_messages() {
        let e = err("status >= ");
        assert_eq!(e.message, "expected a value after '>='");
        assert_eq!(e.span.start, 9);

        let e = err("level=error | stast count()");
        assert_eq!(e.message, "unknown stage `stast`");
        assert_eq!(e.help.as_deref(), Some("did you mean `stats`?"));
        assert_eq!((e.span.start, e.span.end), (14, 19));

        let e = err("* | stats cnt()");
        assert_eq!(e.help.as_deref(), Some("did you mean `count`?"));

        let e = err("* | stats sum()");
        assert_eq!(e.message, "sum() needs a field");

        let e = err("(a=1 or b=2");
        assert!(e.message.starts_with("expected ')'"), "{}", e.message);

        let e = err("a=1 )");
        assert_eq!(e.message, "unmatched ')'");

        let e = err("a = and");
        assert!(e.message.contains("keyword `and`"));

        let e = err("and a=1");
        assert!(e.message.contains("keyword"), "{}", e.message);

        let e = err("msg ~ foo");
        assert!(e.message.contains("regular expression"));

        let e = err("`x`");
        assert!(e.message.contains("comparison operator"));

        let e = err("a in (1, 2");
        assert!(e.message.contains("',' or ')'"));

        let e = err("* | head -1");
        assert!(e.message.contains("non-negative"));

        let e = err("* | stats count() by bin(_time, 0s)");
        assert!(e.message.contains("positive bin width"));

        let e = err("* | sort");
        assert!(e.message.contains("field name to sort by"));

        let e = err("* | 5");
        assert!(e.help.unwrap().contains("available stages"));

        let e = err("()");
        assert_eq!(e.message, "empty parentheses");

        let e = err("a=1 | head 5 extra");
        assert!(e.message.contains("expected '|'"));

        let e = err("x > -abc");
        assert!(e.message.contains("after '-'"));
    }

    #[test]
    fn percentile_names() {
        assert_eq!(parse_agg_name("p95"), Some(AggFunc::Percentile(95.0)));
        assert_eq!(parse_agg_name("p101"), None);
        assert_eq!(parse_agg_name("pfoo"), None);
        assert_eq!(parse_agg_name("AVG"), Some(AggFunc::Avg));
    }
}
