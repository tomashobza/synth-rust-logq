use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn logq() -> Command {
    let mut cmd = Command::cargo_bin("logq").unwrap();
    cmd.env_remove("LOGQ_DATA_DIR").env_remove("LOGQ_SERVER");
    cmd
}

fn ingested() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    logq()
        .args(["ingest", "-d"])
        .arg(dir.path())
        .arg(fixture("app.ndjson"))
        .arg(fixture("access.log"))
        .arg(fixture("worker.logfmt"))
        .assert()
        .success()
        .stderr(predicate::str::contains("ingested 70 records (1 rejected)"))
        .stderr(predicate::str::contains(
            "worker.logfmt:11: logfmt parse error at column 10",
        ));
    dir
}

fn query_json(dir: &Path, q: &str) -> Vec<Value> {
    let out = logq()
        .args(["query", "-o", "ndjson", "-d"])
        .arg(dir)
        .arg(q)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn ingest_and_aggregate_across_formats() {
    let dir = ingested();
    let rows = query_json(
        dir.path(),
        "status>=400 | stats count() by status | sort status",
    );
    let pairs: Vec<(i64, i64)> = rows
        .iter()
        .map(|r| (r["status"].as_i64().unwrap(), r["count"].as_i64().unwrap()))
        .collect();
    assert_eq!(pairs, vec![(404, 10), (500, 6), (502, 4)]);

    let rows = query_json(dir.path(), "* | stats count() by bin(_time, 1h)");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1]["_time"], "2024-05-01T11:00:00Z");
    assert_eq!(rows[1]["count"], 20);

    let rows = query_json(
        dir.path(),
        "service=worker level=error | fields job_id, duration_ms",
    );
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3]["job_id"], "job-9");
}

#[test]
fn table_csv_and_json_output() {
    let dir = ingested();
    logq()
        .args(["query", "-d"])
        .arg(dir.path())
        .arg("method=GET status=404 | stats count(), sum(bytes) by path | sort path")
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "path           count  sum_bytes\n-------------  -----  ---------\n/static/0.css",
        ));

    logq()
        .args(["query", "-o", "csv", "-d"])
        .arg(dir.path())
        .arg("* | stats count() by level | sort level")
        .assert()
        .success()
        .stdout("level,count\ndebug,6\nerror,14\ninfo,40\nwarn,10\n");

    let out = logq()
        .args(["query", "-o", "json", "-d"])
        .arg(dir.path())
        .arg("\"TIMED OUT\" | head 3")
        .output()
        .unwrap();
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 3);
    assert_eq!(parsed[0]["http.method"], "POST");
}

#[test]
fn time_range_flags_and_truncation() {
    let dir = ingested();
    let rows = query_json(dir.path(), "* | stats count()");
    assert_eq!(rows[0]["count"], 70);
    logq()
        .args([
            "query",
            "-o",
            "csv",
            "--start",
            "2024-05-01T11:00:00Z",
            "--end",
            "2024-05-01T12:00:00Z",
            "-d",
        ])
        .arg(dir.path())
        .arg("* | stats count()")
        .assert()
        .success()
        .stdout("count\n20\n");
    logq()
        .args(["query", "-o", "ndjson", "-n", "5", "-d"])
        .arg(dir.path())
        .arg("*")
        .assert()
        .success()
        .stderr(predicate::str::contains("truncated to 5 rows"));
    logq()
        .args(["query", "--start", "last tuesday", "-d"])
        .arg(dir.path())
        .arg("*")
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid --start"));
}

#[test]
fn query_errors_exit_2_with_caret() {
    let dir = tempfile::tempdir().unwrap();
    logq()
        .args(["query", "-d"])
        .arg(dir.path())
        .arg("level=error | stats count() by service | sort -cnt")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("unknown column `cnt`"))
        .stderr(predicate::str::contains("^^^"))
        .stderr(predicate::str::contains("did you mean `count`?"));
}

#[test]
fn explain_shows_pruning() {
    logq()
        .args(["query", "--explain"])
        .arg("_time >= \"2024-05-01T11:00:00Z\" service in (api, web) | stats count()")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "time: [2024-05-01T11:00:00Z, +inf)",
        ))
        .stdout(predicate::str::contains(
            "prune: service in [Str(\"api\"), Str(\"web\")]",
        ));
}

#[test]
fn stats_fields_compact() {
    let dir = ingested();
    // a second ingest creates a second segment so compaction has work to do
    logq()
        .args(["ingest", "-f", "combined", "-d"])
        .arg(dir.path())
        .arg(fixture("access.log"))
        .assert()
        .success();
    logq()
        .args(["stats", "-d"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("records     90"))
        .stdout(predicate::str::contains("segments    2"))
        .stdout(predicate::str::contains("min_time    2024-05-01T10:00:00Z"));
    logq()
        .args(["fields", "-d"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "service      50       api, billing, search, worker",
        ));
    logq()
        .args(["compact", "-d"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout("compacted 1 segment group(s), 90 records rewritten\n");
    logq()
        .args(["stats", "-d"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("segments    1"));
}

#[test]
fn ingest_from_stdin_and_rejects_all_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    logq()
        .args(["ingest", "-f", "logfmt", "-d"])
        .arg(dir.path())
        .arg("-")
        .write_stdin("level=info a=1\nlevel=warn a=2\n")
        .assert()
        .success()
        .stderr(predicate::str::contains("ingested 2 records"));
    logq()
        .args(["ingest", "-f", "json", "-d"])
        .arg(dir.path())
        .arg("-")
        .write_stdin("nope\n")
        .assert()
        .failure();
    logq()
        .args(["ingest", "-d"])
        .arg(dir.path())
        .arg("/definitely/missing.log")
        .assert()
        .failure()
        .stderr(predicate::str::contains("opening /definitely/missing.log"));
}

#[test]
fn parse_prints_ndjson() {
    let out = logq()
        .args(["parse", "-f", "combined"])
        .arg(fixture("access.log"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let first: Value = serde_json::from_str(
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["_time"], "2024-05-01T11:00:00Z");
    assert_eq!(first["remote_user"], "alice");
    assert_eq!(first["status"], 200);
    logq()
        .arg("parse")
        .arg(fixture("worker.logfmt"))
        .assert()
        .failure();
}

#[test]
fn tail_last_lines() {
    logq()
        .args(["tail", "-n", "2", "-q", "level=error"])
        .arg(fixture("worker.logfmt"))
        .assert()
        .success()
        .stdout(
            "2024-05-01T12:00:06Z ERROR [worker] processed batch 6 duration_ms=66 job_id=job-6\n\
             2024-05-01T12:00:09Z ERROR [worker] processed batch 9 duration_ms=99 job_id=job-9\n",
        )
        .stderr(predicate::str::contains("skipped 1 unparseable lines"));
    logq()
        .args([
            "tail",
            "--json",
            "-n",
            "1",
            "-q",
            "status=500 | fields service",
        ])
        .arg(fixture("app.ndjson"))
        .assert()
        .success()
        .stdout("{\"service\":\"search\"}\n");
    logq()
        .args(["tail", "-q", "* | stats count()"])
        .arg(fixture("app.ndjson"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("cannot be used with tail"));
}

#[test]
fn tail_follow_prints_appended_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.log");
    std::fs::write(&path, "level=info n=0\n").unwrap();
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("logq"))
        .args(["tail", "-F", "--json", "-f", "logfmt", "-q", "level=error"])
        .arg(&path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });

    std::thread::sleep(Duration::from_millis(300));
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(f, "level=error n=1").unwrap();
    writeln!(f, "level=info n=2").unwrap();
    // a line written in two parts must not be emitted until complete
    write!(f, "level=error ").unwrap();
    f.flush().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    writeln!(f, "n=3").unwrap();

    let first = rx.recv_timeout(Duration::from_secs(5)).expect("first line");
    let second = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("second line");
    child.kill().unwrap();
    child.wait().unwrap();
    let a: Value = serde_json::from_str(&first).unwrap();
    let b: Value = serde_json::from_str(&second).unwrap();
    assert_eq!(a["n"], 1);
    assert_eq!(b["n"], 3);
}

#[test]
fn locked_data_dir_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let _store = logq_store::Store::open(dir.path(), Default::default()).unwrap();
    logq()
        .args(["stats", "-d"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("in use by another process"));
}

struct TestServer {
    url: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(dir: &Path) -> Self {
        let dir = dir.to_owned();
        let (addr_tx, addr_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let mut cfg = logq_server::ServerConfig::new("127.0.0.1:0".parse().unwrap(), dir);
                cfg.store.fsync = false;
                let server = logq_server::spawn(cfg).await.unwrap();
                addr_tx.send(server.addr).unwrap();
                let _ = stop_rx.await;
                server.shutdown().await.unwrap();
            });
        });
        let addr = addr_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        Self {
            url: format!("http://{addr}"),
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[test]
fn remote_mode_talks_to_server() {
    let dir = tempfile::tempdir().unwrap();
    let server = TestServer::start(dir.path());
    logq()
        .args(["ingest", "-s", &server.url])
        .arg(fixture("app.ndjson"))
        .arg(fixture("worker.logfmt"))
        .assert()
        .success()
        .stderr(predicate::str::contains("ingested 50 records (1 rejected)"))
        .stderr(predicate::str::contains("worker.logfmt:11:"));
    logq()
        .args(["query", "-o", "csv", "-s", &server.url])
        .arg("level=error | stats count() by service | sort service")
        .assert()
        .success()
        .stdout("service,count\napi,2\nbilling,2\nsearch,2\nworker,4\n");
    logq()
        .args(["query", "-s", &server.url])
        .arg("level=error |")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("expected a stage name"));
    logq()
        .args(["stats", "-s", &server.url])
        .assert()
        .success()
        .stdout(predicate::str::contains("records     50"));
    logq()
        .args(["fields", "-s", &server.url])
        .assert()
        .success()
        .stdout(predicate::str::contains("job_id"));
    logq()
        .args(["compact", "-s", &server.url])
        .assert()
        .success();
    logq()
        .args(["query", "-s", "http://127.0.0.1:9", "*"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("connecting to"));
}
