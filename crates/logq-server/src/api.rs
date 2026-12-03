//! HTTP routes.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use logq_core::{Format, LineParser, TimeRange, Timestamp};
use logq_query::{PlanOptions, QueryError};
use serde::Deserialize;
use serde_json::json;

use crate::engine::{Engine, EngineError};

#[derive(Debug, Clone)]
pub struct AppState {
    pub engine: Arc<Engine>,
    /// Default and maximum number of rows a query may return.
    pub max_rows: usize,
}

pub fn router(state: AppState, max_body_bytes: usize) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/ingest", post(ingest))
        .route("/api/v1/query", get(query_get).post(query_post))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/fields", get(fields))
        .route("/api/v1/compact", post(compact))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .with_state(state)
}

/// JSON error body: `{"error": {"message": ..., ...}}`.
#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    Query { err: QueryError, source: String },
    Internal(String),
    NotFound,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, json!({ "message": m })),
            ApiError::Query { err, source } => (
                StatusCode::BAD_REQUEST,
                json!({
                    "message": err.message,
                    "span": { "start": err.span.start, "end": err.span.end },
                    "help": err.help,
                    "rendered": err.render(&source),
                }),
            ),
            ApiError::Internal(m) => {
                tracing::error!(error = %m, "request failed");
                (StatusCode::INTERNAL_SERVER_ERROR, json!({ "message": m }))
            }
            ApiError::NotFound => (StatusCode::NOT_FOUND, json!({ "message": "not found" })),
        };
        (status, Json(json!({ "error": body }))).into_response()
    }
}

impl From<logq_store::StoreError> for ApiError {
    fn from(e: logq_store::StoreError) -> Self {
        ApiError::Internal(e.to_string())
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(format!("worker task failed: {e}")))
}

async fn not_found() -> ApiError {
    ApiError::NotFound
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

#[derive(Debug, Deserialize)]
struct IngestParams {
    format: Option<String>,
}

async fn ingest(
    State(state): State<AppState>,
    Query(params): Query<IngestParams>,
    body: String,
) -> Result<Response, ApiError> {
    let format: Format = match params.format.as_deref() {
        None => Format::Auto,
        Some(f) => f.parse().map_err(ApiError::BadRequest)?,
    };
    let parser = LineParser::new(format);
    let engine = state.engine.clone();
    let report = blocking(move || engine.ingest(&body, &parser)).await??;
    tracing::debug!(
        accepted = report.accepted,
        rejected = report.rejected,
        "ingest"
    );
    let status = if report.accepted == 0 && report.rejected > 0 {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    Ok((status, Json(report)).into_response())
}

#[derive(Debug, Deserialize)]
struct QueryRequest {
    #[serde(alias = "q")]
    query: String,
    start: Option<String>,
    end: Option<String>,
    limit: Option<usize>,
}

async fn query_get(
    State(state): State<AppState>,
    Query(req): Query<QueryRequest>,
) -> Result<Response, ApiError> {
    run_query(state, req).await
}

async fn query_post(
    State(state): State<AppState>,
    Json(req): Json<QueryRequest>,
) -> Result<Response, ApiError> {
    run_query(state, req).await
}

fn parse_bound(name: &str, v: Option<&str>, now: Timestamp) -> Result<Option<Timestamp>, ApiError> {
    v.map(|s| {
        Timestamp::parse_relative(s, now)
            .map_err(|e| ApiError::BadRequest(format!("invalid `{name}`: {e}")))
    })
    .transpose()
}

async fn run_query(state: AppState, req: QueryRequest) -> Result<Response, ApiError> {
    let now = Timestamp::now();
    let range = TimeRange::new(
        parse_bound("start", req.start.as_deref(), now)?,
        parse_bound("end", req.end.as_deref(), now)?,
    );
    let max_rows = req.limit.unwrap_or(state.max_rows).min(state.max_rows);
    let opts = PlanOptions {
        now,
        range,
        max_rows: Some(max_rows),
    };
    let engine = state.engine.clone();
    let src = req.query;
    let (src, result) = blocking(move || {
        let r = engine.query(&src, opts);
        (src, r)
    })
    .await?;
    match result {
        Ok(output) => Ok(Json(output).into_response()),
        Err(EngineError::Query(err)) => Err(ApiError::Query { err, source: src }),
        Err(EngineError::Store(e)) => Err(e.into()),
    }
}

async fn stats(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let engine = state.engine.clone();
    let s = blocking(move || engine.stats()).await??;
    Ok(Json(json!({
        "segments": s.segments,
        "blocks": s.blocks,
        "records": s.records,
        "buffered_records": s.buffered_records,
        "disk_bytes": s.disk_bytes,
        "min_time": s.min_ts,
        "max_time": s.max_ts,
    })))
}

async fn fields(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let engine = state.engine.clone();
    let fields = blocking(move || engine.fields()).await??;
    let list: Vec<serde_json::Value> = fields
        .into_iter()
        .map(|(name, st)| {
            json!({
                "name": name,
                "present": st.present,
                "values": st.values.map(|v| v.into_iter().collect::<Vec<_>>()),
            })
        })
        .collect();
    Ok(Json(json!({ "fields": list })))
}

async fn compact(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let engine = state.engine.clone();
    let r = blocking(move || engine.compact()).await??;
    Ok(Json(
        json!({ "merged": r.merged, "created": r.created, "records": r.records }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn app() -> (tempfile::TempDir, Router) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(
            dir.path(),
            logq_store::StoreOptions {
                fsync: false,
                ..Default::default()
            },
        )
        .unwrap();
        let state = AppState {
            engine: Arc::new(engine),
            max_rows: 5,
        };
        (dir, router(state, 1024))
    }

    async fn call(app: &Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn routes_and_errors() {
        let (_d, app) = app();
        let (s, body) = call(&app, Request::get("/health").body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(body["status"], "ok");

        let (s, _) = call(&app, Request::get("/nope").body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        let (s, body) = call(
            &app,
            Request::post("/api/v1/ingest?format=xml")
                .body(Body::from("a=1"))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown format")
        );

        let big = "a=1\n".repeat(400);
        let (s, _) = call(
            &app,
            Request::post("/api/v1/ingest")
                .body(Body::from(big))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);

        let lines = (0..10).map(|i| format!("i={i}\n")).collect::<String>();
        let (s, body) = call(
            &app,
            Request::post("/api/v1/ingest")
                .body(Body::from(lines))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(body["accepted"], 10);

        let (s, body) = call(
            &app,
            Request::get("/api/v1/query?q=*&limit=100")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            body["rows"].as_array().unwrap().len(),
            5,
            "server max_rows caps the limit"
        );
        assert_eq!(body["truncated"], true);

        let (s, body) = call(
            &app,
            Request::get("/api/v1/query?q=*&start=garbage")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert!(body["error"]["message"].as_str().unwrap().contains("start"));
    }
}
