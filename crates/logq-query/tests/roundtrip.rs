//! Property tests: printing any AST and parsing it back yields the same AST.

use logq_core::{LogRecord, Timestamp, Value};
use logq_query::ast::*;
use logq_query::error::Span;
use logq_query::{PlanOptions, compile, execute, parse};
use proptest::prelude::*;

fn field_name() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[a-z_@][a-z0-9_.]{0,8}",
        1 => "[a-z -]{1,6}",
        1 => prop::sample::select(vec!["and", "not", "in", "by", "exists", "bin", "_time", "`tick`"]).prop_map(String::from),
    ]
}

fn field() -> impl Strategy<Value = Field> {
    field_name().prop_map(Field::new)
}

fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9 _./-]{0,12}",
        any::<String>().prop_map(|s| s.chars().take(12).collect()),
        Just(r#"quo"te\back'tick`"#.to_owned()),
    ]
}

fn literal() -> impl Strategy<Value = Literal> {
    prop_oneof![
        text().prop_map(Literal::Str),
        (i64::MIN + 1..=i64::MAX).prop_map(Literal::Int),
        prop::num::f64::NORMAL.prop_map(Literal::Float),
        Just(Literal::Float(0.0)),
        any::<bool>().prop_map(Literal::Bool),
        Just(Literal::Null),
        (1i64..1_000_000_000_000_000)
            .prop_flat_map(|d| prop_oneof![Just(d), Just(-d)])
            .prop_map(Literal::Duration),
    ]
}

fn op() -> impl Strategy<Value = CmpOp> {
    prop::sample::select(vec![
        CmpOp::Eq,
        CmpOp::Ne,
        CmpOp::Lt,
        CmpOp::Le,
        CmpOp::Gt,
        CmpOp::Ge,
    ])
}

fn leaf() -> impl Strategy<Value = Expr> {
    let span = Span::default();
    prop_oneof![
        (field(), op(), literal()).prop_map(move |(field, op, value)| Expr::Compare {
            field,
            op,
            value,
            span
        }),
        (field(), text(), any::<bool>()).prop_map(move |(field, pattern, negated)| Expr::Regex {
            field,
            pattern,
            negated,
            span
        }),
        (
            field(),
            prop::collection::vec(literal(), 1..4),
            any::<bool>()
        )
            .prop_map(move |(field, values, negated)| Expr::In {
                field,
                values,
                negated,
                span
            }),
        field().prop_map(Expr::Exists),
        text().prop_map(move |s| Expr::Search(s, span)),
    ]
}

fn expr() -> impl Strategy<Value = Expr> {
    leaf().prop_recursive(4, 24, 2, |inner| {
        prop_oneof![
            (inner.clone(), inner.clone()).prop_map(|(a, b)| Expr::And(Box::new(a), Box::new(b))),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| Expr::Or(Box::new(a), Box::new(b))),
            inner.prop_map(|e| Expr::Not(Box::new(e))),
        ]
    })
}

fn aggregation() -> impl Strategy<Value = Aggregation> {
    let func = prop_oneof![
        Just(AggFunc::Count),
        Just(AggFunc::Sum),
        Just(AggFunc::Avg),
        Just(AggFunc::Min),
        Just(AggFunc::Max),
        Just(AggFunc::Distinct),
        prop::sample::select(vec![0.0, 12.5, 50.0, 90.0, 99.0, 99.9, 100.0])
            .prop_map(AggFunc::Percentile),
    ];
    (func, field(), prop::option::of(field_name()), any::<bool>()).prop_map(
        |(func, field, alias, omit)| {
            let field = if func == AggFunc::Count && omit {
                None
            } else {
                Some(field)
            };
            Aggregation {
                func,
                field,
                alias,
                span: Span::default(),
            }
        },
    )
}

fn group_key() -> impl Strategy<Value = GroupKey> {
    prop_oneof![
        field().prop_map(GroupKey::Field),
        (field(), 1i64..10_000_000_000_000).prop_map(|(field, d)| GroupKey::Bin {
            field,
            width: BinWidth::Duration(d)
        }),
        (field(), 0.001f64..1e6).prop_map(|(field, n)| GroupKey::Bin {
            field,
            width: BinWidth::Number(n)
        }),
    ]
}

fn stage() -> impl Strategy<Value = Stage> {
    prop_oneof![
        expr().prop_map(Stage::Where),
        (
            prop::collection::vec(aggregation(), 1..3),
            prop::collection::vec(group_key(), 0..3)
        )
            .prop_map(|(aggs, by)| Stage::Stats { aggs, by }),
        prop::collection::vec(
            (field(), any::<bool>()).prop_map(|(field, descending)| SortKey { field, descending }),
            1..3
        )
        .prop_map(Stage::Sort),
        any::<u32>().prop_map(|n| Stage::Head(u64::from(n))),
        any::<u32>().prop_map(|n| Stage::Tail(u64::from(n))),
        prop::collection::vec(field(), 1..4).prop_map(Stage::Fields),
    ]
}

fn query() -> impl Strategy<Value = Query> {
    (
        prop::option::of(expr()),
        prop::collection::vec(stage(), 0..4),
    )
        .prop_map(|(filter, stages)| Query { filter, stages })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn print_parse_round_trip(q in query()) {
        let printed = q.to_string();
        let reparsed = parse(&printed).map_err(|e| TestCaseError::fail(e.render(&printed)))?;
        prop_assert_eq!(&reparsed, &q, "printed: {}", printed);
        prop_assert_eq!(reparsed.to_string(), printed);
    }

    #[test]
    fn parser_never_panics(src in any::<String>()) {
        if let Err(e) = parse(&src) {
            let _ = e.render(&src);
        }
    }

    #[test]
    fn parser_never_panics_on_query_like_input(src in "[a-z =<>!~|()\",*0-9-]{0,40}") {
        if let Err(e) = parse(&src) {
            prop_assert!(e.span.start <= src.len() + 1, "span {:?} beyond input", e.span);
            let _ = e.render(&src);
        }
    }

    #[test]
    fn negation_partitions_records(
        statuses in prop::collection::vec(prop_oneof![Just(200i64), Just(404), Just(500), Just(503)], 0..50),
        threshold in 100i64..600,
    ) {
        let records: Vec<LogRecord> = statuses
            .iter()
            .enumerate()
            .map(|(i, s)| LogRecord::new(Timestamp::from_secs(i as i64)).with("status", Value::Int(*s)))
            .collect();
        let count = |q: &str| execute(compile(q, PlanOptions::default()).unwrap(), records.clone()).rows.len();
        let pos = count(&format!("status >= {threshold}"));
        let neg = count(&format!("not status >= {threshold}"));
        prop_assert_eq!(pos + neg, records.len());
        let stats = execute(compile(&format!("status >= {threshold} | stats count()"), PlanOptions::default()).unwrap(), records.clone());
        prop_assert_eq!(stats.rows[0][0].clone(), Value::Int(pos as i64));
    }
}
