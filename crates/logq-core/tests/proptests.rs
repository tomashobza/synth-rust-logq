use logq_core::parse::{encode_logfmt, parse_logfmt_pairs};
use logq_core::time::{format_duration, parse_duration};
use logq_core::{Format, LineParser, LogRecord, Timestamp, Value};
use proptest::prelude::*;

fn key() -> impl Strategy<Value = String> {
    "[a-z_][a-z0-9_.]{0,12}"
}

fn any_text() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9_./:-]{0,20}",
        any::<String>().prop_map(|s| s.chars().filter(|c| *c != '\u{0}').take(30).collect()),
        Just(String::new()),
        Just("with \"quotes\" and \\slashes\\".to_owned()),
        Just("multi\nline\ttext".to_owned()),
    ]
}

proptest! {
    #[test]
    fn logfmt_round_trip(pairs in prop::collection::vec((key(), any_text()), 1..8)) {
        let encoded = encode_logfmt(&pairs);
        let decoded = parse_logfmt_pairs(&encoded).unwrap();
        let decoded: Vec<(String, String)> =
            decoded.into_iter().map(|(k, v)| (k, v.unwrap())).collect();
        prop_assert_eq!(decoded, pairs);
    }

    #[test]
    fn rfc3339_round_trip(nanos in -6_000_000_000_000_000_000i64..9_000_000_000_000_000_000i64) {
        let ts = Timestamp::from_nanos(nanos);
        let s = ts.to_rfc3339();
        prop_assert_eq!(Timestamp::parse_rfc3339(&s).unwrap(), ts, "{}", s);
    }

    #[test]
    fn civil_round_trip(secs in -9_000_000_000i64..9_000_000_000i64) {
        let ts = Timestamp::from_secs(secs);
        prop_assert_eq!(Timestamp::from_civil(ts.to_civil()).unwrap(), ts);
    }

    #[test]
    fn duration_round_trip(nanos in 0i64..i64::MAX / 2) {
        prop_assert_eq!(parse_duration(&format_duration(nanos)).unwrap(), nanos);
    }

    #[test]
    fn json_record_round_trip(
        fields in prop::collection::btree_map(
            "[a-z][a-z0-9_]{0,8}",
            prop_oneof![
                any::<i64>().prop_map(Value::Int),
                any::<bool>().prop_map(Value::Bool),
                "[ -~]{0,16}".prop_map(Value::Str),
                (-1e9f64..1e9f64).prop_filter("non-integral", |f| f.fract() != 0.0).prop_map(Value::Float),
                Just(Value::Null),
            ],
            0..6,
        ),
        secs in 0i64..4_000_000_000i64,
    ) {
        // note: key names that the normaliser rewrites are excluded from the generator
        let fields: std::collections::BTreeMap<_, _> = fields
            .into_iter()
            .filter(|(k, _)| !matches!(k.as_str(), "t" | "ts" | "time" | "timestamp" | "level" | "lvl" | "severity" | "loglevel" | "msg" | "message"))
            .collect();
        let rec = LogRecord { timestamp: Timestamp::from_secs(secs), fields };
        let line = serde_json::to_string(&rec).unwrap();
        let parsed = LineParser::new(Format::Json).parse(&line).unwrap().unwrap();
        prop_assert_eq!(parsed, rec);
    }

    #[test]
    fn parsers_never_panic(line in any::<String>()) {
        for f in [Format::Auto, Format::Json, Format::Logfmt, Format::Combined] {
            let _ = LineParser::new(f).parse(&line);
        }
    }
}
