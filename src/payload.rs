use std::io::{self, Write};

use axum::body::Body;
use tokio::sync::{mpsc, oneshot};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use muni_audit_protocol::{HashWriter, PAYLOAD_CONTEXT, Signer, SitePayload, hash_reader};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    App, Error, HttpChunks, Web,
    audit::{self, Batch, Signed},
    block, exports, file_body, model, store,
};

pub fn router() -> Router<App> {
    Router::new()
        .route("/audit/payloads/{sequence}/manifest", get(manifest))
        .route("/audit/payloads/{sequence}/removals", get(removals))
        .route("/audit/payloads/{sequence}/site.json", get(metadata))
        .route("/audit/payloads/{sequence}/assets/{digest}", get(asset))
}

pub fn apply(conn: &Connection, batch: &mut Batch, signer: Option<&Signer>) -> Result<()> {
    if batch.payload.is_none() && signer.is_none() {
        // A sender from before payload witnessing can still replicate its audit records.
        let previously_captured: bool =
            conn.query_row("SELECT EXISTS(SELECT 1 FROM audit_payloads)", [], |row| {
                row.get(0)
            })?;
        ensure!(
            !previously_captured,
            "Replication payload ledger cannot lose signed coverage"
        );
        return Ok(());
    }
    let (checkpoint, _) = batch.checkpoint.binary()?;
    let sequence = muni_audit_protocol::Checkpoint::parse(&checkpoint)?
        .sequence
        .to_be_bytes();
    conn.execute(
        "INSERT INTO audit_payloads(sequence) VALUES (?1)",
        [sequence],
    )?;

    let mut output = HashWriter::new(Chunks {
        conn,
        sequence,
        ordinal: 0,
        data: Vec::new(),
    });
    exports::write_site(conn, &mut output, exports::SiteExport::Witness(&sequence))?;
    output.flush()?;
    let (_, metadata) = output.finish();
    let payload = SitePayload::from_checkpoint(&checkpoint, metadata)?;
    let canonical = payload.canonical()?;
    let mut received = None;
    let signed: &Signed = match signer {
        Some(signer) => received.insert(Signed::new(signer, PAYLOAD_CONTEXT, canonical.clone())?),
        None => batch.payload.as_ref().context("Missing signed payload")?,
    };
    let (encoded, signature) = signed.binary()?;
    ensure!(
        encoded == canonical,
        "Replicated contents disagree with the signed site payload"
    );
    if signer.is_none() {
        let (_, key) = audit::identity(conn)?.context("Missing pinned payload identity")?;
        audit::provider().verify(&key, PAYLOAD_CONTEXT, &encoded, &signature)?;
    }
    conn.execute(
        "UPDATE audit_payloads SET canonical=?2, signature=?3 WHERE sequence=?1",
        params![sequence, encoded, signature],
    )?;
    // A publication that removes a collection item revokes future delivery of
    // snapshots containing that item, including access to their asset URLs.
    conn.execute(
        "INSERT INTO audit_payload_removals(sequence,kind,id)
         SELECT ?1,kind,id FROM (
             SELECT kind,id FROM audit_payload_dependencies
             WHERE sequence=(SELECT MAX(sequence) FROM audit_payloads WHERE sequence<?1)
             EXCEPT
             SELECT kind,id FROM audit_payload_dependencies WHERE sequence=?1
         )",
        [sequence],
    )?;
    conn.execute(
        "UPDATE audit_payloads SET withdrawn=1 WHERE withdrawn=0 AND sequence IN (
            SELECT history.sequence FROM audit_payload_removals AS removed
            JOIN audit_payload_dependencies AS history USING(kind,id)
            WHERE removed.sequence=?1
         )",
        [sequence],
    )?;
    if let Some(signed) = received {
        batch.payload = Some(signed);
    }
    Ok(())
}

pub fn reference(conn: &Connection, sequence: &[u8; 8], kind: &str, id: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO audit_payload_dependencies VALUES (?1,?2,?3)",
        params![sequence, kind, id],
    )?;
    Ok(())
}

pub fn reference_asset(
    conn: &Connection,
    sequence: &[u8; 8],
    digest: &str,
    mime: String,
) -> Result<Value> {
    let cached: Option<(i64, Vec<u8>)> = conn
        .query_row(
            "SELECT length,sha3 FROM audit_payload_assets WHERE digest=?1",
            [digest],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (length, sha3) = if let Some(cached) = cached {
        cached
    } else {
        let (length, sha3) = store::hash_asset(conn, digest)?;
        let length = i64::try_from(length)?;
        conn.execute(
            "INSERT INTO audit_payload_assets VALUES (?1,?2,?3)",
            params![digest, length, sha3],
        )?;
        (length, sha3.to_vec())
    };
    conn.execute(
        "INSERT INTO audit_payload_asset_refs VALUES (?1,?2)",
        params![sequence, digest],
    )?;
    Ok(json!({"mime":mime,"length":length,"sha3_512":hex::encode(sha3)}))
}

struct Chunks<'a> {
    conn: &'a Connection,
    sequence: [u8; 8],
    ordinal: i64,
    data: Vec<u8>,
}

impl Chunks<'_> {
    fn persist(&mut self) -> Result<()> {
        if self.data.is_empty() {
            return Ok(());
        }
        let (_, digest) = hash_reader(&mut &self.data[..])?;
        self.conn.execute(
            "INSERT OR IGNORE INTO audit_payload_chunks VALUES (?1,?2)",
            params![digest, self.data],
        )?;
        self.conn.execute(
            "INSERT INTO audit_payload_parts VALUES (?1,?2,?3)",
            params![self.sequence, self.ordinal, digest],
        )?;
        self.ordinal = self
            .ordinal
            .checked_add(1)
            .context("Payload chunk ordinal overflow")?;
        self.data.clear();
        Ok(())
    }
}

impl Write for Chunks<'_> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        // Chunk size bounds per-write SQLite memory and sets the deduplication
        // granularity. A single payload can span any number of chunks.
        const CHUNK_BYTES: usize = 64 * 1024;
        let count = input.len().min(CHUNK_BYTES - self.data.len());
        self.data.try_reserve(count).map_err(io::Error::other)?;
        self.data.extend_from_slice(&input[..count]);
        if self.data.len() == CHUNK_BYTES {
            self.flush()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.persist().map_err(io::Error::other)
    }
}

fn available(conn: &Connection, sequence: u64) -> Web<Signed> {
    let row: Option<(Vec<u8>, Vec<u8>, bool)> = conn
        .query_row(
            "SELECT canonical,signature,withdrawn FROM audit_payloads WHERE sequence=?1",
            [sequence.to_be_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    let (canonical, signature, withdrawn) =
        row.ok_or_else(|| Error::missing("No captured site payload at this checkpoint"))?;
    if withdrawn {
        return Err(Error(
            StatusCode::GONE,
            "Site payload contains removed public material".into(),
        ));
    }
    Ok(Signed::from_binary(&canonical, &signature))
}

async fn manifest(State(app): State<App>, Path(sequence): Path<u64>) -> Web<Json<Signed>> {
    Ok(Json(available(&app.store.read()?, sequence)?))
}

async fn removals(State(app): State<App>, Path(sequence): Path<u64>) -> Web<Response> {
    let check = app.store.read()?;
    match available(&check, sequence) {
        Err(Error(StatusCode::GONE, _)) => {}
        Err(error) => return Err(error),
        Ok(_) => return Err(Error::missing("This site payload is available")),
    }
    drop(check);
    let file = block(move || {
        let conn = app.store.read()?;
        let mut query = conn.prepare(
            "SELECT history.kind,history.id FROM audit_payload_dependencies AS history
             WHERE history.sequence=?1 AND EXISTS (
                SELECT 1 FROM audit_payload_removals AS removal
                WHERE removal.kind=history.kind AND removal.id=history.id AND removal.sequence>?1
             ) ORDER BY history.kind,history.id",
        )?;
        let mut rows = query.query([sequence.to_be_bytes()])?;
        let file = tempfile::tempfile()?;
        let mut output = io::BufWriter::new(file);
        while let Some(row) = rows.next()? {
            let kind = row.get_ref(0)?.as_str()?;
            let id = row.get_ref(1)?.as_str()?;
            if matches!(kind, "document" | "ordinance_item" | "record") && model::identifier(id) {
                serde_json::to_writer(&mut output, &json!({ "kind": kind, "id": id }))?;
                output.write_all(b"\n")?;
            }
        }
        Ok(output.into_inner()?)
    })
    .await?;
    Ok((
        [(header::CONTENT_TYPE, "application/x-ndjson")],
        file_body(file)?,
    )
        .into_response())
}

async fn metadata(State(app): State<App>, Path(sequence): Path<u64>) -> Web<Response> {
    download(app, sequence, None).await
}

async fn asset(
    State(app): State<App>,
    Path((sequence, digest)): Path<(u64, String)>,
) -> Web<Response> {
    if !model::asset_digest(&digest) {
        return Err(Error::missing("Unknown payload asset"));
    }
    download(app, sequence, Some(digest)).await
}

async fn download(app: App, sequence: u64, digest: Option<String>) -> Web<Response> {
    let (ready, started) = oneshot::channel();
    // One queued chunk lets HTTP backpressure reach the SQLite reader.
    let (sender, receiver) = mpsc::channel(1);
    tokio::task::spawn_blocking(move || {
        let send = || -> Result<()> {
            let mut conn = app.store.read()?;
            let tx = conn.transaction()?;
            let info = (|| -> Web<_> {
                let proof = available(&tx, sequence)?;
                let (canonical, _) = proof.binary()?;
                let snapshot = SitePayload::parse(&canonical)?;
                let (mime, length) = if let Some(digest) = &digest {
                    let (length, present): (u64, bool) = tx.query_row(
                        "SELECT a.length,EXISTS(SELECT 1 FROM assets WHERE assets.digest=r.digest)
                         FROM audit_payload_asset_refs r JOIN audit_payload_assets a USING(digest)
                         WHERE r.sequence=?1 AND r.digest=?2",
                        params![sequence.to_be_bytes(), digest], |row| Ok((row.get(0)?, row.get(1)?)),
                    ).optional().map_err(anyhow::Error::from)?.ok_or_else(|| Error::missing("Unknown payload asset"))?;
                    if !present {
                        return Err(Error(
                            StatusCode::GONE,
                            "Witnessed original is no longer retained".into(),
                        ));
                    }
                    ("application/octet-stream", length)
                } else {
                    ("application/json", snapshot.metadata.length)
                };
                Ok((mime, length))
            })();
            let ok = info.is_ok();
            if ready.send(info).is_err() || !ok {
                return Ok(());
            }
            let mut output = HttpChunks(&sender);
            if let Some(digest) = digest {
                store::copy_asset_from(&tx, &digest, &mut output)?;
            } else {
                let mut query = tx.prepare(
                    "SELECT c.data FROM audit_payload_parts p JOIN audit_payload_chunks c USING(digest)
                     WHERE p.sequence=?1 ORDER BY p.ordinal",
                )?;
                let mut chunks = query.query([sequence.to_be_bytes()])?;
                while let Some(row) = chunks.next()? {
                    output.write_all(row.get_ref(0)?.as_blob()?)?;
                }
            }
            Ok(())
        };
        if let Err(error) = send() {
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::BrokenPipe)
            {
                return;
            }
            tracing::error!(%error, "Stream witnessed payload");
            let _ = sender.blocking_send(Err(io::Error::other("Read witness payload")));
        }
    });
    let (mime, length) = started.await.map_err(anyhow::Error::from)??;
    let stream = futures_util::stream::unfold(receiver, |mut rx| async {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    Ok((
        [
            (header::CONTENT_TYPE, mime.to_owned()),
            (header::CONTENT_LENGTH, length.to_string()),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}
