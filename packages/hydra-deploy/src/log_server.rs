//! Embedded read-only HTTP server serving private deploy switch logs over Tailscale.

use std::net::SocketAddr;

use askama::Template;
use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::format::{
    format_duration, is_safe_dep_id, is_safe_host, log_duration_seconds, non_empty, safe_http_url,
    short_store_hash, strip_ansi,
};
use crate::models::{DeployLog, DeployMeta};
use crate::nats::{NatsStore, get_json};

const CSP_VALUE: &str = "default-src 'none'; style-src 'unsafe-inline'";

/// Invalid `host:port` listen address error.
#[derive(Debug, Error)]
#[error("Invalid listen address {spec:?}; expected host:port")]
pub struct ListenAddrError {
    spec: String,
}

/// Handle to a running embedded deploy log HTTP server.
pub struct LogServerHandle {
    pub addr: SocketAddr,
    pub task: JoinHandle<()>,
}

/// Parse a `host:port` listen specification (supports hostnames, bracketed IPv6, and port `0`).
///
/// # Errors
/// Returns [`ListenAddrError`] if `spec` lacks `:`, or has an invalid/out-of-range port.
pub fn parse_listen_addr(spec: &str) -> Result<(String, u16), ListenAddrError> {
    let invalid = || ListenAddrError {
        spec: spec.to_owned(),
    };
    let (raw_host, port_raw) = spec.rsplit_once(':').ok_or_else(invalid)?;
    let trimmed = raw_host.trim();
    let host = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let port = port_raw.parse::<u16>().map_err(|_| invalid())?;
    Ok((host.to_owned(), port))
}

fn clean_section(raw: Option<&str>, empty_fallback: &str) -> String {
    raw.map(|s| strip_ansi(s).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| empty_fallback.to_owned())
}

#[derive(Template)]
#[template(path = "deploy_log.html")]
struct DeployLogTemplate<'a> {
    host: &'a str,
    deployment_id: u64,
    phase: &'a str,
    duration: String,
    rev: &'a str,
    store_path: &'a str,
    prev_path: &'a str,
    env_url: Option<&'a str>,
    runlog_url: Option<&'a str>,
    diff_text: String,
    log_text: String,
}

#[allow(clippy::cast_precision_loss)]
fn build_log_template<'a>(
    host: &'a str,
    deployment_id: u64,
    log_data: &'a DeployLog,
    meta: Option<&'a DeployMeta>,
) -> DeployLogTemplate<'a> {
    DeployLogTemplate {
        host,
        deployment_id,
        phase: non_empty(log_data.phase.as_deref()).unwrap_or("unknown"),
        duration: format_duration(log_duration_seconds(Some(log_data)).map(|s| s as f64)),
        rev: meta.and_then(|m| m.rev.as_deref()).unwrap_or(""),
        store_path: non_empty(log_data.store_path.as_deref())
            .or_else(|| meta.and_then(|m| m.store_path.as_deref()))
            .unwrap_or(""),
        prev_path: log_data.previous_path.as_deref().unwrap_or(""),
        env_url: safe_http_url(meta.and_then(|m| m.environment_url.as_deref())),
        runlog_url: safe_http_url(meta.and_then(|m| m.log_url.as_deref())),
        diff_text: clean_section(log_data.diff.as_deref(), "(no package changes)"),
        log_text: clean_section(log_data.log.as_deref(), "(no log output captured)"),
    }
}

/// Render a deploy log entry as plain text.
#[must_use]
pub fn render_deploy_log_text(
    host: &str,
    deployment_id: u64,
    log_data: &DeployLog,
    meta: Option<&DeployMeta>,
) -> String {
    let tmpl = build_log_template(host, deployment_id, log_data, meta);
    let mut header = vec![
        format!("Host: {host}"),
        format!("Deployment: {deployment_id}"),
        format!("Phase: {}", tmpl.phase),
    ];
    for (label, value) in [
        ("Duration", tmpl.duration.as_str()),
        ("Revision", tmpl.rev),
        ("Store path", tmpl.store_path),
        ("Previous path", tmpl.prev_path),
    ] {
        if !value.is_empty() {
            header.push(format!("{label}: {value}"));
        }
    }
    format!(
        "{}\n\n=== Closure diff ===\n{}\n\n=== Deploy switch log ===\n{}\n",
        header.join("\n"),
        tmpl.diff_text,
        tmpl.log_text
    )
}

/// Render a deploy log entry as a minimal, auto-escaped HTML5 document.
#[must_use]
pub fn render_deploy_log_html(
    host: &str,
    deployment_id: u64,
    log_data: &DeployLog,
    meta: Option<&DeployMeta>,
) -> String {
    let mut html = build_log_template(host, deployment_id, log_data, meta)
        .render()
        .unwrap_or_default();
    html.push('\n');
    html
}

struct IndexRow {
    host: String,
    deployment_id: Option<u64>,
    has_log: bool,
    short_hash: String,
    state: String,
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate {
    rows: Vec<IndexRow>,
}

/// Render an HTML index listing the latest deployment per host.
pub async fn render_index_html<S: NatsStore>(nats: &S) -> String {
    let mut entries = Vec::new();
    for key in nats.list_host_meta_keys().await {
        let Some(meta) = get_json::<S, DeployMeta>(nats, "deploy_meta", &key).await else {
            continue;
        };
        if let Some(host) = meta.host.as_deref()
            && is_safe_host(host)
        {
            entries.push((host.to_owned(), meta));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut rows = Vec::with_capacity(entries.len());
    for (host, meta) in entries {
        let short_hash = meta
            .store_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(String::new, short_store_hash);
        let (has_log, state) = match meta.deployment_id {
            Some(dep_id) => {
                let log_data: Option<DeployLog> =
                    get_json(nats, "deploy_logs", &format!("{host}_{dep_id}")).await;
                let state = log_data
                    .as_ref()
                    .and_then(|d| d.phase.as_deref())
                    .unwrap_or_else(|| {
                        if meta.timed_out {
                            "timed_out"
                        } else {
                            non_empty(meta.last_check_key.as_deref()).unwrap_or("queued")
                        }
                    })
                    .to_owned();
                (log_data.is_some(), state)
            }
            None => (false, "unknown".to_owned()),
        };
        rows.push(IndexRow {
            host,
            deployment_id: meta.deployment_id,
            has_log,
            short_hash,
            state,
        });
    }

    let mut html = IndexTemplate { rows }.render().unwrap_or_default();
    html.push('\n');
    html
}

fn build_response(status: StatusCode, body: String, is_html: bool) -> Response {
    let mut resp = (status, body).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if is_html {
            "text/html; charset=utf-8"
        } else {
            "text/plain; charset=utf-8"
        }),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if is_html {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP_VALUE),
        );
    }
    resp
}

#[derive(Deserialize)]
struct RawQuery {
    raw: Option<String>,
}

async fn handle_request<S: NatsStore>(
    State(nats): State<S>,
    method: Method,
    uri: Uri,
    query: Result<Query<RawQuery>, QueryRejection>,
) -> Response {
    if method != Method::GET {
        return build_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method not allowed.\n".to_owned(),
            false,
        );
    }

    let path = uri.path();
    if path.starts_with("//") || uri.authority().is_some() {
        return build_response(StatusCode::NOT_FOUND, "Not found.\n".to_owned(), false);
    }
    if path == "/healthz" {
        return build_response(StatusCode::OK, "ok\n".to_owned(), false);
    }
    if path == "/" {
        return build_response(StatusCode::OK, render_index_html(&nats).await, true);
    }

    let mut segs = path.trim_start_matches('/').split('/');
    let (Some(host), Some(raw_dep), None) = (segs.next(), segs.next(), segs.next()) else {
        return build_response(StatusCode::NOT_FOUND, "Not found.\n".to_owned(), false);
    };
    let (dep_str, has_txt_ext) = raw_dep
        .strip_suffix(".txt")
        .map_or((raw_dep, false), |stem| (stem, true));
    let raw = has_txt_ext || matches!(query, Ok(Query(q)) if q.raw.as_deref() == Some("1"));
    if !is_safe_host(host) || !is_safe_dep_id(dep_str) {
        return build_response(StatusCode::NOT_FOUND, "Not found.\n".to_owned(), false);
    }
    let Ok(deployment_id) = dep_str.parse::<u64>() else {
        return build_response(StatusCode::NOT_FOUND, "Not found.\n".to_owned(), false);
    };

    let Some(log_data) =
        get_json::<S, DeployLog>(&nats, "deploy_logs", &format!("{host}_{deployment_id}")).await
    else {
        return build_response(
            StatusCode::NOT_FOUND,
            "Deploy log not found.\n".to_owned(),
            false,
        );
    };
    let meta: Option<DeployMeta> =
        get_json(&nats, "deploy_meta", &format!("dep_{deployment_id}")).await;
    if raw {
        build_response(
            StatusCode::OK,
            render_deploy_log_text(host, deployment_id, &log_data, meta.as_ref()),
            false,
        )
    } else {
        build_response(
            StatusCode::OK,
            render_deploy_log_html(host, deployment_id, &log_data, meta.as_ref()),
            true,
        )
    }
}

/// Build the Axum router backed by `nats`.
pub fn build_router<S: NatsStore>(nats: S) -> Router {
    Router::new().fallback(handle_request::<S>).with_state(nats)
}

/// Bind and spawn the embedded read-only deploy log HTTP server.
///
/// # Errors
/// Returns an error string if `listen` is invalid or binding the TCP socket fails.
pub async fn start_log_server<S: NatsStore>(
    listen: &str,
    nats: S,
    mut shutdown: watch::Receiver<bool>,
) -> Result<LogServerHandle, String> {
    let (host, port) = parse_listen_addr(listen).map_err(|err| err.to_string())?;
    let listener = TcpListener::bind((host.as_str(), port))
        .await
        .map_err(|err| format!("bind {listen}: {err}"))?;
    let addr = listener
        .local_addr()
        .map_err(|err| format!("read local address for {listen}: {err}"))?;
    let app = build_router(nats);
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.wait_for(|&stopped| stopped).await;
            })
            .await;
    });
    Ok(LogServerHandle { addr, task })
}
