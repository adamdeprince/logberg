use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    extract::{Request, State},
    http::{Response, StatusCode},
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use muni_audit_protocol::{
    Digest,
    wire::{Envelope, MAX_FRAME, Wire},
};
use rusqlite::OptionalExtension;
use tokio::{
    sync::Semaphore,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};

use crate::{App, Error, Web, audit, store::Store};

const TIMEOUT: Duration = Duration::from_secs(15);
static CONNECTIONS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(64)));

pub async fn upgrade(State(app): State<App>, mut request: Request) -> Web<impl IntoResponse> {
    if audit::identity(&app.store.read()?)?.is_none() {
        return Err(Error::missing("Public signing is not configured"));
    }
    let permit = CONNECTIONS.clone().try_acquire_owned().map_err(|_| {
        Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Witness stream is busy".into(),
        )
    })?;
    let response =
        create_response_with_body(&request, axum::body::Body::empty).map_err(Error::invalid)?;
    let upgraded = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let _permit = permit;
        let task = async {
            let connection = timeout(TIMEOUT, upgraded).await??;
            let mut socket = WebSocketStream::from_raw_socket(
                TokioIo::new(connection),
                Role::Server,
                Some(config()),
            )
            .await;
            stream(&app.store, &mut socket).await
        };
        if let Err(error) = task.await {
            tracing::debug!(%error, "Public witness stream ended");
        }
    });
    Ok::<Response<_>, Error>(response)
}

fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(MAX_FRAME)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_FRAME * 2)
        .max_frame_size(Some(MAX_FRAME))
        .max_message_size(Some(MAX_FRAME))
}

pub(crate) async fn stream<T>(store: &Store, socket: &mut WebSocketStream<T>) -> Result<()>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let greeting = timeout(TIMEOUT, socket.next())
        .await?
        .context("Missing witness hello")??;
    let Message::Binary(greeting) = greeting else {
        anyhow::bail!("Expected binary witness hello")
    };
    let Wire::Hello {
        municipality,
        chain,
        mut position,
    } = Wire::parse(&greeting)?
    else {
        anyhow::bail!("Expected witness hello");
    };
    let (public, divergence) = {
        let mut conn = store.read()?;
        let tx = conn.transaction()?;
        let (identity, public) = audit::identity(&tx)?.context("Missing public audit identity")?;
        let head = audit::head(&tx)?.context("Missing audit head")?;
        let reason = if identity.municipality != municipality || identity.chain != chain {
            Some(1)
        } else if let Some((sequence, digest)) = position {
            if sequence > head.0 {
                Some(2)
            } else if stored_digest(&tx, sequence)? != Some(digest) {
                Some(3)
            } else {
                None
            }
        } else {
            None
        };
        let sign = reason
            .map(|reason| -> Result<Wire> {
                Ok(Wire::Divergence {
                    reason,
                    head: covering_checkpoint(&tx, head.0)?.context("Missing signed head")?,
                })
            })
            .transpose()?;
        (public, sign)
    };
    send(
        socket,
        Wire::Key {
            public: Box::new(public),
        },
    )
    .await?;
    if let Some(divergence) = divergence {
        send(socket, divergence).await?;
        return Ok(());
    }
    loop {
        let next = position
            .map(|(sequence, _)| sequence.checked_add(1).context("Audit sequence exhausted"))
            .transpose()?
            .unwrap_or(0);
        let message = {
            let mut conn = store.read()?;
            let tx = conn.transaction()?;
            if let Some((event, digest)) = tx
                .query_row(
                    "SELECT canonical,digest FROM audit_events WHERE sequence=?1",
                    [next.to_be_bytes()],
                    |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?
            {
                position = Some((
                    next,
                    digest
                        .try_into()
                        .ok()
                        .context("Invalid stored audit digest")?,
                ));
                Wire::Record {
                    event,
                    checkpoint: covering_checkpoint(&tx, next)?,
                }
            } else {
                let (sequence, digest) = audit::head(&tx)?.context("Missing audit head")?;
                ensure!(
                    position == Some((sequence, digest)),
                    "Audit log changed during streaming"
                );
                Wire::Head(covering_checkpoint(&tx, sequence)?.context("Missing signed head")?)
            }
        };
        let idle = matches!(message, Wire::Head(_));
        send(socket, message).await?;
        if idle {
            // Application-level head frames provide liveness. The WebSocket also
            // responds to transport ping frames from a conforming client.
            tokio::select! {
                _ = sleep(Duration::from_secs(2)) => {}
                received = socket.next() => match received {
                    None | Some(Ok(Message::Close(_))) => return Ok(()),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                        timeout(TIMEOUT, socket.flush()).await??;
                    }
                    _ => anyhow::bail!("Unexpected witness stream message"),
                },
            }
        }
    }
}

async fn send<T>(socket: &mut WebSocketStream<T>, message: Wire) -> Result<()>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    timeout(
        TIMEOUT,
        socket.send(Message::Binary(message.canonical()?.into())),
    )
    .await??;
    Ok(())
}

fn stored_digest(conn: &rusqlite::Connection, sequence: u64) -> Result<Option<Digest>> {
    let result: Option<Vec<u8>> = conn
        .query_row(
            "SELECT digest FROM audit_events WHERE sequence=?1",
            [sequence.to_be_bytes()],
            |row| row.get(0),
        )
        .optional()?;
    result
        .map(|value| value.try_into().ok().context("Invalid stored audit digest"))
        .transpose()
}

fn covering_checkpoint(conn: &rusqlite::Connection, sequence: u64) -> Result<Option<Envelope>> {
    Ok(conn
        .query_row(
            "SELECT canonical,signature FROM audit_checkpoints WHERE sequence=?1",
            [sequence.to_be_bytes()],
            |row| {
                Ok(Envelope {
                    canonical: row.get(0)?,
                    signature: row.get(1)?,
                })
            },
        )
        .optional()?)
}
