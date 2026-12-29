//! Embedded read-only HTTP server serving private deploy logs and fleet history over Tailscale.

use std::net::SocketAddr;
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use deploy_protocol::{DeployPhase, HostStatusRow, RecoverySummary, is_safe_host};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::format::{
    format_duration, format_recovery_window, format_trigger_units, parse_digits, safe_http_url,
    short_store_hash, strip_ansi,
};
use crate::github::GitHubApi;
use crate::orchestrator::Orchestrator;
use crate::store::DeploymentRecord;

const CSP_VALUE: &str = "default-src 'none'; style-src 'unsafe-inline'";
const MAX_CONCURRENT_RENDERS: usize = 8;

/// Handle to a running embedded deploy log HTTP server.
#[derive(Debug)]
pub struct LogServerHandle {
    pub addr: SocketAddr,
    pub task: JoinHandle<()>,
}

fn clean_section(raw: &str, empty_fallback: &str) -> String {
    let cleaned = strip_ansi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        empty_fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Template)]
#[template(path = "deploy_log.html")]
struct DeployLogTemplate<'a> {
    host: &'a str,
    deployment_id: u64,
    phase: &'a str,
    in_progress: bool,
    state_restored: bool,
    quarantined: bool,
    stale_alert: &'static str,
    peer_hold_reason: &'a str,
    failed_stage: String,
    recovery_window: String,
    trigger_units: String,
    rewound_scope: String,
    external_drift_note: String,
    forensic_snapshot: String,
    recovery_detail: String,
    duration: String,
    rev: &'a str,
    store_path: &'a str,
    prev_path: &'a str,
    env_url: Option<String>,
    runlog_url: Option<String>,
    diff_text: String,
    log_text: String,
}

fn build_log_template<'a>(dep: &'a DeploymentRecord, raw_log: &str) -> DeployLogTemplate<'a> {
    let summary = dep.parsed_recovery_summary();
    let state_restored = dep.phase == DeployPhase::RolledBackStateRestored
        || summary.as_ref().is_some_and(|r| r.state_restored);
    let failed_stage = summary
        .as_ref()
        .and_then(|r| r.failed_stage)
        .map_or_else(String::new, |s| format!("{s} ({})", s.label()));
    let recovery_window = summary.as_ref().map_or_else(String::new, |r| {
        let window = format_recovery_window(r);
        if window.is_empty() {
            window
        } else {
            format!("{window} UTC")
        }
    });
    let trigger_units = summary
        .as_ref()
        .map_or_else(String::new, |r| format_trigger_units(r, false));
    let rewound_scope = summary
        .as_ref()
        .and_then(|r| r.rewound_scope.clone())
        .unwrap_or_default();
    let external_drift_note = summary
        .as_ref()
        .and_then(|r| r.external_drift_note.clone())
        .unwrap_or_default();
    let forensic_snapshot = summary
        .as_ref()
        .and_then(|r| r.forensic_snapshot.clone())
        .unwrap_or_default();
    let recovery_detail = summary
        .as_ref()
        .and_then(|r| r.detail.clone())
        .unwrap_or_default();

    DeployLogTemplate {
        host: &dep.host,
        deployment_id: dep.id,
        phase: dep.phase.as_str(),
        in_progress: dep.phase.is_in_progress(),
        state_restored,
        quarantined: dep.quarantined,
        stale_alert: if dep.stale_notified { "STALE" } else { "" },
        peer_hold_reason: dep.peer_hold_reason.as_deref().unwrap_or(""),
        failed_stage,
        recovery_window,
        trigger_units,
        rewound_scope,
        external_drift_note,
        forensic_snapshot,
        recovery_detail,
        duration: format_duration(dep.duration_seconds()),
        rev: dep.rev.as_deref().unwrap_or(""),
        store_path: &dep.store_path,
        prev_path: dep.previous_path.as_deref().unwrap_or(""),
        env_url: safe_http_url(dep.environment_url.as_deref()),
        runlog_url: safe_http_url(dep.log_url.as_deref()),
        diff_text: clean_section(dep.diff.as_deref().unwrap_or(""), "(no package changes)"),
        log_text: clean_section(raw_log, "(no log output captured)"),
    }
}

/// Render a deploy log entry as plain text.
#[must_use]
pub fn render_deploy_log_text(dep: &DeploymentRecord, raw_log: &str) -> String {
    let tmpl = build_log_template(dep, raw_log);
    let mut header = vec![
        format!("Host: {}", tmpl.host),
        format!("Deployment: {}", tmpl.deployment_id),
        format!("Phase: {}", tmpl.phase),
    ];
    if tmpl.state_restored {
        header.push("Banner: [STATE RESTORED]".to_owned());
    }
    if !tmpl.stale_alert.is_empty() {
        header.push("Alert: STALE restoring_state".to_owned());
    }
    if tmpl.quarantined {
        header.push("Quarantined: yes".to_owned());
    }
    for (label, value) in [
        ("Peer hold reason", tmpl.peer_hold_reason),
        ("Failed stage", tmpl.failed_stage.as_str()),
        ("Recovery window", tmpl.recovery_window.as_str()),
        ("Trigger units", tmpl.trigger_units.as_str()),
        ("Rewound scope", tmpl.rewound_scope.as_str()),
        ("External drift note", tmpl.external_drift_note.as_str()),
        ("Forensic snapshot", tmpl.forensic_snapshot.as_str()),
        ("Recovery detail", tmpl.recovery_detail.as_str()),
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
/// Returns an error if template rendering fails.
pub fn render_deploy_log_html(dep: &DeploymentRecord, raw_log: &str) -> anyhow::Result<String> {
    let mut html = build_log_template(dep, raw_log).render()?;
    html.push('\n');
    Ok(html)
}

struct HostRow {
    host: String,
    online_label: &'static str,
    path_kind: &'static str,
    current_hash: String,
    latest_deployment_id: Option<u64>,
    state: String,
    peer_hold_reason: String,
    forensic_snapshot: String,
}

struct RecentRow {
    id: u64,
    host: String,
    short_hash: String,
    phase: String,
    state_restored: bool,
    quarantined: bool,
    duration: String,
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate {
    hosts: Vec<HostRow>,
    recent: Vec<RecentRow>,
}

/// Render the HTML fleet dashboard with live host state and recent deployment history.
///
/// # Errors
/// Returns an error if querying SQLite or rendering the template fails.
pub async fn try_render_index_html<G: GitHubApi>(orch: &Orchestrator<G>) -> anyhow::Result<String> {
    let snapshot = orch.status_snapshot().await?;
    let hosts = snapshot
        .into_iter()
        .map(|h| HostRow {
            host: h.host,
            online_label: if h.online { "online" } else { "offline" },
            path_kind: h.path_kind.as_str(),
            current_hash: h
                .current_system
                .as_deref()
                .map_or_else(|| "—".to_owned(), short_store_hash),
            latest_deployment_id: h.latest_deployment_id,
            state: h
                .phase
                .map_or_else(|| "—".to_owned(), |p| p.as_str().to_owned()),
            peer_hold_reason: h.peer_hold_reason.unwrap_or_default(),
            forensic_snapshot: h.forensic_snapshot.unwrap_or_default(),
        })
        .collect();
    let recent = orch
        .store
        .run(|s| s.recent_deployments(30))
        .await?
        .into_iter()
        .map(|d| {
            let state_restored = d.phase == DeployPhase::RolledBackStateRestored
                || d.parsed_recovery_summary()
                    .is_some_and(|r| r.state_restored);
            RecentRow {
                duration: format_duration(d.duration_seconds()),
                short_hash: short_store_hash(&d.store_path),
                id: d.id,
                host: d.host,
                phase: d.phase.as_str().to_owned(),
                state_restored,
                quarantined: d.quarantined,
            }
        })
        .collect();
    let mut html = IndexTemplate { hosts, recent }.render()?;
    html.push('\n');
    Ok(html)
}

#[derive(Serialize)]
struct RecentDeploymentSummary {
    id: u64,
    host: String,
    rev: Option<String>,
    store_path: String,
    phase: DeployPhase,
    build_id: Option<u64>,
    queued_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    updated_at: i64,
    duration_seconds: Option<i64>,
    recovery: Option<RecoverySummary>,
    quarantined: bool,
    stale_notified: bool,
    peer_hold_reason: Option<String>,
}

#[derive(Serialize)]
struct StatusPayload {
    hosts: Vec<HostStatusRow>,
    recent: Vec<RecentDeploymentSummary>,
}

async fn try_render_status_json<G: GitHubApi>(orch: &Orchestrator<G>) -> anyhow::Result<String> {
    let hosts = orch.status_snapshot().await?;
    let recent = orch
        .store
        .run(|s| s.recent_deployments(30))
        .await?
        .into_iter()
        .map(|d| RecentDeploymentSummary {
            duration_seconds: d.duration_seconds(),
            recovery: d.parsed_recovery_summary(),
            id: d.id,
            host: d.host,
            rev: d.rev,
            store_path: d.store_path,
            phase: d.phase,
            build_id: d.build_id,
            queued_at: d.queued_at,
            started_at: d.started_at,
            finished_at: d.finished_at,
            updated_at: d.updated_at,
            quarantined: d.quarantined,
            stale_notified: d.stale_notified,
            peer_hold_reason: d.peer_hold_reason,
        })
        .collect();
    let mut json = serde_json::to_string_pretty(&StatusPayload { hosts, recent })?;
    json.push('\n');
    Ok(json)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentKind {
    Text,
    Html,
    Json,
}

fn build_response(status: StatusCode, body: String, kind: ContentKind, is_head: bool) -> Response {
    let content_len = body.len();
    let mut resp = if is_head {
        (status, Body::empty()).into_response()
    } else {
        (status, body).into_response()
    };
    let headers = resp.headers_mut();
    if let Ok(len_val) = HeaderValue::from_str(&content_len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, len_val);
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(match kind {
            ContentKind::Text => "text/plain; charset=utf-8",
            ContentKind::Html => "text/html; charset=utf-8",
            ContentKind::Json => "application/json; charset=utf-8",
        }),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if kind == ContentKind::Html {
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

fn parse_raw_flag(
    has_txt_ext: bool,
    query: Result<Query<RawQuery>, QueryRejection>,
) -> Result<bool, (StatusCode, &'static str)> {
    let raw_param = query
        .map(|Query(q)| q.raw)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid query parameters.\n"))?;
    match (has_txt_ext, raw_param.as_deref()) {
        (true, None) | (_, Some("1")) => Ok(true),
        (false, None) => Ok(false),
        (_, Some(_)) => Err((StatusCode::BAD_REQUEST, "Invalid raw parameter.\n")),
    }
}

fn render_log_response(
    dep: &DeploymentRecord,
    log_text: &str,
    raw: bool,
    is_head: bool,
) -> Response {
    if raw {
        return build_response(
            StatusCode::OK,
            render_deploy_log_text(dep, log_text),
            ContentKind::Text,
            is_head,
        );
    }
    match build_log_template(dep, log_text).render() {
        Ok(mut html) => {
            html.push('\n');
            build_response(StatusCode::OK, html, ContentKind::Html, is_head)
        }
        Err(err) => {
            tracing::error!(deployment_id = dep.id, error = %err, "failed to render deploy log HTML");
            build_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error.\n".to_owned(),
                ContentKind::Text,
                is_head,
            )
        }
    }
}

struct LogServerState<G: GitHubApi> {
    orch: Orchestrator<G>,
    render_permits: Arc<Semaphore>,
}

impl<G: GitHubApi> Clone for LogServerState<G> {
    fn clone(&self) -> Self {
        Self {
            orch: self.orch.clone(),
            render_permits: Arc::clone(&self.render_permits),
        }
    }
}

async fn serve_deployment_record<G: GitHubApi>(
    orch: &Orchestrator<G>,
    render_permits: &Arc<Semaphore>,
    dep: &DeploymentRecord,
    raw: bool,
    is_head: bool,
) -> Response {
    let Ok(_permit) = Arc::clone(render_permits).try_acquire_owned() else {
        let mut resp = build_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Busy rendering deploy logs.\n".to_owned(),
            ContentKind::Text,
            is_head,
        );
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return resp;
    };
    let dep_id = dep.id;
    let log_text = match orch.store.run(move |s| s.get_log_text(dep_id)).await {
        Ok(text) => text,
        Err(err) => {
            tracing::error!(deployment_id = dep.id, error = %format!("{err:#}"), "failed to load deployment logs");
            return build_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error.\n".to_owned(),
                ContentKind::Text,
                is_head,
            );
        }
    };
    render_log_response(dep, &log_text, raw, is_head)
}

async fn serve_deploy_log<G: GitHubApi>(
    orch: &Orchestrator<G>,
    render_permits: &Arc<Semaphore>,
    host: &str,
    deployment_id: u64,
    raw: bool,
    is_head: bool,
) -> Response {
    let dep = match orch
        .store
        .run(move |s| s.get_deployment(deployment_id))
        .await
    {
        Ok(Some(dep)) => dep,
        Ok(None) => {
            return build_response(
                StatusCode::NOT_FOUND,
                "Deploy log not found.\n".to_owned(),
                ContentKind::Text,
                is_head,
            );
        }
        Err(err) => {
            tracing::error!(deployment_id, error = %format!("{err:#}"), "failed to load deployment");
            return build_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error.\n".to_owned(),
                ContentKind::Text,
                is_head,
            );
        }
    };
    if dep.host != host {
        return build_response(
            StatusCode::NOT_FOUND,
            "Deploy log not found.\n".to_owned(),
            ContentKind::Text,
            is_head,
        );
    }
    serve_deployment_record(orch, render_permits, &dep, raw, is_head).await
}

async fn serve_latest_deploy_log<G: GitHubApi>(
    orch: &Orchestrator<G>,
    render_permits: &Arc<Semaphore>,
    host: &str,
    raw: bool,
    is_head: bool,
) -> Response {
    let host_owned = host.to_owned();
    let dep = match orch
        .store
        .run(move |s| s.latest_deployment_for_host(&host_owned))
        .await
    {
        Ok(Some(dep)) => dep,
        Ok(None) => {
            return build_response(
                StatusCode::NOT_FOUND,
                "Deploy log not found.\n".to_owned(),
                ContentKind::Text,
                is_head,
            );
        }
        Err(err) => {
            tracing::error!(host, error = %format!("{err:#}"), "failed to load latest deployment");
            return build_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error.\n".to_owned(),
                ContentKind::Text,
                is_head,
            );
        }
    };
    serve_deployment_record(orch, render_permits, &dep, raw, is_head).await
}

fn not_found_response(is_head: bool) -> Response {
    build_response(
        StatusCode::NOT_FOUND,
        "Not found.\n".to_owned(),
        ContentKind::Text,
        is_head,
    )
}

fn internal_error_response(is_head: bool) -> Response {
    build_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error.\n".to_owned(),
        ContentKind::Text,
        is_head,
    )
}

async fn handle_request<G: GitHubApi>(
    State(state): State<LogServerState<G>>,
    method: Method,
    uri: Uri,
    query: Result<Query<RawQuery>, QueryRejection>,
) -> Response {
    let orch = &state.orch;
    let is_head = method == Method::HEAD;
    if method != Method::GET && !is_head {
        let mut resp = build_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method not allowed.\n".to_owned(),
            ContentKind::Text,
            false,
        );
        resp.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return resp;
    }
    let path = uri.path();
    if path.starts_with("//") || uri.authority().is_some() {
        return not_found_response(is_head);
    }
    if path == "/healthz" {
        return build_response(
            StatusCode::OK,
            "ok\n".to_owned(),
            ContentKind::Text,
            is_head,
        );
    }
    if path == "/status.json" {
        return match try_render_status_json(orch).await {
            Ok(json) => build_response(StatusCode::OK, json, ContentKind::Json, is_head),
            Err(err) => {
                tracing::error!(error = %format!("{err:#}"), "failed to render deploy status JSON");
                internal_error_response(is_head)
            }
        };
    }
    if path == "/" {
        return match try_render_index_html(orch).await {
            Ok(html) => build_response(StatusCode::OK, html, ContentKind::Html, is_head),
            Err(err) => {
                tracing::error!(error = %format!("{err:#}"), "failed to render deploy index");
                internal_error_response(is_head)
            }
        };
    }

    let mut segs = path.trim_start_matches('/').split('/');
    let (Some(host), Some(raw_dep), None) = (segs.next(), segs.next(), segs.next()) else {
        return not_found_response(is_head);
    };
    let (dep_str, has_txt_ext) = raw_dep
        .strip_suffix(".txt")
        .map_or((raw_dep, false), |stem| (stem, true));
    let raw = match parse_raw_flag(has_txt_ext, query) {
        Ok(flag) => flag,
        Err((status, msg)) => {
            return build_response(status, msg.to_owned(), ContentKind::Text, is_head);
        }
    };
    if !is_safe_host(host) || dep_str.is_empty() {
        return not_found_response(is_head);
    }
    if dep_str == "latest" {
        return serve_latest_deploy_log(orch, &state.render_permits, host, raw, is_head).await;
    }
    let Some(deployment_id) = parse_digits(dep_str) else {
        return not_found_response(is_head);
    };
    serve_deploy_log(
        orch,
        &state.render_permits,
        host,
        deployment_id,
        raw,
        is_head,
    )
    .await
}

/// Build the Axum router backed by `orch`.
pub fn build_router<G: GitHubApi>(orch: Orchestrator<G>) -> Router {
    let state = LogServerState {
        orch,
        render_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_RENDERS)),
    };
    Router::new()
        .fallback(handle_request::<G>)
        .with_state(state)
}

/// Bind and spawn the embedded read-only deploy log HTTP server.
///
/// # Errors
/// Returns an error if binding `listen` fails.
pub async fn start_log_server<G: GitHubApi>(
    listen: &str,
    orch: Orchestrator<G>,
    shutdown: CancellationToken,
) -> anyhow::Result<LogServerHandle> {
    let listener = TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let app = build_router(orch);
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await;
    });
    Ok(LogServerHandle { addr, task })
}
