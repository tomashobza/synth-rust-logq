use std::fmt;

use serde::Serialize;

/// A byte range `[start, end)` into the query source.
///
/// Spans compare equal to every other span so that ASTs compare structurally;
/// tests and round-trips care about the shape, not where it was written.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub fn to(self, other: Span) -> Span {
        Span::new(self.start.min(other.start), self.end.max(other.end))
    }
}

impl PartialEq for Span {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Span {}

/// A query error with the source location it refers to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
pub struct QueryError {
    pub message: String,
    pub span: Span,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

impl QueryError {
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            message: message.into(),
            span,
            help: None,
        }
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Renders the error with the offending part of `source` underlined.
    ///
    /// ```
    /// let err = logq_query::parse("status >= ").unwrap_err();
    /// let text = err.render("status >= ");
    /// assert!(text.contains("^"));
    /// ```
    pub fn render(&self, source: &str) -> String {
        let start = floor_char_boundary(source, self.span.start.min(source.len()));
        let end = floor_char_boundary(source, self.span.end.clamp(start, source.len()));
        let line_start = source[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = source[start..]
            .find('\n')
            .map_or(source.len(), |i| start + i);
        let line = &source[line_start..line_end];
        let line_no = source[..start].matches('\n').count() + 1;
        let col = source[line_start..start].chars().count();
        let width = source[start..end.min(line_end)].chars().count().max(1);
        let mut out = format!("error: {}\n", self.message);
        out.push_str(&format!(" --> query:{}:{}\n", line_no, col + 1));
        out.push_str(&format!("  | {line}\n"));
        out.push_str(&format!("  | {}{}\n", " ".repeat(col), "^".repeat(width)));
        if let Some(help) = &self.help {
            out.push_str(&format!("  = help: {help}\n"));
        }
        out
    }
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (at {}..{})",
            self.message, self.span.start, self.span.end
        )?;
        if let Some(help) = &self.help {
            write!(f, "; help: {help}")?;
        }
        Ok(())
    }
}

/// Picks the candidate closest to `word` by edit distance, if it is close enough to be
/// a plausible typo.
pub(crate) fn suggest<'a>(word: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let word = word.to_ascii_lowercase();
    candidates
        .iter()
        .map(|c| (levenshtein(&word, c), *c))
        .filter(|(d, c)| *d <= 2.max(c.len() / 3))
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_underlines_span() {
        let err = QueryError::new("bad thing", Span::new(6, 9)).with_help("try again");
        let text = err.render("level=foo");
        assert_eq!(
            text,
            "error: bad thing\n --> query:1:7\n  | level=foo\n  |       ^^^\n  = help: try again\n"
        );
    }

    #[test]
    fn render_handles_end_of_input_and_multibyte() {
        let err = QueryError::new("eof", Span::new(4, 4));
        assert!(err.render("é = ").ends_with("  |    ^\n"));
        let err = QueryError::new("past end", Span::new(50, 60));
        assert!(err.render("abc").contains("^"));
    }

    #[test]
    fn suggestions() {
        assert_eq!(suggest("stast", &["stats", "sort", "head"]), Some("stats"));
        assert_eq!(suggest("haed", &["stats", "sort", "head"]), Some("head"));
        assert_eq!(suggest("zzzzzz", &["stats", "sort", "head"]), None);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
    }
}
