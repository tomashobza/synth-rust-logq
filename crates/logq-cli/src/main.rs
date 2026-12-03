//! `logq`: ingest, query and tail structured logs.

mod output;
mod remote;
mod tail;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use logq_core::{Format, LineParser, TimeRange, Timestamp};
use logq_query::PlanOptions;
use logq_server::Engine;
use logq_server::engine::{EngineError, IngestReport};
use logq_store::StoreOptions;

use crate::output::{OutputFormat, Table, write_table};
use crate::remote::{Remote, RemoteQueryError};

/// Exit code for invalid queries, so scripts can tell them apart from I/O failures.
const EXIT_QUERY_ERROR: u8 = 2;
const INGEST_BATCH_LINES: usize = 10_000;

#[derive(Debug, Parser)]
#[command(
    name = "logq",
    version,
    about = "Structured log ingestion and query engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct Target {
    /// Local data directory.
    #[arg(long, short = 'd', env = "LOGQ_DATA_DIR", default_value = "logq-data")]
    data_dir: PathBuf,
    /// Talk to a running logq-server instead of a local data directory.
    #[arg(long, short = 's', env = "LOGQ_SERVER")]
    server: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Parse files (or `-` for stdin) and store their records.
    Ingest {
        #[command(flatten)]
        target: Target,
        /// Input format: auto, json, logfmt or combined.
        #[arg(long, short = 'f', default_value = "auto")]
        format: Format,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Run a query, e.g. `level=error | stats count() by service`.
    Query {
        #[command(flatten)]
        target: Target,
        query: String,
        /// Only records at or after this time (RFC 3339, epoch, `now` or `-1h`).
        #[arg(long)]
        start: Option<String>,
        /// Only records before this time.
        #[arg(long)]
        end: Option<String>,
        /// Maximum rows to print.
        #[arg(long, short = 'n', default_value_t = 1000)]
        limit: usize,
        #[arg(long, short = 'o', value_enum, default_value = "table")]
        output: OutputFormat,
        /// Print the query plan instead of running it.
        #[arg(long)]
        explain: bool,
    },
    /// Show the last records of a log file, optionally following it.
    Tail {
        file: PathBuf,
        #[arg(long, short = 'f', default_value = "auto")]
        format: Format,
        /// Filter, optionally with `where` and `fields` stages.
        #[arg(long, short = 'q')]
        query: Option<String>,
        /// Number of matching records to show from the existing content.
        #[arg(long, short = 'n', default_value_t = 10)]
        lines: usize,
        /// Keep running and print new matching records as they are appended.
        #[arg(long, short = 'F')]
        follow: bool,
        /// Emit NDJSON instead of one-line summaries.
        #[arg(long)]
        json: bool,
    },
    /// Parse a file and print the records as NDJSON without storing them.
    Parse {
        file: PathBuf,
        #[arg(long, short = 'f', default_value = "auto")]
        format: Format,
    },
    /// Show store size and time span.
    Stats {
        #[command(flatten)]
        target: Target,
    },
    /// List indexed fields.
    Fields {
        #[command(flatten)]
        target: Target,
    },
    /// Seal the active segment and merge small segments.
    Compact {
        #[command(flatten)]
        target: Target,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            if let Some(q) = e.downcast_ref::<RemoteQueryError>() {
                eprintln!("{q}");
                return ExitCode::from(EXIT_QUERY_ERROR);
            }
            eprintln!("logq: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn open_engine(dir: &Path) -> anyhow::Result<Engine> {
    Engine::open(dir, StoreOptions::default()).with_context(|| format!("opening {}", dir.display()))
}

fn open_input(path: &Path) -> anyhow::Result<Box<dyn BufRead>> {
    if path == Path::new("-") {
        return Ok(Box::new(BufReader::new(io::stdin())));
    }
    let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(Box::new(BufReader::new(f)))
}

/// Reads `input` in batches of lines and hands each batch to `sink`.
fn for_each_batch(
    mut input: impl BufRead,
    mut sink: impl FnMut(String) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut batch = String::new();
    let mut lines = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        batch.push_str(&String::from_utf8_lossy(&line));
        if !batch.ends_with('\n') {
            batch.push('\n');
        }
        lines += 1;
        if lines == INGEST_BATCH_LINES {
            sink(std::mem::take(&mut batch))?;
            lines = 0;
        }
    }
    if !batch.is_empty() {
        sink(batch)?;
    }
    Ok(())
}

fn print_ingest_errors(file: &Path, report: &IngestReport) {
    for e in &report.errors {
        eprintln!("{}:{}: {}", file.display(), e.line, e.message);
    }
    let shown = report.errors.len() as u64;
    if report.rejected > shown {
        eprintln!(
            "{}: ... and {} more rejected lines",
            file.display(),
            report.rejected - shown
        );
    }
}

fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let mut stdout = io::stdout().lock();
    match cli.command {
        Command::Ingest {
            target,
            format,
            files,
        } => {
            let mut total = IngestReport::default();
            let remote = target.server.as_deref().map(Remote::new).transpose()?;
            let engine = match &remote {
                None => Some(open_engine(&target.data_dir)?),
                Some(_) => None,
            };
            for file in &files {
                let mut file_report = IngestReport::default();
                for_each_batch(open_input(file)?, |batch| {
                    let report = match (&remote, &engine) {
                        (Some(r), _) => {
                            let res = r.ingest(format.as_str(), batch)?;
                            IngestReport {
                                accepted: res.accepted,
                                rejected: res.rejected,
                                errors: res
                                    .errors
                                    .into_iter()
                                    .map(|e| logq_server::engine::LineError {
                                        line: e.line,
                                        column: 0,
                                        message: e.message,
                                    })
                                    .collect(),
                            }
                        }
                        (None, Some(engine)) => engine.ingest(&batch, &LineParser::new(format))?,
                        (None, None) => unreachable!(),
                    };
                    file_report.merge(report);
                    Ok(())
                })?;
                print_ingest_errors(file, &file_report);
                total.accepted += file_report.accepted;
                total.rejected += file_report.rejected;
            }
            if let Some(engine) = engine {
                engine.close()?;
            }
            eprintln!(
                "ingested {} records ({} rejected)",
                total.accepted, total.rejected
            );
            Ok(if total.accepted == 0 && total.rejected > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Query {
            target,
            query,
            start,
            end,
            limit,
            output,
            explain,
        } => {
            if explain {
                let now = Timestamp::now();
                let range = parse_range(start.as_deref(), end.as_deref(), now)?;
                return match logq_query::compile(
                    &query,
                    PlanOptions {
                        now,
                        range,
                        max_rows: Some(limit),
                    },
                ) {
                    Ok(plan) => {
                        write!(stdout, "{plan}")?;
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(e) => {
                        eprint!("{}", e.render(&query));
                        Ok(ExitCode::from(EXIT_QUERY_ERROR))
                    }
                };
            }
            let (table, truncated) = match &target.server {
                Some(url) => Remote::new(url)?.query(
                    &query,
                    start.as_deref(),
                    end.as_deref(),
                    Some(limit),
                )?,
                None => {
                    let now = Timestamp::now();
                    let range = parse_range(start.as_deref(), end.as_deref(), now)?;
                    let engine = open_engine(&target.data_dir)?;
                    match engine.query(
                        &query,
                        PlanOptions {
                            now,
                            range,
                            max_rows: Some(limit),
                        },
                    ) {
                        Ok(out) => (Table::from_result(&out.result), out.result.truncated),
                        Err(EngineError::Query(e)) => {
                            eprint!("{}", e.render(&query));
                            return Ok(ExitCode::from(EXIT_QUERY_ERROR));
                        }
                        Err(EngineError::Store(e)) => return Err(e.into()),
                    }
                }
            };
            write_table(&mut stdout, &table, output)?;
            if truncated {
                eprintln!("logq: output truncated to {limit} rows (use --limit to raise)");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Tail {
            file,
            format,
            query,
            lines,
            follow,
            json,
        } => {
            let filter = match tail::TailFilter::compile(query.as_deref()) {
                Ok(f) => f,
                Err(e) => {
                    eprint!("{}", e.render(query.as_deref().unwrap_or_default()));
                    return Ok(ExitCode::from(EXIT_QUERY_ERROR));
                }
            };
            let opts = tail::TailOptions {
                lines,
                follow,
                pretty: !json,
            };
            let errors = tail::run(&file, LineParser::new(format), &filter, opts, &mut stdout)?;
            if errors > 0 {
                eprintln!("logq: skipped {errors} unparseable lines");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Parse { file, format } => {
            let parser = LineParser::new(format);
            let mut input = open_input(&file)?;
            let mut text = String::new();
            input.read_to_string(&mut text)?;
            let mut failed = 0;
            for (i, line) in text.lines().enumerate() {
                match parser.parse(line) {
                    Ok(Some(rec)) => {
                        serde_json::to_writer(&mut stdout, &rec)?;
                        writeln!(stdout)?;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        failed += 1;
                        eprintln!("{}:{}: {e}", file.display(), i + 1);
                    }
                }
            }
            Ok(if failed > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Stats { target } => {
            let v = match &target.server {
                Some(url) => Remote::new(url)?.get("/api/v1/stats")?,
                None => {
                    let s = open_engine(&target.data_dir)?.stats()?;
                    serde_json::json!({
                        "segments": s.segments,
                        "blocks": s.blocks,
                        "records": s.records,
                        "disk_bytes": s.disk_bytes,
                        "min_time": s.min_ts,
                        "max_time": s.max_ts,
                    })
                }
            };
            for key in [
                "segments",
                "blocks",
                "records",
                "disk_bytes",
                "min_time",
                "max_time",
            ] {
                let val = match &v[key] {
                    serde_json::Value::Null => "-".to_owned(),
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                writeln!(stdout, "{key:<11} {val}")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Fields { target } => {
            let v = match &target.server {
                Some(url) => Remote::new(url)?.get("/api/v1/fields")?,
                None => {
                    let fields = open_engine(&target.data_dir)?.fields()?;
                    let list: Vec<_> = fields
                        .into_iter()
                        .map(|(name, st)| serde_json::json!({ "name": name, "present": st.present, "values": st.values }))
                        .collect();
                    serde_json::json!({ "fields": list })
                }
            };
            let rows = v["fields"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| {
                    let values = match f["values"].as_array() {
                        None => "(high cardinality)".to_owned(),
                        Some(vals) => vals
                            .iter()
                            .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned))
                            .collect::<Vec<_>>()
                            .join(", "),
                    };
                    vec![f["name"].clone(), f["present"].clone(), values.into()]
                })
                .collect();
            let table = Table {
                columns: vec!["field".into(), "records".into(), "values".into()],
                rows,
            };
            write_table(&mut stdout, &table, OutputFormat::Table)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Compact { target } => {
            let v = match &target.server {
                Some(url) => Remote::new(url)?.post("/api/v1/compact")?,
                None => {
                    let engine = open_engine(&target.data_dir)?;
                    let r = engine.compact()?;
                    engine.close()?;
                    serde_json::json!({ "merged": r.merged, "created": r.created, "records": r.records })
                }
            };
            let merged = v["merged"].as_array().map_or(0, Vec::len);
            writeln!(
                stdout,
                "compacted {merged} segment group(s), {} records rewritten",
                v["records"]
            )?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn parse_range(
    start: Option<&str>,
    end: Option<&str>,
    now: Timestamp,
) -> anyhow::Result<TimeRange> {
    let parse = |name: &str, v: Option<&str>| -> anyhow::Result<Option<Timestamp>> {
        v.map(|s| Timestamp::parse_relative(s, now).with_context(|| format!("invalid --{name}")))
            .transpose()
    };
    Ok(TimeRange::new(parse("start", start)?, parse("end", end)?))
}
