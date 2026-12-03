use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use logq_core::{Format, LineParser, Timestamp};
use std::hint::black_box;

const JSON: &str = r#"{"timestamp":"2024-05-01T10:00:00.123Z","level":"info","service":"api","msg":"request done","status":200,"latency_ms":12.5,"http":{"method":"GET","path":"/v1/items"}}"#;
const LOGFMT: &str = r#"time=2024-05-01T10:00:00.123Z level=info service=api msg="request done" status=200 latency_ms=12.5 method=GET path=/v1/items"#;
const COMBINED: &str = r#"203.0.113.7 - - [01/May/2024:10:00:00 +0000] "GET /v1/items?page=2 HTTP/1.1" 200 5123 "https://example.com/" "Mozilla/5.0 (X11; Linux x86_64)""#;

fn bench_parsers(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_line");
    for (name, format, line) in [
        ("json", Format::Json, JSON),
        ("logfmt", Format::Logfmt, LOGFMT),
        ("combined", Format::Combined, COMBINED),
        ("auto_json", Format::Auto, JSON),
    ] {
        let parser = LineParser::new(format).with_default_time(Timestamp::EPOCH);
        group.throughput(Throughput::Bytes(line.len() as u64));
        group.bench_function(name, |b| b.iter(|| parser.parse(black_box(line)).unwrap()));
    }
    group.finish();
}

fn bench_timestamps(c: &mut Criterion) {
    c.bench_function("rfc3339_parse", |b| {
        b.iter(|| Timestamp::parse_rfc3339(black_box("2024-05-01T10:00:00.123456Z")).unwrap())
    });
    c.bench_function("clf_parse", |b| {
        b.iter(|| Timestamp::parse_clf(black_box("01/May/2024:10:00:00 +0200")).unwrap())
    });
}

criterion_group!(benches, bench_parsers, bench_timestamps);
criterion_main!(benches);
