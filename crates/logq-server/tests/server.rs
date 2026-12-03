//! End-to-end tests against a real listener.

use std::net::SocketAddr;
use std::time::Duration;

use logq_server::{RunningServer, ServerConfig, TlsConfig};
use serde_json::{Value, json};

async fn start(dir: &std::path::Path) -> RunningServer {
    let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), dir);
    cfg.store.fsync = false;
    cfg.max_rows = 1000;
    logq_server::spawn(cfg).await.unwrap()
}

fn client() -> reqwest::Client {
    logq_server::install_crypto_provider();
    reqwest::Client::new()
}

fn url(addr: SocketAddr, path: &str) -> String {
    format!("http://{addr}{path}")
}

const NDJSON: &str = r#"{"timestamp":"2024-05-01T10:00:00Z","level":"info","service":"api","status":200,"latency_ms":12}
{"timestamp":"2024-05-01T10:00:01Z","level":"error","service":"api","status":503,"latency_ms":950,"msg":"upstream timed out"}
{"timestamp":"2024-05-01T10:00:02Z","level":"error","service":"billing","status":500,"latency_ms":20,"msg":"db connection reset"}
{"timestamp":"2024-05-01T10:00:03Z","level":"warn","service":"api","status":429,"latency_ms":3}
{"timestamp":"2024-05-01T10:05:00Z","level":"error","service":"api","status":502,"latency_ms":40}
not json at all
"#;

#[tokio::test]
async fn ingest_query_stats_compact() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let http = client();

    let health: Value = http
        .get(url(server.addr, "/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");

    let resp = http
        .post(url(server.addr, "/api/v1/ingest?format=json"))
        .body(NDJSON)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let report: Value = resp.json().await.unwrap();
    assert_eq!(report["accepted"], 5);
    assert_eq!(report["rejected"], 1);
    assert_eq!(report["errors"][0]["line"], 6);

    let resp = http
        .post(url(server.addr, "/api/v1/query"))
        .json(&json!({ "query": "level=error status>=500 | stats count(), p50(latency_ms) by service | sort -count" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["columns"],
        json!(["service", "count", "p50_latency_ms"])
    );
    assert_eq!(body["rows"][0], json!(["api", 2, 495.0]));
    assert_eq!(body["rows"][1], json!(["billing", 1, 20.0]));
    assert_eq!(body["stats"]["records_matched"], 3);

    // external time range via query string
    let body: Value = http
        .get(url(server.addr, "/api/v1/query"))
        .query(&[
            ("q", "* | stats count()"),
            ("start", "2024-05-01T10:00:01Z"),
            ("end", "2024-05-01T10:01:00Z"),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["rows"][0][0], 3);

    // second ingest in logfmt goes to the same store
    let resp = http
        .post(url(server.addr, "/api/v1/ingest?format=logfmt"))
        .body("time=2024-05-01T11:00:00Z level=error service=search status=500\n")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let stats: Value = http
        .get(url(server.addr, "/api/v1/stats"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["records"], 6);
    assert_eq!(stats["min_time"], "2024-05-01T10:00:00Z");

    let fields: Value = http
        .get(url(server.addr, "/api/v1/fields"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let service = fields["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "service")
        .unwrap();
    assert_eq!(service["values"], json!(["api", "billing", "search"]));

    let compact: Value = http
        .post(url(server.addr, "/api/v1/compact"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // both ingests landed in one active segment, so compaction only seals it
    assert_eq!(compact["merged"], json!([]));
    let stats: Value = http
        .get(url(server.addr, "/api/v1/stats"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["segments"], 1);

    let body: Value = http
        .get(url(server.addr, "/api/v1/query"))
        .query(&[("q", "service=search")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    assert_eq!(body["scan"]["segments_total"], 1);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn query_errors_include_span_and_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let resp = client()
        .get(url(server.addr, "/api/v1/query"))
        .query(&[("q", "level=error | stast count()")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["message"], "unknown stage `stast`");
    assert_eq!(body["error"]["span"], json!({ "start": 14, "end": 19 }));
    assert_eq!(body["error"]["help"], "did you mean `stats`?");
    assert!(
        body["error"]["rendered"]
            .as_str()
            .unwrap()
            .contains("^^^^^")
    );

    let resp = client()
        .post(url(server.addr, "/api/v1/ingest"))
        .body("{broken\n")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "all lines rejected");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn graceful_shutdown_persists_data_and_frees_port() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let addr = server.addr;
    let http = client();
    let lines: String = (0..500).map(|i| format!("level=info i={i}\n")).collect();
    let resp = http
        .post(url(addr, "/api/v1/ingest"))
        .body(lines)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    server.shutdown().await.unwrap();

    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            http.get(url(addr, "/health")).send()
        )
        .await
        .map(|r| r.is_err())
        .unwrap_or(true),
        "server must stop accepting requests"
    );

    // the store was sealed: reopening needs no recovery and sees everything
    let (store, report) =
        logq_store::Store::open_with_report(dir.path(), Default::default()).unwrap();
    assert!(report.recovered_segments.is_empty(), "{report:?}");
    assert_eq!(store.stats().records, 500);
}

#[tokio::test]
async fn second_server_on_same_dir_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), dir.path());
    cfg.store.fsync = false;
    let err = logq_server::spawn(cfg).await.unwrap_err();
    assert!(format!("{err:#}").contains("in use"), "{err:#}");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn serves_https_with_rustls() {
    logq_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.signing_key.serialize_pem()).unwrap();

    let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().join("data"));
    cfg.store.fsync = false;
    cfg.tls = Some(TlsConfig {
        cert: cert_path,
        key: key_path,
    });
    let server = logq_server::spawn(cfg).await.unwrap();

    let tls_client = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(cert.cert.pem().as_bytes()).unwrap()])
        .resolve("localhost", server.addr)
        .build()
        .unwrap();
    let health: Value = tls_client
        .get(format!("https://localhost:{}/health", server.addr.port()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");

    // plain HTTP against the TLS port must not work
    let plain = client().get(url(server.addr, "/health")).send().await;
    assert!(plain.is_err() || !plain.unwrap().status().is_success());
    server.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn binary_shuts_down_on_sigterm() {
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_logq-server"))
        .args([
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--no-fsync",
            "--data-dir",
        ])
        .arg(dir.path())
        .env("LOGQ_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let http = client();
    let base = format!("http://127.0.0.1:{port}");
    let mut up = false;
    for _ in 0..100 {
        if http.get(format!("{base}/health")).send().await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(up, "server did not come up");
    let resp = http
        .post(format!("{base}/api/v1/ingest"))
        .body("level=info a=1\nlevel=warn a=2\n")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let exit = tokio::task::spawn_blocking(move || child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(exit.success(), "exit status {exit:?}");

    let (store, report) =
        logq_store::Store::open_with_report(dir.path(), Default::default()).unwrap();
    assert!(report.recovered_segments.is_empty());
    assert_eq!(store.stats().records, 2);
}
