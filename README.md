# rust-logq

A structured log ingestion and query engine. It parses JSON lines, logfmt and Apache/Nginx
access logs into typed records, stores them in compressed, checksummed, append-only segment
files, and answers pipeline queries like:

```text
level=error and status>=500 | stats count(), p99(latency_ms) by service | sort -count | head 10
```

It ships as a library workspace plus two binaries: `logq-server` (HTTP ingest and query API)
and `logq` (CLI that works on a local data directory or talks to a server).

## Architecture

```
            ┌──────────── logq-cli (`logq`) ─────────────┐
            │ ingest · query · tail · parse · stats ...   │
            └───────┬───────────────────────────┬─────────┘
                    │ local data dir            │ --server URL (HTTP/HTTPS)
            ┌───────▼───────────────────────────▼─────────┐
            │ logq-server: axum routes, Engine, TLS        │
            └───────┬────────────────┬────────────────────┘
                    │                │
        ┌───────────▼───┐    ┌───────▼────────┐
        │ logq-query    │    │ logq-store     │
        │ lexer/parser  │    │ segments,      │
        │ planner/exec  │    │ blocks, index  │
        └───────┬───────┘    └───────┬────────┘
                └────────┬───────────┘
                 ┌───────▼────────┐
                 │ logq-core      │  records, values, timestamps, parsers,
                 └────────────────┘  scan predicates (TimeRange, FieldHint)
```

| crate | what it does |
|-------|--------------|
| `logq-core` | `LogRecord` / `Value` model, hand-written RFC 3339 and CLF timestamp parsing, duration parsing, line parsers for JSON (nested objects flattened to dotted keys), logfmt (with encoder) and combined/common access logs, format auto-detection, level/message/timestamp normalisation. |
| `logq-query` | Query language: lexer with byte spans, recursive-descent parser, canonical pretty-printer, planner (literal resolution, regex compilation, column validation, predicate push-down, time-range and field-hint extraction) and a streaming executor. Errors carry spans and are rendered with a caret and "did you mean" hints. |
| `logq-store` | On-disk storage. Segments are a header, LZ4-compressed blocks (CRC32 over header and payload) and a footer with time bounds, the block index and a per-field value index. Scans prune segments by time and field values, and blocks by time. Unsealed segments are recovered on open by truncating at the first torn or corrupt block; compaction writes to a temp file, renames atomically, and records which segments it replaces so an interrupted compaction is completed on the next open. The data directory is locked against concurrent writers. |
| `logq-server` | `Engine` (thread-safe store + query glue), axum router, optional HTTPS via rustls (ring provider, no OpenSSL), background compaction/retention, graceful shutdown on SIGINT/SIGTERM that drains requests and seals the store. |
| `logq-cli` | `logq` binary built with clap: `ingest`, `query` (table/json/ndjson/csv, `--explain`), `tail` (last N matches, `--follow`), `parse`, `stats`, `fields`, `compact`. Every store command also works against a server with `--server`. |

### Segment file layout

```text
file    := header block* footer?
header  := "LOGQSEG\0" version:u32 segment_id:u64 reserved:u32            (24 bytes)
block   := "BLK1" payload_len:u32 raw_len:u32 count:u32
           min_ts:i64 max_ts:i64 payload_crc:u32 header_crc:u32 payload   (40 + n bytes)
footer  := meta trailer
trailer := meta_len:u32 meta_crc:u32 "LQSEGEND"                           (16 bytes)
```

Writes are acknowledged after the block is written and `fsync`ed (configurable). Ingest over
HTTP returns only once records are durable.

## Query language

```text
query   := ( '*' | filter )? ( '|' stage )*
filter  := expr with `and` / `or` / `not` / parentheses; juxtaposition means `and`
```

| form | example |
|------|---------|
| comparison | `status >= 500`, `service = api`, `level != debug` |
| regex | `message ~ "time(d )?out"`, `path !~ "^/health"` |
| set | `status in (500, 502, 503)`, `service not in (a, b)` |
| existence | `exists(trace_id)` |
| free text | `"connection reset"` or a bare word (case-insensitive, any field) |
| time | `_time >= -1h`, `_time < "2024-05-01T12:00:00Z"`, `_time > now` |
| quoted field | `` `user-agent` ~ "curl" `` |

Stages: `where <expr>`, `stats <agg>[, ...] [by <field | bin(field, width)>, ...]`,
`sort [-]field[, ...]`, `head [n]`, `tail [n]`, `fields a, b, ...`.
Aggregations: `count()`, `count(f)`, `sum`, `avg`, `min`, `max`, `distinct`, `p50`/`p90`/`p95`/`p99`
or any `pNN`, `median`; rename with `as`. `bin(_time, 5m)` buckets time; `bin(latency_ms, 100)`
buckets numbers.

Filters and leading `where` stages are pushed down: `_time` bounds and `field = value` /
`field in (...)` conjuncts let storage skip whole segments. `logq query --explain` shows what
was pushed down.

## Usage

```sh
cargo build --release
./target/release/logq ingest -d ./data crates/logq-cli/tests/fixtures/app.ndjson
./target/release/logq query -d ./data 'level=error | stats count() by service | sort -count'
./target/release/logq tail -F -q 'status>=500' /var/log/nginx/access.log

./target/release/logq-server --listen 127.0.0.1:8800 --data-dir ./data
curl -X POST --data-binary @crates/logq-cli/tests/fixtures/app.ndjson 'http://127.0.0.1:8800/api/v1/ingest?format=json'
curl 'http://127.0.0.1:8800/api/v1/query?q=*%20%7C%20stats%20count()%20by%20level'
./target/release/logq query -s http://127.0.0.1:8800 'level=error | head 5'
```

HTTP API: `GET /health`, `POST /api/v1/ingest?format=auto|json|logfmt|combined`,
`GET|POST /api/v1/query` (`q`/`query`, `start`, `end`, `limit`), `GET /api/v1/stats`,
`GET /api/v1/fields`, `POST /api/v1/compact`. Server flags (all also readable from `LOGQ_*`
env vars): `--listen` (default `127.0.0.1:8800`), `--data-dir`, `--tls-cert`/`--tls-key`,
`--max-body-bytes`, `--max-rows`, `--maintenance-interval`, `--retention`, `--no-fsync`.
Logging is controlled with `LOGQ_LOG` (e.g. `LOGQ_LOG=debug`).

## Development

The toolchain is pinned in `rust-toolchain.toml` (Rust 1.99.0 with rustfmt and clippy);
`rustup` installs it automatically on first use. `Cargo.lock` is committed and every command
below uses `--locked`.

**External services: none.** Everything runs locally. Integration tests bind HTTP servers to
`127.0.0.1` on OS-assigned ports and keep data in temp directories; no Docker, database or
network access is needed beyond fetching crates. The default server port is 8800.

| step | command |
|------|---------|
| setup | `rustup show active-toolchain && cargo fetch --locked` |
| format check | `cargo fmt --all -- --check` |
| lint | `cargo clippy --workspace --all-targets --locked -- -D warnings` |
| typecheck | `cargo check --workspace --all-targets --locked` |
| unit tests | `cargo test --workspace --lib --bins --locked` |
| integration tests (incl. property tests, server and CLI e2e) | `cargo test --workspace --test '*' --locked` |
| doc tests | `cargo test --workspace --doc --locked` |
| all tests | `cargo test --workspace --locked` |
| benchmarks compile | `cargo bench --workspace --no-run --locked` |
| docs | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked` |
| build | `cargo build --workspace --release --locked` |
| dependency policy (optional, needs `cargo install cargo-deny`) | `cargo deny check` |

Run benchmarks with `cargo bench -p logq-query` (or `logq-core`, `logq-store`).
The server and CLI end-to-end tests live in `crates/logq-server/tests/server.rs` and
`crates/logq-cli/tests/cli.rs`; the SIGTERM test is Unix-only.

TLS uses rustls with the `ring` provider, so there is no OpenSSL or aws-lc dependency;
`ring` still needs a C compiler for the target when cross-compiling.

## License

MIT, see [LICENSE](LICENSE).
