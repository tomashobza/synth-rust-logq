use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use logq_core::{LogRecord, Timestamp, Value};
use logq_query::{PlanOptions, compile, execute, parse};
use std::hint::black_box;

const QUERY: &str = r#"level=error and status>=500 and message ~ "time(d )?out" | stats count(), p99(latency_ms) by service | sort -count | head 10"#;

fn records(n: i64) -> Vec<LogRecord> {
    let services = ["api", "web", "billing", "search", "auth"];
    (0..n)
        .map(|i| {
            LogRecord::new(Timestamp::from_secs(1_700_000_000 + i))
                .with("service", services[(i % 5) as usize])
                .with("level", if i % 7 == 0 { "error" } else { "info" })
                .with("status", Value::Int(if i % 7 == 0 { 503 } else { 200 }))
                .with("latency_ms", Value::Float((i % 1000) as f64 / 3.0))
                .with(
                    "message",
                    if i % 2 == 0 {
                        "upstream timed out"
                    } else {
                        "ok"
                    },
                )
        })
        .collect()
}

fn bench_parse(c: &mut Criterion) {
    c.bench_function("parse_query", |b| {
        b.iter(|| parse(black_box(QUERY)).unwrap())
    });
    c.bench_function("compile_query", |b| {
        b.iter(|| compile(black_box(QUERY), PlanOptions::default()).unwrap())
    });
}

fn bench_execute(c: &mut Criterion) {
    let data = records(20_000);
    let mut group = c.benchmark_group("execute");
    group.throughput(Throughput::Elements(data.len() as u64));
    for (name, q) in [
        ("filter_stats_sort", QUERY),
        ("full_text", r#""timed out" | stats count()"#),
        ("time_bins", "* | stats count() by bin(_time, 1m)"),
    ] {
        let plan = compile(q, PlanOptions::default()).unwrap();
        group.bench_function(name, |b| {
            b.iter(|| execute(plan.clone(), data.iter().cloned()))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_parse, bench_execute);
criterion_main!(benches);
