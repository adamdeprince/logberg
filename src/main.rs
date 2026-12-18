mod access;
mod admin;
mod agent;
mod ai;
mod audit;
mod audit_stream;
mod auth;
mod blog;
mod calendar;
mod citizen;
mod demo;
mod design;
mod dogpelier;
mod embedding;
mod emergency;
mod exports;
mod gullinkambi;
mod history;
mod https;
mod image_delivery;
mod jpeg;
mod jpeg_storage;
mod layout;
mod mail;
mod model;
mod ocr;
mod ordinance;
mod payload;
mod preview;
mod provenance;
mod public;
mod publication;
mod replication;
mod search;
mod sovereignty;
mod store;
mod traffic;
mod validators;
mod virtual_hosts;
mod weather;
mod webpush;
mod websub;
mod widgets;
mod workflow;

use std::{
    env,
    fs::File,
    io::{self, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use serde_json::json;
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::mpsc};
use tokio_util::io::ReaderStream;

use crate::store::Store;

#[derive(Clone)]
pub struct App {
    traffic: traffic::Counters,
    store: Store,
    search: search::SearchIndex,
    auth: auth::Auth,
    http: reqwest::Client,
    public_origin: Arc<str>,
    admin_origin: Arc<str>,
    image_cache: image_delivery::Cache,
    push: Option<Arc<webpush::Push>>,
    websub_hub: Option<url::Url>,
    ocr: ocr::Queue,
}

pub struct Error(StatusCode, String);

impl Error {
    fn administrative(error: anyhow::Error) -> Self {
        if error.is::<access::Denied>() {
            Self::forbidden(error)
        } else {
            Self::invalid(error)
        }
    }

    fn invalid(error: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, error.to_string())
    }
    fn missing(message: impl Into<String>) -> Self {
        Self(StatusCode::NOT_FOUND, message.into())
    }
    fn forbidden(message: impl std::fmt::Display) -> Self {
        Self(StatusCode::FORBIDDEN, message.to_string())
    }
    fn upstream(error: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_GATEWAY, error.to_string())
    }
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!("{error:#}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The server could not complete the request".into(),
        )
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

type Web<T> = std::result::Result<T, Error>;

fn env_value(name: &str, fallback: &str) -> String {
    env::var(name).unwrap_or_else(|_| fallback.into())
}

fn optional_env(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Reading {name}")),
    }
}

pub async fn block<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .context("Worker task failed")?
}

pub async fn file_from_body(body: Body) -> Result<tempfile::NamedTempFile> {
    let temporary = tempfile::NamedTempFile::new()?;
    let output = tokio::fs::File::from_std(temporary.reopen()?);
    let mut output = tokio::io::BufWriter::new(output);
    let mut stream = body.into_data_stream();
    while let Some(part) = stream.next().await {
        output.write_all(&part?).await?;
    }
    output.flush().await?;
    Ok(temporary)
}

pub fn file_body(mut file: File) -> Result<Body> {
    file.seek(SeekFrom::Start(0))?;
    Ok(Body::from_stream(ReaderStream::new(
        tokio::fs::File::from_std(file),
    )))
}

pub struct HttpChunks<'a>(pub &'a mpsc::Sender<io::Result<Bytes>>);

impl Write for HttpChunks<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        // Bound each queued transfer, with no limit on the total response size.
        let count = data.len().min(64 * 1024);
        let mut chunk = Vec::new();
        chunk.try_reserve_exact(count).map_err(io::Error::other)?;
        chunk.extend_from_slice(&data[..count]);
        self.0
            .blocking_send(Ok(Bytes::from(chunk)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Download ended"))?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../assets/site.css"),
    )
}

#[derive(Clone)]
struct Head;

fn etag_matches(line: &str, tag: &str, strong: bool) -> bool {
    // A comma is valid inside an opaque
    // tag, so only split the list at the closing quote of each tag.
    let mut rest = line.trim();
    if rest == "*" {
        return true;
    }
    if strong && tag.starts_with("W/") {
        return false;
    }
    let expected = tag
        .strip_prefix("W/")
        .unwrap_or(tag)
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'));
    let mut found = false;
    while !rest.is_empty() {
        if let Some(next) = rest.strip_prefix(',') {
            rest = next.trim_start();
            continue;
        }
        let weak = rest.starts_with("W/");
        let Some(opaque) = rest.strip_prefix("W/").unwrap_or(rest).strip_prefix('"') else {
            return false;
        };
        let Some((value, next)) = opaque.split_once('"') else {
            return false;
        };
        if value.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return false;
        }
        found |= (!strong || !weak) && expected == Some(value);
        rest = next.trim_start();
        if !rest.is_empty() && !rest.starts_with(',') {
            return false;
        }
    }
    found
}

// Evaluate the selected representation before applying a Range. A failed
// strong precondition takes precedence over a cache revalidation.
fn read_precondition(request: &HeaderMap, tag: &str) -> Option<StatusCode> {
    let matches = |name, strong| {
        request
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|line| etag_matches(line, tag, strong))
    };
    if request.contains_key(header::IF_MATCH) && !matches(header::IF_MATCH, true) {
        Some(StatusCode::PRECONDITION_FAILED)
    } else if matches(header::IF_NONE_MATCH, false) {
        Some(StatusCode::NOT_MODIFIED)
    } else {
        None
    }
}

fn conditional_status(request: &HeaderMap, response: &HeaderMap) -> Option<StatusCode> {
    read_precondition(request, response.get(header::ETAG)?.to_str().ok()?)
}

// An empty body with a known size of zero makes Axum emit Content-Length: 0
// on HEAD, which is incorrect for streams whose GET length is unknown.
fn empty_response_body() -> Body {
    Body::from_stream(futures_util::stream::empty::<
        Result<axum::body::Bytes, std::convert::Infallible>,
    >())
}

fn apply_condition(response: &mut Response, status: StatusCode) {
    *response.status_mut() = status;
    response.headers_mut().remove(header::CONTENT_LENGTH);
    response.headers_mut().remove(header::CONTENT_RANGE);
    if status == StatusCode::PRECONDITION_FAILED {
        let headers = response.headers_mut();
        headers.remove(header::CONTENT_TYPE);
        headers.remove(header::CONTENT_DISPOSITION);
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        *response.body_mut() = Body::empty();
    } else {
        *response.body_mut() = empty_response_body();
    }
}

async fn security_headers(request: axum::extract::Request, next: Next) -> Response {
    respond(request, next, None).await
}

async fn respond(
    mut request: axum::extract::Request,
    next: Next,
    validator: Option<(&store::Store, validators::Ticket)>,
) -> Response {
    let head = request.method() == axum::http::Method::HEAD;
    let read = request.method() == axum::http::Method::GET || head;
    let static_file = request.uri().path().starts_with("/assets/")
        || matches!(
            request.uri().path(),
            "/trust/witness.tar" | "/trust/protocol" | "/exports/schema.json"
        );
    let mut condition = HeaderMap::new();
    for name in [header::IF_MATCH, header::IF_NONE_MATCH] {
        for value in request.headers().get_all(&name) {
            condition.append(name.clone(), value.clone());
        }
    }
    if head {
        request.extensions_mut().insert(Head);
        *request.method_mut() = axum::http::Method::GET;
    }
    let mut response = next.run(request).await;
    if read
        && response.status() == StatusCode::OK
        && !response.headers().contains_key(header::ETAG)
        && (static_file
            && hyper::body::Body::size_hint(response.body())
                .exact()
                .is_some()
            || response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|mime| {
                    [
                        "text/html",
                        "text/css",
                        "text/javascript",
                        "application/javascript",
                    ]
                    .iter()
                    .any(|kind| mime.starts_with(kind))
                }))
    {
        let (mut parts, body) = response.into_parts();
        response = match axum::body::to_bytes(body, usize::MAX).await {
            Ok(bytes) => {
                use sha2::{Digest, Sha256};
                let validator = format!("\"{}\"", hex::encode(Sha256::digest(&bytes)));
                parts.headers.insert(
                    header::ETAG,
                    HeaderValue::from_str(&validator).expect("hex ETag"),
                );
                Response::from_parts(parts, Body::from(bytes))
            }
            Err(error) => Error::from(anyhow::Error::from(error)).into_response(),
        };
    }
    if let Some(size) = hyper::body::Body::size_hint(response.body()).exact()
        && read
        && response.status() == StatusCode::OK
    {
        response
            .headers_mut()
            .entry(header::CONTENT_LENGTH)
            .or_insert(size.into());
    }
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("same-origin"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(CONTENT_POLICY));
    if let Some((store, ticket)) = validator {
        store.validators.finish(ticket, &mut response, &store.path);
    }
    if read
        && response.status() == StatusCode::OK
        && let Some(status) = conditional_status(&condition, response.headers())
    {
        apply_condition(&mut response, status);
    } else if head {
        *response.body_mut() = empty_response_body();
    }
    response
}

const CONTENT_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' https://fonts.googleapis.com; style-src-attr 'unsafe-inline'; font-src 'self' https://fonts.gstatic.com; img-src 'self'; frame-src https:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

async fn admin_headers(
    State(mut app): State<App>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if let Err(error) = virtual_hosts::select(&mut app, &request, true) {
        return error.into_response();
    }
    if !request.method().is_safe() {
        let headers = request.headers();
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok());
        let marked = headers
            .get("x-muni-request")
            .is_some_and(|value| value == "admin");
        if !marked || origin.is_some_and(|origin| origin != &*app.admin_origin) {
            return Error::forbidden("This admin request must come from the admin site")
                .into_response();
        }
        // Reject anonymous writes before any JSON or upload extractor reads the body.
        // Handlers still enforce their individual permissions.
        match request.uri().path() {
            "/api/login" => {
                if let Err(error) = app.auth.admit_login(&request) {
                    return error.into_response();
                }
            }
            "/api/logout" => {}
            _ => {
                if let Err(error) = admin::identity(&app, headers) {
                    return error.into_response();
                }
            }
        }
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(mut origin) = url::Url::parse(&app.admin_origin) {
        let scheme = if origin.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        if origin.set_scheme(scheme).is_ok() {
            let websocket = origin.origin().ascii_serialization();
            let content =
                CONTENT_POLICY.replace("script-src 'self'", "script-src 'self' 'wasm-unsafe-eval'");
            if let Ok(policy) = HeaderValue::from_str(&format!(
                "{content}; connect-src 'self' {websocket}; worker-src 'self' blob:"
            )) {
                response
                    .headers_mut()
                    .entry(header::CONTENT_SECURITY_POLICY)
                    .or_insert(policy);
            }
        }
    }
    response
}

async fn serve_primary(
    State(mut app): State<App>,
    mut request: axum::extract::Request,
    next: Next,
) -> Web<Response> {
    virtual_hosts::select(&mut app, &request, false)?;
    let host = app.traffic.host;
    // A single-site proxy can pass arbitrary Host aliases. Keep a misplaced
    // request for the staff origin out of the public site's counters too.
    let admin_host = host == traffic::Host::Unscoped
        && request
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|name| {
                let authority = |origin: &str| {
                    origin.split_once("://").is_some_and(|(_, host)| {
                        host.trim_end_matches('/').eq_ignore_ascii_case(name)
                    })
                };
                authority(&app.admin_origin) && !authority(&app.public_origin)
            });
    let staff = admin_host
        || (request.headers().contains_key(header::COOKIE)
            && app.auth.identify(&app.store, request.headers()).is_ok());
    if host != traffic::Host::Unscoped {
        request.extensions_mut().insert(app);
    }
    let mut response = next.run(request).await;
    traffic::scope(&mut response, host, staff);
    Ok(response)
}

async fn health(State(app): State<App>) -> Web<Json<serde_json::Value>> {
    let state = app.store.position()?;
    Ok(Json(
        json!({"role": state.role, "schema": state.schema, "term": state.term, "checkpoint": state.checkpoint, "ready": state.checkpoint > 0}),
    ))
}

pub fn http_client() -> Result<reqwest::Client> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(https::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(reqwest::Client::builder()
        .user_agent(concat!("Sovereignty/", env!("CARGO_PKG_VERSION")))
        .use_preconfigured_tls(tls)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()?)
}

#[derive(Parser)]
#[command(name = "sovereignty", version, about = "Sovereignty municipal CMS")]
struct Cli {
    /// SQLite database file. Overrides MUNI_DB (default data/muni.sqlite3).
    #[arg(long, global = true, value_name = "FILE")]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the public site and staff administration.
    Serve,
    /// Write aggregate public traffic by UTC hour, resource and action as CSV.
    TrafficReport,
    /// Print the selected database's role and replication position.
    Status,
    /// Point this primary at an HTTPS standby.
    Peer { url: String },
    /// Promote a standby after fencing the previous primary.
    Promote {
        #[arg(long)]
        previous_primary_fenced: bool,
    },
    /// Write a SQLite snapshot to a new file.
    Backup { destination: PathBuf },
    /// Create an ML-DSA-87 municipal signing key.
    AuditKeygen { key: PathBuf },
    /// Initialize the signed public audit using MUNI_SIGNING_KEY.
    AuditInit { municipality: uuid::Uuid },
    /// Reset an existing staff account using a new password read from stdin.
    ResetPassword { username: String },
    /// Create a new Dogpelier demonstration database at --db.
    InitDogpelier,
    /// Create a new Gullinkambi demonstration database at --db.
    InitGullinkambi,
    /// Import the multilingual Sovereignty website into a new --db file.
    InitSovereignty,
    /// Generate a private Web Push VAPID key at a new path.
    WebPushKeygen { key: PathBuf },
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Cli::parse();
    tracing_subscriber::fmt().with_target(false).init();
    let command = args.command.unwrap_or(Command::Serve);
    if let Command::WebPushKeygen { key } = &command {
        webpush::keygen(key)?;
        return Ok(());
    }
    if let Command::AuditKeygen { key } = &command {
        let signer = audit::provider().generate(key)?;
        println!(
            "{}",
            hex::encode(muni_audit_protocol::key_fingerprint(signer.public_key())?)
        );
        return Ok(());
    }
    if matches!(
        command,
        Command::InitDogpelier | Command::InitGullinkambi | Command::InitSovereignty
    ) {
        let path = args
            .db
            .context("Use --db FILE to choose a new demo database")?;
        let staff = env_value("MUNI_BOOTSTRAP_USER", "admin");
        let password = env::var("MUNI_BOOTSTRAP_PASSWORD").ok();
        let signer = audit::configured_signer()?;
        let town = if matches!(command, Command::InitSovereignty) {
            sovereignty::create(&path, &staff, password.as_deref(), signer)?;
            "Sovereignty"
        } else if matches!(command, Command::InitGullinkambi) {
            gullinkambi::create(&path, &staff, password.as_deref(), signer)?;
            "Gullinkambi"
        } else {
            dogpelier::create(&path, &staff, password.as_deref(), signer)?;
            "Dogpelier"
        };
        println!("Created {town} at {}", path.display());
        return Ok(());
    }
    let path = args
        .db
        .or_else(|| env::var_os("MUNI_DB").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("data/muni.sqlite3"));
    if matches!(command, Command::TrafficReport) {
        return traffic::report(&path, io::stdout().lock());
    }
    if matches!(command, Command::Serve) {
        tracing::info!(database = %path.display(), "Opening site database");
    }
    let mut store = match command {
        Command::Serve => Store::open(path, &env_value("MUNI_ROLE", "primary"))?,
        Command::AuditInit { .. } => Store::open(path, "primary")?,
        _ => Store::open_existing(path)?,
    };
    match command {
        Command::AuditInit { municipality } => {
            let signer = audit::configured_signer()?
                .context("Set MUNI_SIGNING_KEY to the municipality's ML-DSA-87 private key file")?;
            let identity = store.init_audit(&signer, municipality)?;
            println!(
                "{}",
                json!({"municipality":identity.municipality,"chain":identity.chain,"key_id":hex::encode(identity.key)})
            );
            return Ok(());
        }
        Command::Status => {
            println!("{}", serde_json::to_string_pretty(&store.position()?)?);
            return Ok(());
        }
        Command::Peer { url } => {
            store.configure_peer(&url)?;
            return Ok(());
        }
        Command::Promote {
            previous_primary_fenced,
        } => {
            ensure!(
                previous_primary_fenced,
                "Fence the previous primary before promotion"
            );
            println!("{}", serde_json::to_string_pretty(&store.promote()?)?);
            return Ok(());
        }
        Command::Backup { destination } => {
            store.checkpoint_backup(&destination)?;
            return Ok(());
        }
        Command::ResetPassword { username } => {
            let mut password = String::new();
            std::io::stdin().read_line(&mut password)?;
            auth::reset_password(&store, &username, password.trim_end_matches(['\r', '\n']))?;
            println!("Password reset for {username}");
            return Ok(());
        }
        Command::Serve => {}
        Command::TrafficReport
        | Command::AuditKeygen { .. }
        | Command::InitDogpelier
        | Command::InitSovereignty
        | Command::InitGullinkambi
        | Command::WebPushKeygen { .. } => {
            unreachable!()
        }
    }
    store.configure_audit_signer(audit::configured_signer()?)?;
    workflow::bootstrap(
        &store,
        &env_value("MUNI_BOOTSTRAP_USER", "admin"),
        env::var("MUNI_BOOTSTRAP_PASSWORD").ok().as_deref(),
    )?;
    let public_origin = env_value("MUNI_PUBLIC_ORIGIN", "http://127.0.0.1:3000");
    let admin_origin = env_value("MUNI_ADMIN_ORIGIN", "http://127.0.0.1:3001");
    ensure!(
        public_origin != admin_origin,
        "Use separate public and admin origins"
    );
    let http_origin = optional_env("MUNI_PUBLIC_HTTP_ORIGIN")?;
    virtual_hosts::configure(
        &store,
        &[
            &public_origin,
            &admin_origin,
            http_origin.as_deref().unwrap_or(&public_origin),
        ],
    )?;
    tracing::info!("Preparing public site files");
    store.configure_public_files(&public_origin)?;
    let search = search::SearchIndex::default();
    let app = App {
        traffic: traffic::Counters::default(),
        image_cache: image_delivery::Cache::for_database(&store.path)?,
        store: store.clone(),
        search: search.clone(),
        auth: auth::Auth::new(
            env::var("MUNI_SESSION_KEY").ok(),
            admin_origin.starts_with("https://"),
        )?,
        http: http_client()?,
        public_origin: public_origin.into(),
        admin_origin: admin_origin.into(),
        push: webpush::Push::configured()?.map(Arc::new),
        websub_hub: websub::configured()?,
        ocr: ocr::Queue::new(),
    };
    tokio::spawn(weather::run(
        store.clone(),
        app.http.clone(),
        app.public_origin.clone(),
    ));
    tokio::spawn(emergency::expire_alerts(store.clone()));
    if app.push.is_some() {
        tokio::spawn(webpush::run(app.clone()));
    }
    if app.websub_hub.is_some() {
        tokio::spawn(websub::run(app.clone()));
    }
    if let Some(task) = replication::start(store).await? {
        tokio::spawn(task);
    }
    jpeg_storage::start(app.store.clone())?;
    let traffic = traffic::Writer::start(app.store.clone(), app.traffic.clone())?;
    search.start(app.store.clone())?;
    let result = tokio::select! {
        result = serve_sites(app) => result,
        signal = shutdown_signal() => {
            tracing::info!("Shutting down Sovereignty");
            signal.context("Listening for shutdown")
        }
    };
    // Tokio waits for already running blocking tasks when the runtime drops.
    // Stop both the indexer and any in-flight query before that wait begins.
    search.stop();
    traffic.stop().await?;
    result
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            ctrl = tokio::signal::ctrl_c() => ctrl,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn serve_sites(app: App) -> Result<()> {
    let public_https = optional_env("MUNI_PUBLIC_HTTPS_BIND")?;
    let shared_https = optional_env("MUNI_HTTPS_BIND")?;
    ensure!(
        public_https
            .as_ref()
            .zip(shared_https.as_ref())
            .is_none_or(|(a, b)| a == b),
        "MUNI_PUBLIC_HTTPS_BIND and MUNI_HTTPS_BIND specify different addresses"
    );
    let public_https = public_https.or(shared_https);
    let admin_https = optional_env("MUNI_ADMIN_HTTPS_BIND")?;
    let certificates = env::var_os("MUNI_HTTPS_CERT_DIR");
    let public_http = optional_env("MUNI_PUBLIC_HTTP_BIND")?.or_else(|| {
        public_https
            .is_none()
            .then(|| env_value("MUNI_PUBLIC_BIND", "127.0.0.1:3000"))
    });

    let public_listener = if let Some(address) = public_http {
        let listener = TcpListener::bind(&address)
            .await
            .with_context(|| format!("Binding public HTTP listener at {address}"))?;
        tracing::info!(address = ?listener.local_addr()?, "Public HTTP listening");
        Some(listener)
    } else {
        None
    };
    if public_https.is_some() || admin_https.is_some() {
        let directory = certificates.context("Set MUNI_HTTPS_CERT_DIR for native HTTPS")?;
        let origins = [&*app.public_origin, &*app.admin_origin];
        let addresses = https::Addresses {
            public: public_https.as_deref(),
            admin: admin_https.as_deref(),
        };
        let (public, admin) = routers(app.clone());
        let plain = if let Some(listener) = public_listener {
            let mut http_app = app.clone();
            http_app.public_origin =
                public_http_origin(&app.public_origin, listener.local_addr()?.port())?.into();
            Some((listener, public_router(http_app)))
        } else {
            None
        };
        tokio::select! {
            result = https::serve(addresses, directory.into(), origins, app.store.clone(), public, admin) => result?,
            result = serve_public_http(plain) => result?,
        }
    } else {
        ensure!(
            certificates.is_none(),
            "Configure an HTTPS bind address to use native certificates"
        );
        let public_listener = public_listener.context("Missing public HTTP listener")?;
        let admin_listener = TcpListener::bind(env_value("MUNI_ADMIN_BIND", "127.0.0.1:3001"))
            .await
            .context("Binding the admin HTTP listener")?;
        tracing::info!(address = ?admin_listener.local_addr()?, "Admin HTTP listening");
        let (public, admin) = routers(app);
        tokio::select! {
            result = axum::serve(public_listener, public.into_make_service_with_connect_info::<traffic::Reads>()) => result?,
            result = axum::serve(admin_listener, admin.into_make_service_with_connect_info::<std::net::SocketAddr>()) => result?,
        }
    }
    Ok(())
}

fn public_http_origin(canonical: &str, port: u16) -> Result<String> {
    if let Some(origin) = optional_env("MUNI_PUBLIC_HTTP_ORIGIN")? {
        let origin = publication::validate_origin(&origin)?;
        ensure!(
            origin.starts_with("http://"),
            "MUNI_PUBLIC_HTTP_ORIGIN must use HTTP"
        );
        return Ok(origin);
    }
    let mut url = url::Url::parse(canonical)?;
    if url.scheme() == "https" {
        url.set_scheme("http")
            .map_err(|_| anyhow::anyhow!("Invalid public HTTP scheme"))?;
        url.set_port(Some(port))
            .map_err(|_| anyhow::anyhow!("Invalid public HTTP port"))?;
    }
    Ok(url.origin().ascii_serialization())
}

async fn serve_public_http(site: Option<(TcpListener, Router)>) -> std::io::Result<()> {
    match site {
        Some((listener, router)) => {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<traffic::Reads>(),
            )
            .await
        }
        None => std::future::pending().await,
    }
}

fn common_routes() -> Router<App> {
    Router::new()
        .route("/health", get(health))
        .route("/assets/site.css", get(css))
}

fn public_router(app: App) -> Router {
    public::router()
        .merge(emergency::public_router())
        .merge(webpush::router())
        .merge(websub::router())
        .merge(citizen::router())
        .merge(calendar::router())
        .route(
            "/request-attachments/{id}/{attachment}",
            get(admin::public_request_attachment),
        )
        .merge(exports::router())
        .merge(publication::router())
        .merge(audit::router())
        .merge(payload::router())
        .merge(common_routes())
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(app.clone(), serve_primary))
        .layer(middleware::from_fn_with_state(
            app.clone(),
            validators::serve,
        ))
        .layer(middleware::from_fn_with_state(
            app.traffic.clone(),
            traffic::measure,
        ))
        .with_state(app)
}

fn routers(app: App) -> (Router, Router) {
    let public = public_router(app.clone());
    let admin = admin::router()
        .merge(citizen::staff_router())
        .merge(ocr::router())
        .merge(common_routes())
        .layer(DefaultBodyLimit::disable())
        // Preserve Axum's default unauthenticated JSON budget on the login form.
        .merge(admin::login_router())
        .layer(middleware::from_fn_with_state(app.clone(), admin_headers))
        .layer(middleware::from_fn(security_headers))
        .with_state(app);
    (public, admin)
}

#[cfg(test)]
mod tests;

fn required_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    headers
        .get(name)
        .context(format!("Missing {name}"))?
        .to_str()
        .context(format!("Invalid {name}"))
}
