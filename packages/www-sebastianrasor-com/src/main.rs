mod contact;

use std::net::{Ipv4Addr, SocketAddr};

use askama::Template;
use axum::{
    Router,
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode, Uri,
        header::{
            CACHE_CONTROL, CONTENT_SECURITY_POLICY, ETAG, IF_NONE_MATCH, REFERRER_POLICY,
            STRICT_TRANSPORT_SECURITY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
        },
    },
    middleware,
    response::{Html, IntoResponse, NoContent, Response},
    routing::get,
};
use bytes::Bytes;
use memory_serve::CacheControl;
use serviceconf::ServiceConf;
use tokio::signal::unix::{SignalKind, signal};
use tower_http::trace::TraceLayer;
use tracing::{info, level_filters::LevelFilter};
use tracing_subscriber::EnvFilter;

const fn hdr(name: HeaderName, value: &'static str) -> (HeaderName, HeaderValue) {
    (name, HeaderValue::from_static(value))
}

const SECURITY_HEADERS: [(HeaderName, HeaderValue); 9] = [
    hdr(
        CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self' blob:; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; font-src 'self'; media-src 'self'; connect-src 'self'; frame-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
    ),
    hdr(STRICT_TRANSPORT_SECURITY, "max-age=31536000"),
    hdr(X_CONTENT_TYPE_OPTIONS, "nosniff"),
    hdr(X_FRAME_OPTIONS, "DENY"),
    hdr(REFERRER_POLICY, "no-referrer"),
    hdr(
        HeaderName::from_static("cross-origin-opener-policy"),
        "same-origin",
    ),
    hdr(
        HeaderName::from_static("cross-origin-embedder-policy"),
        "require-corp",
    ),
    hdr(
        HeaderName::from_static("cross-origin-resource-policy"),
        "same-origin",
    ),
    hdr(
        HeaderName::from_static("permissions-policy"),
        "camera=(), geolocation=(), microphone=(), payment=(), usb=()",
    ),
];

const ASSET_EXTENSIONS: &[&str] = &[
    "pdf", "js", "mjs", "css", "wasm", "zst", "woff2", "ogg", "xml", "txt", "ico", "png", "svg",
    "map",
];

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate<'a> {
    app_js: &'a str,
    bell: &'a str,
    font: &'a str,
    wasm: &'a str,
    state: Option<&'a str>,
}

#[derive(ServiceConf)]
#[conf(prefix = "WWW_")]
struct Config {
    #[conf(default = SocketAddr::from((Ipv4Addr::LOCALHOST, 2002)))]
    bind_addr: SocketAddr,
}

fn compute_etag(bytes: &[u8]) -> HeaderValue {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    HeaderValue::from_str(&format!("\"{hash:016x}\"")).expect("hex ETag is valid HeaderValue")
}

fn if_none_match_matches(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let Ok(etag_str) = etag.to_str() else {
        return false;
    };
    headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag_str)
}

fn is_asset_path(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|segment| segment.rsplit_once('.'))
        .is_some_and(|(_, ext)| ASSET_EXTENSIONS.iter().any(|a| ext.eq_ignore_ascii_case(a)))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    let config = Config::from_env()?;
    let contact_config = contact::Config::from_env()?;

    let app = build_app(contact_config)?.layer(TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(config.bind_addr).await?;
    info!("listening on {}", listener.local_addr()?);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    Ok(())
}

fn build_app(contact_config: contact::Config) -> Result<Router, Box<dyn std::error::Error>> {
    let assets = memory_serve::load!()
        .index_file(None)
        .enable_gzip(false)
        .enable_hashed_routes(true)
        .cache_control(CacheControl::Short);
    let manifest = assets.manifest();

    let asset_url = |route: &'static str| manifest.get(route).unwrap_or(route);
    let index_html = Bytes::from(
        IndexTemplate {
            app_js: asset_url("/app.js"),
            bell: asset_url("/bell.ogg"),
            font: asset_url("/AtkinsonHyperlegibleMono.woff2"),
            wasm: asset_url("/v86.wasm"),
            state: manifest.get("/state.zst"),
        }
        .render()?,
    );
    let index_etag = compute_etag(&index_html);

    let serve_spa = get(move |uri: Uri, headers: HeaderMap| async move {
        if is_asset_path(uri.path()) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let cache_headers = [
            (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            (ETAG, index_etag.clone()),
        ];
        if if_none_match_matches(&headers, &index_etag) {
            return (StatusCode::NOT_MODIFIED, cache_headers).into_response();
        }
        (cache_headers, Html(index_html)).into_response()
    });

    Ok(Router::new()
        .route("/favicon.ico", get(async || NoContent))
        .nest(
            "/api",
            contact::app(contact_config)?.fallback(async || StatusCode::NOT_FOUND),
        )
        .merge(assets.into_router())
        .fallback(serve_spa)
        .layer(middleware::map_response(async |res: Response| {
            (SECURITY_HEADERS, res)
        })))
}

async fn shutdown_signal() {
    let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler is installable");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
    info!("received shutdown signal, draining in-flight requests");
}

#[cfg(test)]
mod tests {
    use axum_test::TestServer;

    use super::*;

    #[tokio::test]
    async fn serves_spa_routes_and_cache_busted_assets() {
        let server = TestServer::new(build_app(contact::Config::default()).unwrap());

        server
            .get("/favicon.ico")
            .await
            .assert_status(StatusCode::NO_CONTENT);

        for route in [
            "/",
            "/contact",
            "/targets",
            "/linux-intro",
            "/contact/message.eml",
        ] {
            let resp = server.get(route).await;
            resp.assert_status_ok();
            assert!(resp.headers().contains_key(CONTENT_SECURITY_POLICY));
            resp.assert_header(STRICT_TRANSPORT_SECURITY, "max-age=31536000");
            resp.assert_header("cross-origin-opener-policy", "same-origin");
            resp.assert_header("cross-origin-embedder-policy", "require-corp");
            resp.assert_text_contains("<title>Sebastian Rasor</title>");
            resp.assert_text_contains(r#"<div id="terminal""#);
        }

        let root_resp = server.get("/").await;
        let etag = root_resp.header(ETAG);
        server
            .get("/")
            .add_header(IF_NONE_MATCH, etag)
            .await
            .assert_status(StatusCode::NOT_MODIFIED);

        for missing in ["/api/nonexistent", "/targets/missing.pdf", "/missing.js"] {
            server
                .get(missing)
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }

        let index_body = root_resp.text();
        let (_, rest) = index_body
            .split_once(r#"<script type="module" src=""#)
            .unwrap();
        let (hashed_app_js, _) = rest.split_once('"').unwrap();

        assert!(
            hashed_app_js
                .strip_prefix("/app.")
                .and_then(|s| s.strip_suffix(".js"))
                .is_some_and(|h| h.len() == 16 && h.chars().all(|c| c.is_ascii_hexdigit()))
        );
        server.get(hashed_app_js).await.assert_status_ok();

        let sitemap = server.get("/sitemap.xml").await;
        sitemap.assert_status_ok();
        sitemap.assert_text_contains("<loc>https://www.sebastianrasor.com/</loc>");
        sitemap.assert_text_contains("<loc>https://www.sebastianrasor.com/contact</loc>");
        sitemap.assert_text_contains("<loc>https://www.sebastianrasor.com/targets</loc>");

        let robots = server.get("/robots.txt").await;
        robots.assert_status_ok();
        robots.assert_text_contains("Sitemap: https://www.sebastianrasor.com/sitemap.xml");

        #[cfg(not(debug_assertions))]
        {
            let br_resp = server
                .get(hashed_app_js)
                .add_header(axum::http::header::ACCEPT_ENCODING, "br")
                .await;
            br_resp.assert_status_ok();
            br_resp.assert_header(axum::http::header::CONTENT_ENCODING, "br");
            br_resp.assert_header(CACHE_CONTROL, "max-age=31536000, immutable");

            let pdf_resp = server.get("/targets/4x6-6x-usbr.pdf").await;
            pdf_resp.assert_status_ok();
            pdf_resp.assert_header(axum::http::header::CONTENT_TYPE, "application/pdf");
        }
    }
}
