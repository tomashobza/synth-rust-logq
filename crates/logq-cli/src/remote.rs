//! Thin client for a running `logq-server`.

use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::output::Table;

#[derive(Debug)]
pub struct Remote {
    base: String,
    http: reqwest::Client,
    rt: tokio::runtime::Runtime,
}

#[derive(Debug, Deserialize)]
pub struct RemoteIngest {
    pub accepted: u64,
    pub rejected: u64,
    #[serde(default)]
    pub errors: Vec<RemoteLineError>,
}

#[derive(Debug, Deserialize)]
pub struct RemoteLineError {
    pub line: usize,
    pub message: String,
}

/// A query error returned by the server, already rendered against the source.
#[derive(Debug)]
pub struct RemoteQueryError {
    pub rendered: String,
}

impl std::fmt::Display for RemoteQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.rendered.trim_end())
    }
}

impl std::error::Error for RemoteQueryError {}

impl Remote {
    pub fn new(base: &str) -> anyhow::Result<Self> {
        logq_server::install_crypto_provider();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let http = reqwest::Client::builder()
            .user_agent(concat!("logq/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            http,
            rt,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn json(resp: reqwest::Response) -> anyhow::Result<(reqwest::StatusCode, Value)> {
        let status = resp.status();
        let text = resp.text().await?;
        let body = serde_json::from_str(&text).with_context(|| {
            format!("server returned {status} with a non-JSON body: {text:.200}")
        })?;
        Ok((status, body))
    }

    pub fn ingest(&self, format: &str, body: String) -> anyhow::Result<RemoteIngest> {
        self.rt.block_on(async {
            let resp = self
                .http
                .post(self.url("/api/v1/ingest"))
                .query(&[("format", format)])
                .body(body)
                .send()
                .await
                .with_context(|| format!("connecting to {}", self.base))?;
            let (status, body) = Self::json(resp).await?;
            if !status.is_success() && body.get("accepted").is_none() {
                bail!("ingest failed ({status}): {}", body["error"]["message"]);
            }
            Ok(serde_json::from_value(body)?)
        })
    }

    pub fn query(
        &self,
        query: &str,
        start: Option<&str>,
        end: Option<&str>,
        limit: Option<usize>,
    ) -> anyhow::Result<(Table, bool)> {
        self.rt.block_on(async {
            let mut req = serde_json::json!({ "query": query });
            if let Some(s) = start {
                req["start"] = s.into();
            }
            if let Some(e) = end {
                req["end"] = e.into();
            }
            if let Some(l) = limit {
                req["limit"] = l.into();
            }
            let resp = self
                .http
                .post(self.url("/api/v1/query"))
                .json(&req)
                .send()
                .await
                .with_context(|| format!("connecting to {}", self.base))?;
            let (status, body) = Self::json(resp).await?;
            if !status.is_success() {
                let err = &body["error"];
                if let Some(rendered) = err["rendered"].as_str() {
                    return Err(RemoteQueryError {
                        rendered: rendered.to_owned(),
                    }
                    .into());
                }
                bail!("query failed ({status}): {}", err["message"]);
            }
            let columns = serde_json::from_value(body["columns"].clone()).context("bad columns")?;
            let rows = serde_json::from_value(body["rows"].clone()).context("bad rows")?;
            Ok((
                Table { columns, rows },
                body["truncated"].as_bool().unwrap_or(false),
            ))
        })
    }

    pub fn get(&self, path: &str) -> anyhow::Result<Value> {
        self.rt.block_on(async {
            let resp = self.http.get(self.url(path)).send().await?;
            let (status, body) = Self::json(resp).await?;
            if !status.is_success() {
                bail!("{path} failed ({status}): {}", body["error"]["message"]);
            }
            Ok(body)
        })
    }

    pub fn post(&self, path: &str) -> anyhow::Result<Value> {
        self.rt.block_on(async {
            let resp = self.http.post(self.url(path)).send().await?;
            let (status, body) = Self::json(resp).await?;
            if !status.is_success() {
                bail!("{path} failed ({status}): {}", body["error"]["message"]);
            }
            Ok(body)
        })
    }
}
