use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use logq_core::{LogRecord, ScanFilter, Timestamp, Value};
use logq_store::codec::{decode_records, encode_records};
use logq_store::{Store, StoreOptions};

fn records(n: i64) -> Vec<LogRecord> {
    (0..n)
        .map(|i| {
            LogRecord::new(Timestamp::from_millis(1_700_000_000_000 + i))
                .with("service", ["api", "web", "db"][(i % 3) as usize])
                .with("status", Value::Int(if i % 11 == 0 { 500 } else { 200 }))
                .with("latency_ms", Value::Float((i % 997) as f64 * 0.37))
                .with("message", format!("handled request {i} for /v1/items"))
        })
        .collect()
}

fn bench_codec(c: &mut Criterion) {
    let data = records(4096);
    let encoded = encode_records(&data);
    let mut g = c.benchmark_group("codec");
    g.throughput(Throughput::Elements(data.len() as u64));
    g.bench_function("encode_block", |b| b.iter(|| encode_records(&data)));
    g.bench_function("decode_block", |b| {
        b.iter(|| decode_records(&encoded).unwrap())
    });
    g.bench_function("lz4_compress_block", |b| {
        b.iter(|| lz4_flex::block::compress(&encoded))
    });
    g.finish();
}

fn bench_store(c: &mut Criterion) {
    let data = records(20_000);
    let opts = StoreOptions {
        fsync: false,
        ..StoreOptions::default()
    };
    let mut g = c.benchmark_group("store");
    g.throughput(Throughput::Elements(data.len() as u64));
    g.sample_size(20);
    g.bench_function("append_flush", |b| {
        b.iter_batched(
            || tempfile::tempdir().unwrap(),
            |dir| {
                let mut s = Store::open(dir.path(), opts).unwrap();
                s.append(data.iter().cloned()).unwrap();
                s.close().unwrap();
            },
            BatchSize::PerIteration,
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), opts).unwrap();
    s.append(data.iter().cloned()).unwrap();
    s.flush().unwrap();
    g.bench_function("full_scan", |b| {
        b.iter(|| s.scan(&ScanFilter::default()).unwrap().count())
    });
    g.finish();
}

criterion_group!(benches, bench_codec, bench_store);
criterion_main!(benches);
