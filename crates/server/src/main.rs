//! swarmshare coordinator: landing page, downloads, device registry and relay access.
//!
//! Configuration (environment):
//! - `BIND`            listen address, default `0.0.0.0:8080`
//! - `DOWNLOADS_DIR`   release binaries, default `./downloads`
//! - `DATA_DIR`        database location, default `./data`
//! - `WEB_DIR`         website folder (`index.html`, `favicon.svg`); a plain built-in page if unset
//! - `RELAY_ACCESS`    `registered` (default: only registered devices) or `open`
//! - `RELAY_URL`       relay URL advertised to clients, e.g. `https://swarmshare.onebusiness.ai`
//! - `REGISTRATION_TOKEN`  if set, devices must present it to register
//! - `REGISTER_PER_HOUR`   registrations per client IP per hour (default 20). Raise it when
//!   a TCP-level proxy hides client IPs, since every request then shares one address.
//! - `CONTACT_ADDS_PER_HOUR` contact requests per device per hour (default 60)

mod api;
mod db;
mod downloads;

use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer, trace::TraceLayer};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Plain page served at `/` when no site is configured (`WEB_DIR`).
const DEFAULT_INDEX_HTML: &str = include_str!("../web/default-index.html");
/// App icons the installers fetch for launchers (macOS app bundle, Linux menu entry).
const ICON_ICNS: &[u8] = include_bytes!("../web/icons/swarmshare.icns");
const ICON_PNG: &[u8] = include_bytes!("../web/icons/swarmshare-256.png");
const INSTALL_SH: &str = include_str!("../web/install.sh");
const INSTALL_PS1: &str = include_str!("../web/install.ps1");

#[derive(Clone)]
pub struct AppState {
    /// Folder with the public website (`index.html`, `favicon.svg`), if any.
    site: Option<Arc<PathBuf>>,
    catalog: Arc<downloads::Catalog>,
    db: db::Db,
    config: Arc<api::Config>,
    limits: api::SharedLimits,
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn env_number(name: &str, default: u32) -> Result<u32> {
    env_opt(name)
        .map(|v| {
            v.trim()
                .parse()
                .with_context(|| format!("{name} must be a number"))
        })
        .transpose()
        .map(|v| v.unwrap_or(default))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info")),
        )
        .init();

    let bind: SocketAddr = std::env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8080".into())
        .parse()
        .context("BIND is not a socket address")?;
    let downloads_dir =
        PathBuf::from(std::env::var("DOWNLOADS_DIR").unwrap_or_else(|_| "downloads".into()));

    let data_dir = PathBuf::from(env_opt("DATA_DIR").unwrap_or_else(|| "data".into()));
    let relay_access_open = match env_opt("RELAY_ACCESS").as_deref() {
        None | Some("registered") => false,
        Some("open") => true,
        Some(other) => anyhow::bail!("RELAY_ACCESS must be 'registered' or 'open', got {other:?}"),
    };
    let config = api::Config {
        registration_token: env_opt("REGISTRATION_TOKEN"),
        relay_access_open,
        relay_url: env_opt("RELAY_URL"),
    };
    let db = db::Db::open(&data_dir.join("swarmshare.db"))?;
    info!(
        data_dir = %data_dir.display(),
        relay_access = if relay_access_open { "open" } else { "registered" },
        registration = if config.registration_token.is_some() { "token" } else { "open" },
        "starting coordinator"
    );

    let prune_db = db.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(600));
        loop {
            tick.tick().await;
            match prune_db.call(db::prune_announces).await {
                Ok(n) if n > 0 => info!("pruned {n} stale announcements"),
                Ok(_) => {}
                Err(e) => warn!("pruning announcements failed: {e:#}"),
            }
            match prune_db.call(db::prune_offers).await {
                Ok(n) if n > 0 => info!("pruned {n} expired offers"),
                Ok(_) => {}
                Err(e) => warn!("pruning offers failed: {e:#}"),
            }
        }
    });

    let site = env_opt("WEB_DIR").map(|d| Arc::new(PathBuf::from(d)));
    match &site {
        Some(dir) if dir.join("index.html").is_file() => {
            info!(web_dir = %dir.display(), "serving the website from WEB_DIR")
        }
        Some(dir) => {
            warn!(web_dir = %dir.display(), "WEB_DIR has no index.html; using the default page")
        }
        None => info!("WEB_DIR not set; using the default page"),
    }
    let state = AppState {
        site,
        catalog: Arc::new(downloads::Catalog::new(downloads_dir)),
        db,
        config: Arc::new(config),
        limits: Arc::new(api::Limits::new(
            env_number("REGISTER_PER_HOUR", 20)?,
            env_number("CONTACT_ADDS_PER_HOUR", 60)?,
        )),
    };
    let app = router(state);

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    info!("coordinator listening on http://{bind}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

fn router(state: AppState) -> Router {
    let downloads = Router::new()
        .fallback_service(ServeDir::new(state.catalog.dir()))
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ));

    Router::new()
        .route("/", get(index))
        .route("/favicon.svg", get(favicon))
        .route(
            "/icons/swarmshare.icns",
            get(|| async { icon("image/icns", ICON_ICNS) }),
        )
        .route(
            "/icons/swarmshare-256.png",
            get(|| async { icon("image/png", ICON_PNG) }),
        )
        .route("/install.sh", get(|| async { install_script(INSTALL_SH) }))
        .route(
            "/install.ps1",
            get(|| async { install_script(INSTALL_PS1) }),
        )
        .route("/health", get(|| async { "ok" }))
        .route("/api/downloads", get(list_downloads))
        .route("/relay-access", post(api::relay_access))
        .nest(swarmshare_proto::api::API_PREFIX, api::routes())
        .nest_service("/downloads", downloads)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Reads a file of the configured website; read per request so the site can be updated
/// without a restart.
async fn site_file(state: &AppState, name: &str) -> Option<Vec<u8>> {
    let dir = state.site.as_ref()?;
    tokio::fs::read(dir.join(name)).await.ok()
}

async fn index(State(state): State<AppState>) -> Response {
    let page = match site_file(&state, "index.html").await {
        Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        None => DEFAULT_INDEX_HTML.to_owned(),
    };
    (
        [
            (header::CACHE_CONTROL, "public, max-age=300"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
            ),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(page),
    )
        .into_response()
}

fn icon(content_type: &'static str, bytes: &'static [u8]) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
}

async fn favicon(State(state): State<AppState>) -> Response {
    match site_file(&state, "favicon.svg").await {
        Some(bytes) => (
            [
                (header::CONTENT_TYPE, "image/svg+xml"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            bytes,
        )
            .into_response(),
        None => icon("image/png", ICON_PNG).into_response(),
    }
}

/// Installers are shown as text in a browser and piped straight into a shell.
fn install_script(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

async fn list_downloads(State(state): State<AppState>) -> Response {
    let catalog = state.catalog.clone();
    match tokio::task::spawn_blocking(move || catalog.list()).await {
        Ok(Ok(listing)) => (
            [(header::CACHE_CONTROL, "public, max-age=60")],
            Json(listing),
        )
            .into_response(),
        Ok(Err(e)) => {
            warn!("listing downloads failed: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(e) => {
            warn!("listing task failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    info!("shutting down");
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{HeaderMap, Method, Request};
    use iroh_base::SecretKey;
    use serde_json::{Value, json};
    use swarmshare_proto::api::{AUTH_HEADER, sign_request};
    use tower::ServiceExt;

    use super::*;

    fn state_with(dir: &std::path::Path, config: api::Config) -> AppState {
        AppState {
            site: None,
            catalog: Arc::new(downloads::Catalog::new(dir.to_owned())),
            db: db::Db::in_memory().unwrap(),
            config: Arc::new(config),
            limits: Arc::default(),
        }
    }

    fn default_config() -> api::Config {
        api::Config {
            registration_token: None,
            relay_access_open: false,
            relay_url: None,
        }
    }

    fn app(dir: &std::path::Path) -> Router {
        router(state_with(dir, default_config()))
    }

    async fn get_path(app: Router, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let res = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, body)
    }

    /// Sends a request signed by `key` and returns status + JSON body (Null if empty).
    async fn call(
        app: &Router,
        key: &SecretKey,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let auth = sign_request(key, method.as_str(), path, db::now(), body.as_bytes());
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(AUTH_HEADER, auth)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn register(app: &Router, key: &SecretKey, name: &str) -> String {
        let (status, body) = call(
            app,
            key,
            Method::POST,
            "/api/v1/register",
            Some(json!({"name": name})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["device_id"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn serves_landing_page_and_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let name = "swarmshare-0.1.0-x86_64-pc-windows-msvc.zip";
        std::fs::write(dir.path().join(name), b"binary").unwrap();

        let (status, _, body) = get_path(app(dir.path()), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8(body).unwrap().contains("SwarmShare"));

        // A configured site replaces the default page and favicon.
        let site = tempfile::tempdir().unwrap();
        std::fs::write(site.path().join("index.html"), "<h1>custom site</h1>").unwrap();
        std::fs::write(site.path().join("favicon.svg"), "<svg/>").unwrap();
        let custom = || {
            let mut state = state_with(dir.path(), default_config());
            state.site = Some(Arc::new(site.path().to_owned()));
            router(state)
        };
        let (_, _, body) = get_path(custom(), "/").await;
        assert_eq!(body, b"<h1>custom site</h1>");
        let (_, headers, body) = get_path(custom(), "/favicon.svg").await;
        assert_eq!(
            (headers[header::CONTENT_TYPE].to_str().unwrap(), &body[..]),
            ("image/svg+xml", &b"<svg/>"[..])
        );

        let (status, _, body) = get_path(app(dir.path()), "/api/downloads").await;
        assert_eq!(status, StatusCode::OK);
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["latest"], "0.1.0");
        assert_eq!(json["files"][0]["os"], "windows");

        let (status, headers, body) =
            get_path(app(dir.path()), &format!("/downloads/{name}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"binary");
        assert_eq!(headers[header::CONTENT_DISPOSITION], "attachment");
    }

    #[tokio::test]
    async fn serves_install_scripts_as_text() {
        let dir = tempfile::tempdir().unwrap();
        for (path, marker) in [
            ("/install.sh", "#!/bin/sh"),
            ("/install.ps1", "Invoke-RestMethod"),
        ] {
            let (status, headers, body) = get_path(app(dir.path()), path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
            assert!(String::from_utf8(body).unwrap().contains(marker), "{path}");
        }
    }

    #[tokio::test]
    async fn downloads_cannot_escape_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (status, _, _) = get_path(app(dir.path()), "/downloads/../Cargo.toml").await;
        assert_ne!(status, StatusCode::OK);
        let (status, _, _) = get_path(app(dir.path()), "/downloads/%2e%2e/Cargo.toml").await;
        assert_ne!(status, StatusCode::OK);
    }

    async fn befriend(app: &Router, a: &SecretKey, a_id: &str, b: &SecretKey, b_id: &str) {
        for (key, other) in [(a, b_id), (b, a_id)] {
            let (s, body) = call(
                app,
                key,
                Method::POST,
                "/api/v1/contacts",
                Some(json!({ "device_id": other })),
            )
            .await;
            assert_eq!(s, StatusCode::OK, "{body}");
        }
    }

    fn ticket_for(key: &SecretKey, share: u8) -> String {
        swarmshare_proto::Ticket {
            provider: iroh_base::EndpointAddr::from(key.public()),
            share: swarmshare_proto::ShareId([share; 32]),
        }
        .to_string()
    }

    #[tokio::test]
    async fn offers_reach_only_mutual_contacts() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let (alice, bob, eve) = (
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        );
        let alice_id = register(&app, &alice, "Alice's laptop").await;
        let bob_id = register(&app, &bob, "Bob's PC").await;
        let eve_id = register(&app, &eve, "Eve").await;
        befriend(&app, &alice, &alice_id, &bob, &bob_id).await;
        // Eve added Alice, but Alice never added Eve back.
        call(
            &app,
            &eve,
            Method::POST,
            "/api/v1/contacts",
            Some(json!({ "device_id": alice_id })),
        )
        .await;

        let offer = |to: Vec<&str>, ticket: String, name: &str| json!({ "to": to, "ticket": ticket, "name": name, "size": 1234 });
        let (s, res) = call(
            &app,
            &alice,
            Method::POST,
            "/api/v1/offers",
            Some(offer(
                vec![&bob_id.to_lowercase(), &eve_id],
                ticket_for(&alice, 1),
                "report.pdf",
            )),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{res}");
        assert_eq!(res["delivered"], json!([bob_id]));
        assert_eq!(res["not_delivered"], json!([eve_id]));

        // Bob sees it, with Alice's name; Eve sees nothing.
        let (_, inbox) = call(&app, &bob, Method::GET, "/api/v1/offers", None).await;
        let offers = inbox["offers"].as_array().unwrap();
        assert_eq!(offers.len(), 1, "{inbox}");
        assert_eq!(offers[0]["from_name"], "Alice's laptop");
        assert_eq!(offers[0]["from_device_id"], json!(alice_id));
        assert_eq!(offers[0]["name"], "report.pdf");
        assert_eq!(offers[0]["ticket"], json!(ticket_for(&alice, 1)));
        let (_, inbox) = call(&app, &eve, Method::GET, "/api/v1/offers", None).await;
        assert_eq!(inbox["offers"], json!([]));

        // Re-offering the same share refreshes instead of duplicating.
        call(
            &app,
            &alice,
            Method::POST,
            "/api/v1/offers",
            Some(offer(vec![&bob_id], ticket_for(&alice, 1), "report.pdf")),
        )
        .await;
        let (_, inbox) = call(&app, &bob, Method::GET, "/api/v1/offers", None).await;
        assert_eq!(inbox["offers"].as_array().unwrap().len(), 1);

        // Bad requests: someone else's ticket, unsafe names, no recipients.
        for bad in [
            offer(vec![&bob_id], ticket_for(&bob, 2), "x.bin"),
            offer(vec![&bob_id], ticket_for(&alice, 2), "../escape"),
            offer(vec![&bob_id], ticket_for(&alice, 2), "CON"),
            offer(vec![], ticket_for(&alice, 2), "x.bin"),
            offer(vec![&bob_id], "ss1garbage".into(), "x.bin"),
        ] {
            let (s, body) = call(
                &app,
                &alice,
                Method::POST,
                "/api/v1/offers",
                Some(bad.clone()),
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{bad} -> {body}");
        }

        // Eve cannot delete Bob's offer; Bob can.
        let id = offers[0]["id"].as_str().unwrap().to_owned();
        let path = format!("/api/v1/offers/{id}");
        let (s, _) = call(&app, &eve, Method::DELETE, &path, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = call(&app, &bob, Method::DELETE, &path, None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (_, inbox) = call(&app, &bob, Method::GET, "/api/v1/offers", None).await;
        assert_eq!(inbox["offers"], json!([]));

        // Removing the contact clears pending offers between them.
        call(
            &app,
            &alice,
            Method::POST,
            "/api/v1/offers",
            Some(offer(vec![&bob_id], ticket_for(&alice, 3), "b.bin")),
        )
        .await;
        let (s, _) = call(
            &app,
            &bob,
            Method::DELETE,
            &format!("/api/v1/contacts/{alice_id}"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        befriend(&app, &alice, &alice_id, &bob, &bob_id).await;
        let (_, inbox) = call(&app, &bob, Method::GET, "/api/v1/offers", None).await;
        assert_eq!(inbox["offers"], json!([]));
    }

    #[tokio::test]
    async fn register_contacts_and_tracker_flow() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let (alice, bob, eve) = (
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        );
        let alice_id = register(&app, &alice, "Alice's laptop").await;
        let bob_id = register(&app, &bob, "Bob's PC").await;
        let eve_id = register(&app, &eve, "Eve").await;

        // /me returns the same Device ID.
        let (s, me) = call(&app, &alice, Method::GET, "/api/v1/me", None).await;
        assert_eq!(
            (s, me["device_id"].as_str().unwrap()),
            (StatusCode::OK, alice_id.as_str())
        );

        // Alice adds Bob using sloppy formatting: pending, identity hidden.
        let sloppy = bob_id.to_lowercase().replace('-', " ");
        let (s, c) = call(
            &app,
            &alice,
            Method::POST,
            "/api/v1/contacts",
            Some(json!({"device_id": sloppy})),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{c}");
        assert_eq!(c["state"], "outgoing");
        assert_eq!(c["name"], Value::Null);

        // Bob sees an incoming request and accepts by adding Alice back.
        let (_, list) = call(&app, &bob, Method::GET, "/api/v1/contacts", None).await;
        assert_eq!(list["contacts"][0]["state"], "incoming");
        assert_eq!(list["contacts"][0]["name"], "Alice's laptop");
        let (_, c) = call(
            &app,
            &bob,
            Method::POST,
            "/api/v1/contacts",
            Some(json!({"device_id": alice_id})),
        )
        .await;
        assert_eq!(c["state"], "mutual");
        assert_eq!(c["endpoint_id"], alice.public().to_string());

        // Tracker: Bob announces a share; Alice (mutual) sees him, Eve (stranger) doesn't.
        let share = "ab".repeat(32);
        let (s, _) = call(
            &app,
            &bob,
            Method::POST,
            "/api/v1/announce",
            Some(json!({"share": share, "complete": true})),
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (_, peers) = call(
            &app,
            &alice,
            Method::GET,
            &format!("/api/v1/peers/{share}"),
            None,
        )
        .await;
        assert_eq!(peers["peers"].as_array().unwrap().len(), 1);
        assert_eq!(peers["peers"][0]["device_id"], bob_id);
        let (_, peers) = call(
            &app,
            &eve,
            Method::GET,
            &format!("/api/v1/peers/{share}"),
            None,
        )
        .await;
        assert!(peers["peers"].as_array().unwrap().is_empty());

        // Error cases.
        let (s, _) = call(
            &app,
            &alice,
            Method::POST,
            "/api/v1/contacts",
            Some(json!({"device_id": alice_id})),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "self");
        let (s, _) = call(
            &app,
            &alice,
            Method::POST,
            "/api/v1/contacts",
            Some(json!({"device_id": "0000-0000-0000"})),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND, "unknown");
        let (s, _) = call(
            &app,
            &alice,
            Method::POST,
            "/api/v1/contacts",
            Some(json!({"device_id": "nope"})),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "malformed");

        // Alice removes Bob: gone for both.
        let (s, _) = call(
            &app,
            &alice,
            Method::DELETE,
            &format!("/api/v1/contacts/{bob_id}"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (_, list) = call(&app, &bob, Method::GET, "/api/v1/contacts", None).await;
        assert!(list["contacts"].as_array().unwrap().is_empty());
        let _ = eve_id;
    }

    #[tokio::test]
    async fn rejects_bad_auth_and_unregistered_devices() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let key = SecretKey::generate();

        // Unregistered but validly signed.
        let (s, _) = call(&app, &key, Method::GET, "/api/v1/contacts", None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Missing header.
        let res = app
            .clone()
            .oneshot(Request::get("/api/v1/me").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Signature for a different path is rejected.
        register(&app, &key, "Me").await;
        let auth = sign_request(&key, "GET", "/api/v1/me", db::now(), b"");
        let req = Request::get("/api/v1/contacts")
            .header(AUTH_HEADER, auth)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // Stale timestamp.
        let auth = sign_request(&key, "GET", "/api/v1/me", db::now() - 3600, b"");
        let req = Request::get("/api/v1/me")
            .header(AUTH_HEADER, auth)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn registration_token_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state_with(
            dir.path(),
            api::Config {
                registration_token: Some("s3cret".into()),
                ..default_config()
            },
        ));
        let key = SecretKey::generate();
        let (s, _) = call(
            &app,
            &key,
            Method::POST,
            "/api/v1/register",
            Some(json!({"name": "x"})),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _) = call(
            &app,
            &key,
            Method::POST,
            "/api/v1/register",
            Some(json!({"name": "x", "token": "s3cret"})),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (_, info) = call(&app, &key, Method::GET, "/api/v1/info", None).await;
        assert_eq!(info["registration_token_required"], true);
    }

    async fn relay_check(app: &Router, id: &str) -> String {
        let req = Request::post("/relay-access")
            .header("x-iroh-endpoint-id", id)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        String::from_utf8(
            axum::body::to_bytes(res.into_body(), 100)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn relay_access_only_for_registered_devices() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let key = SecretKey::generate();
        // The relay sends the id hex-encoded.
        let hex = data_encoding::HEXLOWER.encode(key.public().as_bytes());
        assert_eq!(relay_check(&app, &hex).await, "false");
        register(&app, &key, "Me").await;
        assert_eq!(relay_check(&app, &hex).await, "true");
        assert_eq!(relay_check(&app, "garbage").await, "false");

        let open = router(state_with(
            dir.path(),
            api::Config {
                relay_access_open: true,
                ..default_config()
            },
        ));
        assert_eq!(relay_check(&open, "anything").await, "true");
    }
}
