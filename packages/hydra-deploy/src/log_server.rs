//! Embedded read-only HTTP server serving private deploy switch logs over Tailscale.

use std::net::SocketAddr;

use askama::Template;
use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use futures_util::future::join_all;
use serde::Deserialize;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing::{error, warn};

use crate::format::{
    format_duration, is_safe_host, non_empty, safe_http_url, short_store_hash, strip_ansi,
};
use crate::models::{Bucket, DeployLog, DeployMeta, parse_digits};
use crate::nats::{NatsError, NatsStore, get_json};

const CSP_VALUE: &str = "default-src 'none'; style-src 'unsafe-inline'";

/// Errors returned when binding the embedded deploy log HTTP server.
#[derive(Debug, Error)]
pub enum LogServerError {
    #[error("failed to bind deploy log server on {listen}: {source}")]
    Bind {
        listen: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read local address for {listen}: {source}")]
    LocalAddr {
        listen: String,
        #[source]
        source: std::io::Error,
    },
}

/// Errors returned when rendering the deploy log index page.
#[derive(Debug, Error)]
pub enum RenderError {
    #[error(transparent)]
    Nats(#[from] NatsError),
    #[error("failed to render HTML template: {0}")]
    Template(#[from] askama::Error),
}

/// Handle to a running embedded deploy log HTTP server.
#[derive(Debug)]
pub struct LogServerHandle {
    pub addr: SocketAddr,
    pub task: JoinHandle<()>,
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

fn build_log_template<'a>(
    host: &'a str,
    deployment_id: u64,
    log_data: &'a DeployLog,
    meta: Option<&'a DeployMeta>,
) -> DeployLogTemplate<'a> {
    DeployLogTemplate {
        host,
        deployment_id,
        phase: log_data
            .phase
            .as_ref()
            .map_or("unknown", |phase| phase.as_str()),
        duration: log_data
            .duration_seconds()
            .map_or_else(String::new, format_duration),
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
///
/// # Errors
/// Returns [`askama::Error`] if template rendering fails.
pub fn render_deploy_log_html(
    host: &str,
    deployment_id: u64,
    log_data: &DeployLog,
    meta: Option<&DeployMeta>,
) -> Result<String, askama::Error> {
    let mut html = build_log_template(host, deployment_id, log_data, meta).render()?;
    html.push('\n');
    Ok(html)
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
///
/// # Errors
/// Returns [`RenderError::Nats`] if listing host metadata keys fails, or
/// [`RenderError::Template`] if template rendering fails.
pub async fn render_index_html<S: NatsStore>(nats: &S) -> Result<String, RenderError> {
    let keys = nats.list_host_meta_keys().await?;
    let mut entries: Vec<(String, DeployMeta)> = join_all(keys.iter().map(|key| async move {
        let meta = get_json::<S, DeployMeta>(nats, Bucket::DeployMeta, key).await?;
        let host = meta.host.as_deref().filter(|h| is_safe_host(h))?;
        Some((host.to_owned(), meta))
    }))
    .await
    .into_iter()
    .flatten()
    .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let rows = join_all(entries.into_iter().map(|(host, meta)| async move {
        let short_hash = meta
            .store_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(String::new, short_store_hash);
        let (has_log, state) = match meta.deployment_id {
            Some(dep_id) => {
                let log_key = format!("{host}_{dep_id}");
                let log_data: Option<DeployLog> =
                    get_json(nats, Bucket::DeployLogs, &log_key).await;
                let state = log_data
                    .as_ref()
                    .and_then(|d| d.phase.as_ref())
                    .map_or_else(
                        || {
                            if meta.timed_out {
                                "timed_out"
                            } else {
                                non_empty(meta.last_check_key.as_deref()).unwrap_or("queued")
                            }
                        },
                        |phase| phase.as_str(),
                    )
                    .to_owned();
                (log_data.is_some(), state)
            }
            None => (false, "unknown".to_owned()),
        };
        IndexRow {
            host,
            deployment_id: meta.deployment_id,
            has_log,
            short_hash,
            state,
        }
    }))
    .await;

    let mut html = IndexTemplate { rows }.render()?;
    html.push('\n');
    Ok(html)
}

fn html_response(html: String) -> Response {
    ([(header::CONTENT_SECURITY_POLICY, CSP_VALUE)], Html(html)).into_response()
}

async fn healthz() -> &'static str {
    "ok\n"
}

async fn not_found() -> (StatusCode, &'static str) {
    (StatusCode::NOT_FOUND, "Not found.\n")
}

async fn index<S: NatsStore>(State(nats): State<S>) -> Response {
    match render_index_html(&nats).await {
        Ok(html) => html_response(html),
        Err(RenderError::Nats(err)) => {
            warn!(error = %err, "failed to list deployments for index page");
            (StatusCode::SERVICE_UNAVAILABLE, "Storage unavailable.\n").into_response()
        }
        Err(RenderError::Template(err)) => {
            error!(error = %err, "failed to render index HTML template");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Template rendering error.\n",
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
struct RawQuery {
    raw: Option<String>,
}

async fn deploy_log<S: NatsStore>(
    State(nats): State<S>,
    uri: Uri,
    Path((host, raw_dep)): Path<(String, String)>,
    query: Result<Query<RawQuery>, QueryRejection>,
) -> Response {
    if uri.authority().is_some() {
        return not_found().await.into_response();
    }
    let (dep_str, has_txt_ext) = raw_dep
        .strip_suffix(".txt")
        .map_or((raw_dep.as_str(), false), |stem| (stem, true));
    let raw = has_txt_ext || matches!(query, Ok(Query(q)) if q.raw.as_deref() == Some("1"));
    if !is_safe_host(&host) {
        return not_found().await.into_response();
    }
    let Some(deployment_id) = parse_digits(dep_str) else {
        return not_found().await.into_response();
    };

    let Some(log_data) = get_json::<S, DeployLog>(
        &nats,
        Bucket::DeployLogs,
        &format!("{host}_{deployment_id}"),
    )
    .await
    else {
        return (StatusCode::NOT_FOUND, "Deploy log not found.\n").into_response();
    };
    let meta: Option<DeployMeta> =
        get_json(&nats, Bucket::DeployMeta, &format!("dep_{deployment_id}")).await;
    if raw {
        (
            StatusCode::OK,
            render_deploy_log_text(&host, deployment_id, &log_data, meta.as_ref()),
        )
            .into_response()
    } else {
        match render_deploy_log_html(&host, deployment_id, &log_data, meta.as_ref()) {
            Ok(html) => html_response(html),
            Err(err) => {
                error!(host, deployment_id, error = %err, "failed to render deploy log template");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Template rendering error.\n",
                )
                    .into_response()
            }
        }
    }
}

/// Build the Axum router backed by `nats`.
pub fn build_router<S: NatsStore + Clone + 'static>(nats: S) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/", get(index::<S>))
        .route("/{host}/{dep}", get(deploy_log::<S>))
        .fallback(not_found)
        .with_state(nats)
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
}

/// Bind and spawn the embedded read-only deploy log HTTP server.
///
/// # Errors
/// Returns [`LogServerError`] if binding the TCP socket or reading its local address fails.
pub async fn start_log_server<S: NatsStore + Clone + 'static>(
    listen: &str,
    nats: S,
    shutdown: CancellationToken,
) -> Result<LogServerHandle, LogServerError> {
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|source| LogServerError::Bind {
            listen: listen.to_owned(),
            source,
        })?;
    let addr = listener
        .local_addr()
        .map_err(|source| LogServerError::LocalAddr {
            listen: listen.to_owned(),
            source,
        })?;
    let app = build_router(nats);
    let task = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
        {
            error!(error = %err, "deploy log HTTP server exited with error");
        }
    });
    Ok(LogServerHandle { addr, task })
}
