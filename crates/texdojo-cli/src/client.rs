//! HTTP client for the TeX dojo API.

use std::io::Write;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use texdojo_api::{ApiError, Event, Stream};

pub struct Client {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
}

/// How a streamed run ended.
pub struct RunEnd {
    pub exit_code: Option<i64>,
    pub timed_out: bool,
    pub elapsed_ms: u64,
}

impl Client {
    pub fn new(base: &str, token: Option<String>) -> Result<Client> {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .user_agent(concat!("texdojo-cli/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Client {
            base: base.trim_end_matches('/').to_string(),
            token,
            http,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn req(&self, method: Method, path: &str) -> RequestBuilder {
        let r = self.http.request(method, format!("{}{path}", self.base));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    async fn check(resp: Response) -> Result<Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let text = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<ApiError>(&text)
            .map(|e| e.error)
            .unwrap_or_else(|_| text.chars().take(300).collect());
        Err(HttpError { status, msg }.into())
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .req(Method::GET, path)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Ok(Self::check(resp).await?.json().await?)
    }

    pub async fn send_json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let resp = self
            .req(method, path)
            .json(body)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Ok(Self::check(resp).await?.json().await?)
    }

    pub async fn delete(&self, path: &str) -> Result<()> {
        let resp = self
            .req(Method::DELETE, path)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Self::check(resp).await?;
        Ok(())
    }

    pub async fn put_bytes<T: DeserializeOwned>(&self, path: &str, body: Vec<u8>) -> Result<T> {
        let resp = self
            .req(Method::PUT, path)
            .header("content-type", "application/gzip")
            .body(body)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Ok(Self::check(resp).await?.json().await?)
    }

    pub async fn get_text(&self, path: &str) -> Result<String> {
        let resp = self
            .req(Method::GET, path)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Ok(Self::check(resp).await?.text().await?)
    }

    /// POSTs with no body.
    pub async fn post_empty<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .req(Method::POST, path)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Ok(Self::check(resp).await?.json().await?)
    }

    /// POSTs nothing and expects no body back.
    pub async fn post_unit(&self, path: &str) -> Result<()> {
        let resp = self
            .req(Method::POST, path)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Self::check(resp).await?;
        Ok(())
    }

    /// Fetches a file; `None` on 404.
    pub async fn get_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let resp = self
            .req(Method::GET, path)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(Self::check(resp).await?.bytes().await?.to_vec()))
    }

    /// POSTs `body` and prints the streamed events until the run ends.
    pub async fn stream<B: Serialize>(&self, path: &str, body: &B) -> Result<RunEnd> {
        let resp = self
            .req(Method::POST, path)
            .json(body)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        let mut bytes = Self::check(resp).await?.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut out = std::io::stdout();
        let mut err = std::io::stderr();
        while let Some(chunk) = bytes.next().await {
            buf.extend_from_slice(&chunk.context("connection to the server dropped")?);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = &line[..line.len() - 1];
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_slice::<Event>(line)? {
                    Event::Log { stream, text } => {
                        let w: &mut dyn Write = match stream {
                            Stream::Stdout => &mut out,
                            Stream::Stderr => &mut err,
                        };
                        // A closed pipe (e.g. `| head`) must not abort the run.
                        let _ = w.write_all(text.as_bytes()).and_then(|_| w.flush());
                    }
                    Event::Done {
                        exit_code,
                        timed_out,
                        elapsed_ms,
                    } => {
                        return Ok(RunEnd {
                            exit_code,
                            timed_out,
                            elapsed_ms,
                        })
                    }
                    Event::Error { message } => bail!("server: {message}"),
                    Event::Started {
                        build_id: _,
                        commit,
                    } => {
                        let _ = writeln!(
                            err,
                            "texdojo: compiling {}",
                            &commit[..commit.len().min(10)]
                        );
                    }
                }
            }
        }
        bail!("the server closed the stream before the run finished")
    }

    /// GETs an ndjson stream and hands each JSON line to `f` until it returns
    /// false or the stream ends.
    pub async fn follow(
        &self,
        path: &str,
        mut f: impl FnMut(serde_json::Value) -> bool,
    ) -> Result<()> {
        let resp = self
            .req(Method::GET, path)
            .send()
            .await
            .with_context(|| self.unreachable())?;
        let mut bytes = Self::check(resp).await?.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = bytes.next().await {
            buf.extend_from_slice(&chunk.context("connection to the server dropped")?);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) {
                    if !f(v) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    fn unreachable(&self) -> String {
        format!("could not reach the TeX dojo server at {}", self.base)
    }
}

/// A non-2xx answer from the server.
#[derive(Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub msg: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.msg, self.status)
    }
}

impl std::error::Error for HttpError {}

pub fn is_status(e: &anyhow::Error, status: StatusCode) -> bool {
    e.downcast_ref::<HttpError>()
        .is_some_and(|h| h.status == status)
}

pub fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HttpError>()
        .is_some_and(|h| h.status == StatusCode::NOT_FOUND)
}
