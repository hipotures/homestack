//! Local LAN HTTPS reverse proxy for stateless HomeStack HTTP services.
//!
//! Supervises Caddy (Admin API on loopback `127.0.0.1:2019`, `auto_https off`)
//! and serves a loopback control listener on `127.0.0.1:8080`. Caddy exposes:
//! - HTTP `:80`: `/health/live`, `/health/ready`, `/.well-known/homestack/status`
//!   and `301` redirects to HTTPS for configured hostnames.
//! - HTTPS `:443`: transparent reverse proxy for each configured route (with
//!   `flush_interval: -1` for SSE by default, native WebSockets and forwarded
//!   headers), plus bearer-authenticated `/v1/routes` and `/v1/secrets/tls` on
//!   `HOMESTACK_ADMIN_HOST` only.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use base64::Engine;
use hs_model::health::{HeartbeatObservation, Liveness, LivenessStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::process::Command;
use url::Url;
use uuid::Uuid;

const CONTROL_LISTEN: &str = "127.0.0.1:8080";
const CADDY_ADMIN: &str = "http://127.0.0.1:2019";
const CADDY_CONFIG_PATH: &str = "/run/hs-lan-proxy/caddy.json";
const PROBE_PATH: &str = "/health/heartbeat";
const MAX_ROUTES_BYTES: usize = 64 * 1024;
const MAX_TLS_BYTES: usize = 128 * 1024;
const MAX_PEM_BYTES: usize = 64 * 1024;
const MAX_ROUTES: usize = 256;

#[derive(Clone)]
struct AppState {
    admin_host: String,
    admin_key: String,
    state_dir: PathBuf,
    heartbeat: Arc<Heartbeat>,
    http: reqwest::Client,
    config_lock: Arc<tokio::sync::Mutex<()>>,
    runtime: Arc<Mutex<RuntimeConfig>>,
}

#[derive(Clone)]
struct RuntimeConfig {
    routes: Vec<Route>,
    active_tls: Option<Generation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    host: String,
    upstream: String,
    #[serde(default = "default_flush_interval")]
    flush_interval: i64,
}

fn default_flush_interval() -> i64 {
    -1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TlsRequest {
    cert: String,
    key: String,
}

#[derive(Clone)]
struct Generation {
    dir: PathBuf,
    name: String,
}

impl Generation {
    fn path(&self, file: &str) -> PathBuf {
        self.dir.join(&self.name).join(file)
    }
}

struct Heartbeat {
    interval: Duration,
    started: Instant,
    inner: Mutex<HeartbeatState>,
}

struct HeartbeatState {
    last_ok: Option<Instant>,
    count: u64,
}

impl Heartbeat {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            started: Instant::now(),
            inner: Mutex::new(HeartbeatState {
                last_ok: None,
                count: 0,
            }),
        }
    }

    fn record_ok(&self) {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state.last_ok = Some(Instant::now());
        state.count = state.count.saturating_add(1);
    }

    fn snapshot(&self) -> (Liveness, bool) {
        let (age, count) = {
            let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            (state.last_ok.unwrap_or(self.started).elapsed(), state.count)
        };
        let fresh = age <= self.interval.saturating_mul(3);
        let status = if fresh {
            LivenessStatus::Pass
        } else {
            LivenessStatus::Fail
        };
        let mut checks = BTreeMap::new();
        checks.insert(
            "heartbeat:age".to_owned(),
            vec![HeartbeatObservation {
                status,
                observed_value: age.as_secs(),
                observed_unit: Some("s".to_owned()),
            }],
        );
        checks.insert(
            "heartbeat:count".to_owned(),
            vec![HeartbeatObservation {
                status: LivenessStatus::Pass,
                observed_value: count,
                observed_unit: None,
            }],
        );
        (Liveness { status, checks }, fresh)
    }

    async fn run(self: Arc<Self>, http: reqwest::Client, control_addr: SocketAddr) {
        let self_url = format!("http://{control_addr}{PROBE_PATH}");
        let caddy_url = format!("{CADDY_ADMIN}/config/");
        loop {
            let self_ok = http
                .get(&self_url)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            let caddy_ok = http
                .get(&caddy_url)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            if self_ok && caddy_ok {
                self.record_ok();
            }
            tokio::time::sleep(self.interval).await;
        }
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let admin_key = std::env::var("HOMESTACK_ADMIN_KEY").map_err(|_| "HOMESTACK_ADMIN_KEY is required")?;
    if !(32..=256).contains(&admin_key.len())
        || !admin_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("HOMESTACK_ADMIN_KEY must be 32..256 characters of A-Z, a-z, 0-9, '-' or '_'".into());
    }
    let admin_host = std::env::var("HOMESTACK_ADMIN_HOST")
        .map_err(|_| "HOMESTACK_ADMIN_HOST is required")?
        .trim()
        .to_ascii_lowercase();
    validate_hostname(&admin_host).map_err(|m| format!("HOMESTACK_ADMIN_HOST: {m}"))?;

    let state_dir = PathBuf::from(std::env::var("HOMESTACK_STATE_DIR").unwrap_or_else(|_| "/home/app".into()));
    ensure_state_dir(&state_dir)?;

    let seconds: u64 = std::env::var("HOMESTACK_HEARTBEAT_SECONDS")
        .unwrap_or_else(|_| "60".into())
        .parse()?;
    if !(1..=3600).contains(&seconds) {
        return Err("HOMESTACK_HEARTBEAT_SECONDS must be 1..3600".into());
    }
    let caddy_bin = std::env::var("HOMESTACK_CADDY_BIN").unwrap_or_else(|_| "caddy".into());

    let tls_dir = state_dir.join("tls");
    ensure_private_dir(&tls_dir)?;
    let mut active_tls = selected_generation(&tls_dir)?;
    if active_tls.is_none()
        && let (Ok(cert_b64), Ok(key_b64)) = (
            std::env::var("HOMESTACK_TLS_CERT_B64"),
            std::env::var("HOMESTACK_TLS_KEY_B64"),
        )
        && !cert_b64.is_empty()
        && !key_b64.is_empty()
    {
        let cert = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(cert_b64.trim())
                .map_err(|_| "invalid base64 in HOMESTACK_TLS_CERT_B64")?,
        )
        .map_err(|_| "HOMESTACK_TLS_CERT_B64 is not valid UTF-8")?;
        let key = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(key_b64.trim())
                .map_err(|_| "invalid base64 in HOMESTACK_TLS_KEY_B64")?,
        )
        .map_err(|_| "HOMESTACK_TLS_KEY_B64 is not valid UTF-8")?;
        let names = validate_tls_pair(&cert, &key)?;
        let (next, _) = rotate_tls(&tls_dir, &cert, &key)?;
        eprintln!("lan-proxy: bootstrapped TLS certificate for {names:?}");
        active_tls = Some(next);
    }

    let routes = load_routes(&state_dir.join("routes.json"), &admin_host)?;
    let caddy_cfg = build_caddy_config(&admin_host, &routes, active_tls.as_ref())?;
    write_caddy_config(Path::new(CADDY_CONFIG_PATH), &caddy_cfg)?;

    let mut caddy = Command::new(&caddy_bin)
        .args(["run", "--config", CADDY_CONFIG_PATH])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("starting Caddy ({caddy_bin}): {e}"))?;

    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
    let heartbeat = Arc::new(Heartbeat::new(Duration::from_secs(seconds)));
    let state = AppState {
        admin_host,
        admin_key,
        state_dir,
        heartbeat: heartbeat.clone(),
        http: http.clone(),
        config_lock: Arc::new(tokio::sync::Mutex::new(())),
        runtime: Arc::new(Mutex::new(RuntimeConfig { routes, active_tls })),
    };

    let app = Router::new()
        .route("/health/live", get(health_live))
        .route("/health/ready", get(health_ready))
        .route(PROBE_PATH, get(|| async { StatusCode::NO_CONTENT }))
        .route(hs_service_status::PATH, get(service_status))
        .route(
            "/v1/routes",
            get(get_routes)
                .put(put_routes)
                .layer(DefaultBodyLimit::max(MAX_ROUTES_BYTES)),
        )
        .route(
            "/v1/secrets/tls",
            put(put_tls).layer(DefaultBodyLimit::max(MAX_TLS_BYTES)),
        )
        .with_state(state);

    let listen: SocketAddr = CONTROL_LISTEN.parse()?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let local_addr = listener.local_addr()?;
    let hb_task = tokio::spawn(heartbeat.run(http, local_addr));
    eprintln!("lan-proxy: control listener on {local_addr}");

    let server = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal());
    tokio::select! {
        res = server => {
            hb_task.abort();
            stop_caddy(&mut caddy).await;
            res?;
        }
        status = caddy.wait() => {
            hb_task.abort();
            let status = status?;
            return Err(format!("Caddy exited unexpectedly: {status}").into());
        }
    }
    Ok(())
}

async fn stop_caddy(caddy: &mut tokio::process::Child) {
    if let Some(pid) = caddy.id()
        && let Ok(pid) = i32::try_from(pid)
        && let Some(pid) = rustix::process::Pid::from_raw(pid)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    let _ = tokio::time::timeout(Duration::from_secs(10), caddy.wait()).await;
    let _ = caddy.kill().await;
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(value) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return false;
    };
    token.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

async fn health_live(State(state): State<AppState>) -> Response {
    let (health, _) = state.heartbeat.snapshot();
    let status = match health.status {
        LivenessStatus::Pass => StatusCode::OK,
        LivenessStatus::Fail => StatusCode::SERVICE_UNAVAILABLE,
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/health+json")],
        Json(health),
    )
        .into_response()
}

async fn health_ready(State(state): State<AppState>) -> Response {
    let (mut health, fresh) = state.heartbeat.snapshot();
    let has_tls = state
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .active_tls
        .is_some();
    let tls_status = if has_tls {
        LivenessStatus::Pass
    } else {
        LivenessStatus::Fail
    };
    health.checks.insert(
        "tls:certificate".to_owned(),
        vec![HeartbeatObservation {
            status: tls_status,
            observed_value: u64::from(has_tls),
            observed_unit: None,
        }],
    );
    let ready = fresh && has_tls;
    health.status = if ready {
        LivenessStatus::Pass
    } else {
        LivenessStatus::Fail
    };
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/health+json")],
        Json(health),
    )
        .into_response()
}

async fn service_status(State(state): State<AppState>) -> impl IntoResponse {
    let (_, fresh) = state.heartbeat.snapshot();
    let status = if fresh {
        hs_service_status::Status::Pass
    } else {
        hs_service_status::Status::Fail
    };
    Json(hs_service_status::report(status))
}

async fn get_routes(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.admin_key) {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let routes = state
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .routes
        .clone();
    (StatusCode::OK, Json(routes)).into_response()
}

async fn put_routes(State(state): State<AppState>, headers: HeaderMap, Json(mut routes): Json<Vec<Route>>) -> Response {
    if !authorized(&headers, &state.admin_key) {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Err(message) = normalize_and_validate_routes(&mut routes, &state.admin_host) {
        return json_error(StatusCode::BAD_REQUEST, &message);
    }
    let _guard = state.config_lock.lock().await;
    let (previous_routes, active_tls) = {
        let rt = state.runtime.lock().unwrap_or_else(PoisonError::into_inner);
        (rt.routes.clone(), rt.active_tls.clone())
    };
    let cfg = match build_caddy_config(&state.admin_host, &routes, active_tls.as_ref()) {
        Ok(cfg) => cfg,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
    };
    if let Err(error) = reload_caddy(&state.http, &cfg).await {
        eprintln!("lan-proxy: failed to reload routes: {error}");
        return json_error(StatusCode::BAD_GATEWAY, "Caddy rejected the new routes");
    }
    if let Err(error) = save_routes(&state.state_dir.join("routes.json"), &routes) {
        eprintln!("lan-proxy: failed to persist routes: {error}");
        if let Ok(prev_cfg) = build_caddy_config(&state.admin_host, &previous_routes, active_tls.as_ref()) {
            let _ = reload_caddy(&state.http, &prev_cfg).await;
        }
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to persist routes");
    }
    state.runtime.lock().unwrap_or_else(PoisonError::into_inner).routes = routes.clone();
    (StatusCode::OK, Json(routes)).into_response()
}

async fn put_tls(State(state): State<AppState>, headers: HeaderMap, Json(request): Json<TlsRequest>) -> Response {
    if !authorized(&headers, &state.admin_key) {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let names = match validate_tls_pair(&request.cert, &request.key) {
        Ok(names) => names,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
    };
    let _guard = state.config_lock.lock().await;
    let tls_dir = state.state_dir.join("tls");
    let (next, previous) = match rotate_tls(&tls_dir, &request.cert, &request.key) {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("lan-proxy: failed to store TLS generation: {error}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to store TLS certificate");
        }
    };
    let routes = state
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .routes
        .clone();
    let cfg = match build_caddy_config(&state.admin_host, &routes, Some(&next)) {
        Ok(cfg) => cfg,
        Err(message) => {
            let _ = select_generation(&tls_dir, previous.as_ref());
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, &message);
        }
    };
    if let Err(error) = reload_caddy(&state.http, &cfg).await {
        eprintln!("lan-proxy: Caddy rejected TLS certificate: {error}");
        let _ = select_generation(&tls_dir, previous.as_ref());
        return json_error(StatusCode::BAD_REQUEST, "Caddy rejected the certificate/key pair");
    }
    state.runtime.lock().unwrap_or_else(PoisonError::into_inner).active_tls = Some(next);
    eprintln!("lan-proxy: loaded TLS certificate for {names:?}");
    StatusCode::NO_CONTENT.into_response()
}

fn validate_hostname(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return Err("expected a full DNS hostname".to_owned());
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!("invalid DNS label: {label}"));
        }
    }
    Ok(())
}

fn normalize_and_validate_routes(routes: &mut [Route], admin_host: &str) -> Result<(), String> {
    if routes.len() > MAX_ROUTES {
        return Err(format!("at most {MAX_ROUTES} routes are allowed"));
    }
    let mut seen = BTreeSet::new();
    for route in routes {
        route.host = route.host.trim().to_ascii_lowercase();
        validate_hostname(&route.host)?;
        if route.host == admin_host {
            return Err(format!("route host {} conflicts with admin host", route.host));
        }
        if !seen.insert(route.host.clone()) {
            return Err(format!("duplicate route host {}", route.host));
        }
        if route.flush_interval < -1 {
            return Err(format!("invalid flush_interval for {}", route.host));
        }
        let parsed = Url::parse(&route.upstream).map_err(|_| format!("invalid upstream URL for {}", route.host))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("upstream scheme for {} must be http or https", route.host));
        }
        if parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || (parsed.path() != "/" && !parsed.path().is_empty())
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(format!(
                "upstream URL for {} must be scheme://host[:port] only",
                route.host
            ));
        }
        route.upstream = format!(
            "{}://{}",
            parsed.scheme(),
            parsed.port().map_or_else(
                || parsed.host_str().unwrap_or_default().to_owned(),
                |p| format!("{}:{p}", parsed.host_str().unwrap_or_default())
            )
        );
    }
    Ok(())
}

fn validate_tls_pair(cert_pem: &str, key_pem: &str) -> Result<Vec<String>, String> {
    if cert_pem.len() > MAX_PEM_BYTES || key_pem.len() > MAX_PEM_BYTES {
        return Err("PEM file exceeds maximum size".to_owned());
    }
    let (_, pem) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes()).map_err(|_| "invalid certificate PEM")?;
    let cert = pem.parse_x509().map_err(|_| "invalid X.509 certificate")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    if cert.validity().not_after.timestamp() <= now {
        return Err("certificate has expired".to_owned());
    }
    let names = cert
        .subject_alternative_name()
        .map_err(|_| "invalid certificate SAN extension")?
        .map(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    x509_parser::extensions::GeneralName::DNSName(dns) => Some((*dns).to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let has_key_header = key_pem.contains("-----BEGIN PRIVATE KEY-----")
        || key_pem.contains("-----BEGIN EC PRIVATE KEY-----")
        || key_pem.contains("-----BEGIN RSA PRIVATE KEY-----");
    if !has_key_header || !key_pem.contains("-----END ") {
        return Err("invalid private key PEM".to_owned());
    }
    Ok(names)
}

fn build_caddy_config(admin_host: &str, routes: &[Route], tls: Option<&Generation>) -> Result<Value, String> {
    let mgmt_paths = json!(["/health/live", "/health/ready", hs_service_status::PATH]);
    let mut http_routes = vec![json!({
        "match": [{ "path": mgmt_paths }],
        "handle": [{
            "handler": "reverse_proxy",
            "upstreams": [{ "dial": CONTROL_LISTEN }]
        }],
        "terminal": true
    })];
    let mut redirect_hosts: Vec<String> = vec![admin_host.to_owned()];
    for route in routes {
        redirect_hosts.push(route.host.clone());
    }
    http_routes.push(json!({
        "match": [{ "host": redirect_hosts }],
        "handle": [{
            "handler": "static_response",
            "status_code": 301,
            "headers": {
                "Location": ["https://{http.request.host}{http.request.uri}"]
            }
        }],
        "terminal": true
    }));
    http_routes.push(json!({
        "handle": [{
            "handler": "static_response",
            "status_code": 404
        }],
        "terminal": true
    }));

    let mut servers = serde_json::Map::new();
    servers.insert(
        "http".to_owned(),
        json!({
            "listen": [":80"],
            "automatic_https": { "disable": true },
            "routes": http_routes
        }),
    );

    let mut apps = serde_json::Map::new();
    if let Some(generation) = tls {
        let mut https_routes = vec![json!({
            "match": [{
                "host": [admin_host],
                "path": ["/v1/routes", "/v1/secrets/tls", "/health/live", "/health/ready", hs_service_status::PATH]
            }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": CONTROL_LISTEN }]
            }],
            "terminal": true
        })];
        https_routes.push(json!({
            "match": [{ "host": [admin_host] }],
            "handle": [{
                "handler": "static_response",
                "status_code": 404
            }],
            "terminal": true
        }));
        for route in routes {
            let parsed = Url::parse(&route.upstream).map_err(|_| format!("invalid upstream for {}", route.host))?;
            let is_https = parsed.scheme() == "https";
            let host = parsed.host_str().ok_or("missing upstream host")?;
            let port = parsed.port().unwrap_or(if is_https { 443 } else { 80 });
            let dial = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            let mut proxy = json!({
                "handler": "reverse_proxy",
                "flush_interval": route.flush_interval,
                "upstreams": [{ "dial": dial }]
            });
            if is_https {
                proxy["transport"] = json!({
                    "protocol": "http",
                    "tls": {}
                });
            }
            https_routes.push(json!({
                "match": [{ "host": [route.host] }],
                "handle": [proxy],
                "terminal": true
            }));
        }
        servers.insert(
            "https".to_owned(),
            json!({
                "listen": [":443"],
                "automatic_https": { "disable": true },
                "tls_connection_policies": [{
                    "certificate_selection": { "any_tag": ["cert0"] }
                }],
                "routes": https_routes
            }),
        );
        apps.insert(
            "tls".to_owned(),
            json!({
                "certificates": {
                    "load_files": [{
                        "certificate": generation.path("cert.pem"),
                        "key": generation.path("key.pem"),
                        "tags": ["cert0"]
                    }]
                }
            }),
        );
    }

    apps.insert("http".to_owned(), json!({ "servers": servers }));
    Ok(json!({
        "admin": { "listen": "127.0.0.1:2019" },
        "apps": apps
    }))
}

async fn reload_caddy(http: &reqwest::Client, cfg: &Value) -> Result<(), String> {
    let response = http
        .post(format!("{CADDY_ADMIN}/load"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "must-revalidate")
        .json(cfg)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(format!("status {}", response.status()))
    }
}

fn ensure_state_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "state directory must be a real directory",
        ));
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid private directory"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(dir)?;
            if let Some(parent) = dir.parent() {
                File::open(parent)?.sync_all()?;
            }
        }
        Err(e) => return Err(e),
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    File::open(dir)?.sync_all()
}

fn write_private_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(content)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    File::open(parent)?.sync_all()
}

fn write_caddy_config(path: &Path, cfg: &Value) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(parent)?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    let bytes =
        serde_json::to_vec_pretty(cfg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_private_atomic(path, &bytes)
}

fn load_routes(path: &Path, admin_host: &str) -> Result<Vec<Route>, Box<dyn std::error::Error>> {
    let fd = match rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot open routes.json: {e}").into()),
    };
    let mut file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_ROUTES_BYTES as u64 {
        return Err("routes.json is invalid".into());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut routes: Vec<Route> = serde_json::from_str(&text)?;
    normalize_and_validate_routes(&mut routes, admin_host)?;
    Ok(routes)
}

fn save_routes(path: &Path, routes: &[Route]) -> io::Result<()> {
    let bytes =
        serde_json::to_vec_pretty(routes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_private_atomic(path, &bytes)
}

fn generation_name(name: &str) -> bool {
    name.strip_prefix("generation-")
        .and_then(|id| Uuid::parse_str(id).ok())
        .is_some_and(|id| name == format!("generation-{id}"))
}

fn selected_generation(dir: &Path) -> io::Result<Option<Generation>> {
    let current = dir.join("current");
    match fs::symlink_metadata(&current) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(meta) if !meta.file_type().is_symlink() => {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid current TLS link"));
        }
        Ok(_) => {}
    }
    let target = fs::read_link(&current)?;
    let name = target
        .to_str()
        .filter(|name| generation_name(name))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid TLS generation name"))?;
    let generation = Generation {
        dir: dir.to_owned(),
        name: name.to_owned(),
    };
    let cert_meta = fs::symlink_metadata(generation.path("cert.pem"))?;
    let key_meta = fs::symlink_metadata(generation.path("key.pem"))?;
    if !cert_meta.is_file() || !key_meta.is_file() || key_meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid TLS generation files",
        ));
    }
    Ok(Some(generation))
}

fn select_generation(dir: &Path, target: Option<&Generation>) -> io::Result<()> {
    let current = dir.join("current");
    match target {
        Some(generation) => {
            let tmp = dir.join(format!(".current-{}", Uuid::new_v4()));
            symlink(&generation.name, &tmp)?;
            fs::rename(&tmp, &current)?;
        }
        None => match fs::remove_file(&current) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        },
    }
    File::open(dir)?.sync_all()
}

fn rotate_tls(dir: &Path, cert: &str, key: &str) -> io::Result<(Generation, Option<Generation>)> {
    ensure_private_dir(dir)?;
    let previous = selected_generation(dir)?;
    let name = format!("generation-{}", Uuid::new_v4());
    let gen_dir = dir.join(&name);
    fs::DirBuilder::new().mode(0o700).create(&gen_dir)?;
    let write_res = (|| -> io::Result<Generation> {
        write_private_atomic(&gen_dir.join("cert.pem"), cert.as_bytes())?;
        write_private_atomic(&gen_dir.join("key.pem"), key.as_bytes())?;
        let next = Generation {
            dir: dir.to_owned(),
            name,
        };
        select_generation(dir, Some(&next))?;
        Ok(next)
    })();
    match write_res {
        Ok(next) => Ok((next, previous)),
        Err(error) => {
            let _ = fs::remove_dir_all(&gen_dir);
            Err(error)
        }
    }
}
