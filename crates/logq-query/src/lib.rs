//! The logq query language.
//!
//! A query is an optional filter followed by pipeline stages:
//!
//! ```text
//! level=error and status>=500 | stats count() by service | sort -count | head 10
//! ```
//!
//! [`parse`] builds an AST, [`plan()`] validates it and extracts storage pruning hints,
//! and [`execute`] / [`Executor`] evaluate it over records.
//!
//! ```
//! use logq_query::{compile, PlanOptions};
//! let err = compile("* | stats count() by service | sort -cnt", PlanOptions::default()).unwrap_err();
//! assert_eq!(err.help.as_deref(), Some("did you mean `count`?"));
//! ```

pub mod ast;
pub mod error;
pub mod exec;
pub mod lexer;
pub mod parser;
pub mod plan;

pub use ast::Query;
pub use error::{QueryError, Span};
pub use exec::{ExecStats, Executor, QueryResult, Row, execute};
pub use parser::parse;
pub use plan::{Plan, PlanOptions, Predicate, compile, plan};
