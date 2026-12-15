use std::{sync::LazyLock, time::Duration};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use regex::{Captures, Regex};
use serde::Serialize;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};
use tower::ServiceExt;

use crate::{
    App, Error, Web,
    model::{self, Draft, DraftStatus},
    public::esc,
    store::{self, Store},
};

pub fn router() -> Router<App> {
    Router::new()
        .route("/changeset/{id}", get(view))
        .route("/changeset/{id}/", get(view))
        .route("/changeset/{id}/{*rest}", get(view))
        .route("/changeset/{id}/updates", get(upgrade))
        .route("/api/draft-updates", get(all_updates))
        .route("/assets/preview.js", get(script))
}

async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../assets/preview.js"),
    )
}

#[derive(Serialize)]
struct Update {
    revision: String,
    closed: bool,
    conflicts: Vec<ConflictNotice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provenance: Option<crate::provenance::Mode>,
}

#[derive(Serialize)]
struct ConflictNotice {
    draft: String,
    kind: String,
    target: String,
    published_revision: Option<i64>,
}

fn preview_state(store: &Store, user: &str, id: &str) -> Result<Option<Update>> {
    let mut conn = store.read()?;
    let tx = conn.transaction()?;
    let Some(object) = store::object(&tx, "draft", id)? else {
        return Ok(None);
    };
    let revision = object.revision;
    let draft: Draft = object.decode("draft")?;
    let closed = !matches!(draft.status, DraftStatus::Open | DraftStatus::Submitted);
    let published: i64 = tx.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM public_history",
        [],
        |row| row.get(0),
    )?;
    let conflicts = if !closed && draft.author == user {
        crate::workflow::conflicts(&tx, id)?
            .into_iter()
            .map(|item| ConflictNotice {
                draft: id.to_owned(),
                kind: item.kind,
                target: item.target,
                published_revision: item.published_revision,
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(Some(Update {
        revision: format!("{revision}:{published}"),
        closed,
        conflicts,
        provenance: None,
    }))
}

fn employee_updates(store: &Store, user: &str) -> Result<Update> {
    let conn = store.read()?;
    let mut query = conn.prepare(
        "SELECT d.id,json_extract(e.value,'$.kind'),json_extract(e.value,'$.target'),p.revision
         FROM objects e JOIN objects d ON d.kind='draft' AND d.id=json_extract(e.value,'$.draft')
         LEFT JOIN objects p ON p.kind=json_extract(e.value,'$.kind') AND p.id=json_extract(e.value,'$.target')
         WHERE e.kind='edit' AND json_extract(d.value,'$.author')=?1
           AND json_extract(d.value,'$.status') IN ('open','submitted')
           AND json_extract(e.value,'$.base') IS NOT p.revision
         ORDER BY d.id,e.id",
    )?;
    let conflicts = query
        .query_map([user], |row| {
            Ok(ConflictNotice {
                draft: row.get(0)?,
                kind: row.get(1)?,
                target: row.get(2)?,
                published_revision: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Update {
        revision: String::new(),
        closed: false,
        conflicts,
        provenance: Some(crate::provenance::mode(&conn)?),
    })
}

async fn view(State(app): State<App>, mut request: Request) -> Web<Response> {
    let original = request
        .uri()
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_owned();
    let address = request
        .uri()
        .path()
        .strip_prefix("/changeset/")
        .ok_or_else(|| Error::missing("Preview not found"))?;
    let (id, path) = address.split_once('/').unwrap_or((address, ""));
    if !model::identifier(id) {
        return Err(Error::missing("Preview not found"));
    }
    let Ok((user, _)) = app.auth.identify(&app.store, request.headers()) else {
        let next = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("preview", &original)
            .finish();
        return Ok((StatusCode::UNAUTHORIZED, Html(format!(
            "<!doctype html><html lang=\"en\"><title>Change set preview</title><meta name=\"viewport\" content=\"width=device-width\"><link rel=\"stylesheet\" href=\"/assets/site.css\"><main class=\"public-main\"><h1>Change set preview</h1><p><a href=\"/?{}\">Sign in as municipal staff to view this preview</a></p></main></html>",
            esc(&next)
        ))).into_response());
    };
    let update = preview_state(&app.store, &user, id)?
        .filter(|update| !update.closed)
        .ok_or_else(|| Error::missing("This change set is no longer open for preview"))?;
    let mut preview = app;
    preview.store = preview.store.for_preview(id.to_owned());
    let mut prefix = format!("/changeset/{id}");
    let path = if let Some(rest) = path.strip_prefix("hosts/") {
        let (target, path) = rest.split_once('/').unwrap_or((rest, ""));
        if !model::identifier(target) {
            return Err(Error::missing("Virtual host not found"));
        }
        let host: crate::virtual_hosts::VirtualHost =
            store::object(&preview.store.read()?, "virtual_host", target)?
                .ok_or_else(|| Error::missing("Virtual host not found"))?
                .decode("virtual_host")?;
        prefix.push_str(&format!("/hosts/{target}"));
        preview.public_origin =
            crate::virtual_hosts::origin(&preview.public_origin, &host.hostname)?.into();
        preview.store.virtual_host = Some(std::sync::Arc::new(host));
        path
    } else {
        path
    };
    let inner = match request.uri().query() {
        Some(query) => format!("/{path}?{query}"),
        None => format!("/{path}"),
    };
    *request.uri_mut() = inner.parse::<Uri>().map_err(Error::invalid)?;
    // Route the inner URL independently of the outer preview path parameters.
    request.extensions_mut().clear();
    let public_origin = preview.public_origin.clone();
    let mut response = crate::public::view_router()
        .with_state(preview)
        .oneshot(request)
        .await
        .expect("preview router is infallible");
    if let Some(location) = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
    {
        let next = scope_url(location, &prefix, &public_origin);
        if let Ok(value) = HeaderValue::from_str(&next) {
            response.headers_mut().insert(header::LOCATION, value);
        }
    }
    if !response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|mime| mime.to_str().ok())
        .is_some_and(|mime| mime.starts_with("text/html"))
    {
        return Ok(response);
    }
    let (mut parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX)
        .await
        .map_err(anyhow::Error::from)?;
    let html = std::str::from_utf8(&bytes).map_err(anyhow::Error::from)?;
    let html = scope_html(html, &prefix, &public_origin, &update.revision);
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::ETAG);
    Ok(Response::from_parts(parts, Body::from(html)))
}

fn scope_url(value: &str, prefix: &str, public_origin: &str) -> String {
    let local = value
        .strip_prefix(public_origin)
        .filter(|path| path.starts_with('/'))
        .unwrap_or(value);
    if !local.starts_with('/') || local.starts_with("//") || local == "/assets/site.css" {
        return value.to_owned();
    }
    if [
        "/trust",
        "/exports",
        "/subscribe",
        "/alerts.atom",
        "/news.atom",
        "/meetings.atom",
        "/changes.atom",
    ]
    .iter()
    .any(|path| {
        local == *path
            || local
                .strip_prefix(path)
                .is_some_and(|rest| rest.starts_with(['/', '?']))
    }) {
        return format!("{public_origin}{local}");
    }
    format!("{prefix}{local}")
}

fn scope_html(html: &str, prefix: &str, public_origin: &str, revision: &str) -> String {
    // Public templates and stored rich-text sanitization emit complete HTML tags.
    // Consume full quoted attributes so text inside labels cannot be rewritten.
    static TAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<[a-zA-Z][a-zA-Z0-9:-]*(?:[^>"']|"[^"]*"|'[^']*')*>"#).unwrap()
    });
    static ATTR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"([a-zA-Z_:-][a-zA-Z0-9_:.\-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
    });
    let html = TAG.replace_all(html, |tag: &Captures<'_>| {
        ATTR.replace_all(&tag[0], |attribute: &Captures<'_>| {
            let name = &attribute[1];
            let value = attribute
                .get(2)
                .or_else(|| attribute.get(3))
                .unwrap()
                .as_str();
            let quote = if attribute.get(2).is_some() {
                '"'
            } else {
                '\''
            };
            let rewritten = match name {
                "href" | "src" | "action" => scope_url(value, prefix, public_origin),
                "srcset" if value.starts_with("/media/") => value
                    .split(',')
                    .map(|part| scope_url(part.trim_start(), prefix, public_origin))
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => return attribute[0].to_owned(),
            };
            format!("{name}={quote}{rewritten}{quote}")
        })
        .into_owned()
    });
    let updates = prefix
        .split_once("/hosts/")
        .map_or(prefix, |(root, _)| root);
    html.replacen("</head>", &format!(
        "<meta name=\"robots\" content=\"noindex, nofollow\"><script type=\"module\" src=\"/assets/preview.js\" data-preview=\"{updates}\" data-revision=\"{revision}\"></script></head>"
    ), 1).replacen("</header>", "</header><aside class=\"preview-status\"><strong>Staff preview</strong> · Forms are disabled. <span role=\"status\" id=\"preview-status\"></span></aside>", 1)
}

async fn upgrade(
    State(app): State<App>,
    Path(id): Path<String>,
    request: Request,
) -> Web<Response> {
    websocket(app, Some(id), request)
}

async fn all_updates(State(app): State<App>, request: Request) -> Web<Response> {
    websocket(app, None, request)
}

fn websocket(app: App, id: Option<String>, mut request: Request) -> Web<Response> {
    let headers = request.headers().clone();
    let user = authenticated(&app, &headers)?;
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        != Some(&app.admin_origin)
    {
        return Err(Error::forbidden(
            "Open the preview stream from the admin site",
        ));
    }
    if let Some(id) = &id
        && (!model::identifier(id) || preview_state(&app.store, &user, id)?.is_none())
    {
        return Err(Error::missing("Preview not found"));
    }
    let response = create_response_with_body(&request, Body::empty).map_err(Error::invalid)?;
    let connection = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let result = async {
            let connection = tokio::time::timeout(Duration::from_secs(10), connection).await??;
            // Clients send only WebSocket control frames. Limit unsolicited data frames.
            let config = WebSocketConfig::default()
                .max_message_size(Some(1024))
                .max_frame_size(Some(1024));
            let mut socket = WebSocketStream::from_raw_socket(
                TokioIo::new(connection),
                Role::Server,
                Some(config),
            )
            .await;
            stream(&app, &headers, id.as_deref(), &mut socket).await
        }
        .await;
        if let Err(error) = result {
            tracing::debug!(%error, "Change set preview stream ended");
        }
    });
    Ok(response)
}

fn authenticated(app: &App, headers: &HeaderMap) -> Web<String> {
    app.auth
        .identify(&app.store, headers)
        .map(|(user, _)| user)
        .map_err(|_| {
            Error(
                StatusCode::UNAUTHORIZED,
                "Sign in to view this preview".into(),
            )
        })
}

async fn stream<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    app: &App,
    headers: &HeaderMap,
    id: Option<&str>,
    socket: &mut WebSocketStream<T>,
) -> Result<()> {
    let mut updates = app.store.updates();
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    let mut last = String::new();
    loop {
        let user = app.auth.identify(&app.store, headers)?.0;
        let update = if let Some(id) = id {
            let Some(update) = preview_state(&app.store, &user, id)? else {
                break;
            };
            update
        } else {
            employee_updates(&app.store, &user)?
        };
        let message = serde_json::to_string(&update)?;
        if message != last {
            tokio::time::timeout(
                Duration::from_secs(10),
                socket.send(Message::Text(message.clone().into())),
            )
            .await??;
            last = message;
        }
        if update.closed {
            break;
        }
        tokio::select! {
            update = updates.changed() => { update.context("Preview server stopped")?; },
            _ = heartbeat.tick() => {
                tokio::time::timeout(Duration::from_secs(10), socket.send(Message::Ping(Default::default()))).await??;
            },
            message = socket.next() => match message {
                Some(Ok(Message::Ping(_))) => socket.flush().await?,
                Some(Ok(Message::Pong(_))) => {},
                _ => break,
            },
        }
    }
    Ok(())
}
