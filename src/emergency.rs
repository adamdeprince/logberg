use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{delete, get},
};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};

use crate::{
    App, Error, Web,
    access::{self, Access, Permission},
    model::{self, Emergency, Settings},
    store::{self, Operation},
    workflow,
};

mod feeds;
pub(crate) use feeds::FEED;

pub fn public_router() -> Router<App> {
    Router::new()
        .route("/emergency/stream", get(upgrade))
        .route("/alerts/active.json", get(active))
        .merge(feeds::router())
}

const PRESET: &str = "emergency_preset";

#[derive(Serialize, Deserialize)]
pub struct Publication {
    pub revision: String,
    pub message: Emergency,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expired: bool,
}

#[derive(Serialize, Deserialize)]
struct Preset {
    id: String,
    name: String,
    message: Emergency,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Publish { message: Box<Emergency> },
    Preset { id: String },
    End,
}

pub fn admin_router() -> Router<App> {
    Router::new()
        .route("/api/emergency", get(state).put(update))
        .route("/api/emergency/presets", axum::routing::put(save))
        .route("/api/emergency/presets/{id}", delete(remove))
}

fn employee(app: &App, headers: &HeaderMap) -> Web<String> {
    let (user, _) = app
        .auth
        .identify(&app.store, headers)
        .map_err(|_| Error(StatusCode::UNAUTHORIZED, "Sign in to continue".into()))?;
    Access::load(&app.store.read()?, &user)?
        .require(Permission::Emergency)
        .map_err(Error::administrative)?;
    Ok(user)
}

async fn state(State(app): State<App>, headers: HeaderMap) -> Web<Json<Value>> {
    employee(&app, &headers)?;
    let conn = app.store.read()?;
    let settings = workflow::settings(&conn)?;
    let presets = store::list(&conn, PRESET)?
        .into_iter()
        .map(|object| object.decode::<Preset>(PRESET))
        .collect::<Result<Vec<_>>>()?;
    Ok(Json(
        json!({"message": settings.emergency, "presets": presets}),
    ))
}

fn validated(
    conn: &Connection,
    user: &str,
    mut message: Emergency,
    existing: Option<&Emergency>,
) -> Result<Emergency> {
    let mut settings = workflow::settings(conn)?;
    message.active = true;
    settings.emergency = Some(message);
    let settings: Settings = model::decode(
        model::validate("settings", serde_json::to_value(settings)?)?,
        "settings",
    )?;
    let message = settings.emergency.context("Missing emergency message")?;
    for image in &message.images {
        ensure!(
            store::asset_mime(conn, &image.asset)?.is_some_and(|mime| mime.starts_with("image/")),
            "An emergency image must be an uploaded image"
        );
        if !existing
            .is_some_and(|previous| previous.images.iter().any(|item| item.asset == image.asset))
        {
            access::require_publication_asset(conn, user, &image.asset)?;
        }
    }
    Ok(message)
}

async fn update(
    State(app): State<App>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Web<StatusCode> {
    let user = employee(&app, &headers)?;
    crate::block(move || {
        app.store.change(&user, "publish emergency alert", |tx| {
            Access::load(tx, &user)?.require(Permission::Emergency)?;
            let previous = workflow::settings(tx)?.emergency;
            let message = match action {
                Action::Publish { message } => validated(tx, &user, *message, previous.as_ref())?,
                Action::Preset { id } => {
                    let preset: Preset = store::object(tx, PRESET, &id)?
                        .context("Emergency preset not found")?
                        .decode(PRESET)?;
                    let message = preset.message;
                    validated(tx, &user, message.clone(), Some(&message))?
                }
                Action::End => {
                    let Some(message) = previous.as_ref().filter(|value| value.active) else {
                        return Ok((Vec::new(), ()));
                    };
                    Emergency {
                        active: false,
                        ..message.clone()
                    }
                }
            };
            if previous.as_ref() == Some(&message) {
                return Ok((Vec::new(), ()));
            }
            ensure!(
                !message.active
                    || message
                        .expires
                        .is_none_or(|until| until > chrono::Utc::now()),
                "Choose an emergency expiration time in the future"
            );
            let publication = Publication {
                revision: model::id(),
                message,
                expired: false,
            };
            Ok((vec![Operation::put("emergency", "site", publication)?], ()))
        })
    })
    .await
    .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn save(
    State(app): State<App>,
    headers: HeaderMap,
    Json(mut preset): Json<Preset>,
) -> Web<StatusCode> {
    let user = employee(&app, &headers)?;
    preset.name = preset.name.trim().to_owned();
    if !model::identifier(&preset.id)
        || preset.name.is_empty()
        || preset.name.chars().any(char::is_control)
    {
        return Err(Error::invalid("Give the emergency preset a name"));
    }
    app.store
        .change(&user, "save emergency preset", |tx| {
            Access::load(tx, &user)?.require(Permission::Emergency)?;
            let previous: Option<Preset> = store::object(tx, PRESET, &preset.id)?
                .map(|object| object.decode(PRESET))
                .transpose()?;
            preset.message = validated(
                tx,
                &user,
                preset.message,
                previous.as_ref().map(|value| &value.message),
            )?;
            Ok((vec![Operation::put(PRESET, &preset.id, &preset)?], ()))
        })
        .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let user = employee(&app, &headers)?;
    app.store
        .change(&user, "remove emergency preset", |tx| {
            Access::load(tx, &user)?.require(Permission::Emergency)?;
            Ok((vec![Operation::delete(PRESET, &id)], ()))
        })
        .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn active(app: App) -> Web<Json<Value>> {
    Ok(Json(alert(&app)?))
}

pub(crate) fn alert(app: &App) -> Result<Value> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction()?;
    let settings = workflow::settings(&tx)?;
    let published = store::object(&tx, "emergency", "site")?;
    Ok(match settings.active_emergency() {
        Some(message) => json!({
            "active": true, "revision": settings.emergency_revision,
            "title": message.title, "summary": message.summary,
            "cap": message.cap, "expires": message.expires,
            "default_language": settings.default_language,
            "cap_url": published.map(|object| format!("{}/alerts/{}.xml", app.public_origin, object.revision)),
            "url": format!("{}/emergency", app.public_origin)
        }),
        None => {
            let expired = settings.emergency.is_some_and(|message| message.active)
                || published
                    .map(|object| object.decode::<Publication>("emergency"))
                    .transpose()?
                    .is_some_and(|publication| publication.expired);
            json!({"active": false, "revision": settings.emergency_revision, "expired": expired})
        }
    })
}

pub async fn expire_alerts(store: store::Store) {
    let mut updates = store.updates();
    loop {
        let check = {
            let store = store.clone();
            crate::block(move || {
                if store::local(&store.read()?, "role")?.as_deref() != Some("primary") {
                    return Ok(None);
                }
                let now = chrono::Utc::now();
                let expires = workflow::settings(&store.read()?)?
                    .emergency
                    .filter(|message| message.active)
                    .and_then(|message| message.expires);
                if expires.is_some_and(|until| until <= now) {
                    store.change("system", "expire emergency alert", |tx| {
                        let active = workflow::settings(tx)?.emergency.filter(|message| {
                            message.active
                                && message
                                    .expires
                                    .is_some_and(|until| until <= chrono::Utc::now())
                        });
                        let Some(mut message) = active else {
                            return Ok((Vec::new(), ()));
                        };
                        message.active = false;
                        let value = Publication {
                            revision: model::id(),
                            message,
                            expired: true,
                        };
                        Ok((vec![Operation::put("emergency", "site", value)?], ()))
                    })?;
                    return Ok(None);
                }
                Ok(expires)
            })
            .await
        };
        let retry = Duration::from_secs(30);
        let delay = match check {
            Ok(Some(until)) => (until - chrono::Utc::now())
                .to_std()
                .unwrap_or_default()
                .min(retry),
            Ok(None) => retry,
            Err(error) => {
                tracing::warn!(%error, "Recheck emergency alert expiration");
                retry
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            changed = updates.changed() => if changed.is_err() { break; }
        }
    }
}

pub async fn upgrade(State(app): State<App>, mut request: Request) -> Web<Response> {
    let response = create_response_with_body(&request, Body::empty).map_err(Error::invalid)?;
    let connection = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let result = async {
            let connection = tokio::time::timeout(Duration::from_secs(10), connection).await??;
            let config = WebSocketConfig::default()
                .max_message_size(Some(1024))
                .max_frame_size(Some(1024));
            let mut socket = WebSocketStream::from_raw_socket(
                TokioIo::new(connection),
                Role::Server,
                Some(config),
            )
            .await;
            stream(&app, &mut socket).await
        }
        .await;
        if let Err(error) = result {
            tracing::debug!(%error, "Emergency stream ended");
        }
    });
    Ok(response)
}

async fn stream<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    app: &App,
    socket: &mut WebSocketStream<T>,
) -> Result<()> {
    let mut updates = app.store.updates();
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    let mut previous = Value::Null;
    loop {
        let status = alert(app)?;
        if status != previous {
            tokio::time::timeout(
                Duration::from_secs(10),
                socket.send(Message::Text(status.to_string().into())),
            )
            .await??;
            previous = status;
        }
        tokio::select! {
            change = updates.changed() => { change.context("Municipal server stopped")?; }
            _ = heartbeat.tick() => {
                tokio::time::timeout(Duration::from_secs(10), socket.send(Message::Ping(Default::default()))).await??;
            }
            message = socket.next() => match message {
                Some(Ok(Message::Ping(_))) => socket.flush().await?,
                Some(Ok(Message::Pong(_))) => {},
                _ => break,
            },
        }
    }
    Ok(())
}
