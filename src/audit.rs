use std::{
    env,
    io::{BufWriter, Seek, SeekFrom, Write},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use muni_audit_protocol::{
    Action, CHECKPOINT_CONTEXT, Checkpoint, Digest, DocumentHash, Event, Identity,
    MANIFEST_CONTEXT, Manifest, OpenSsl, PublicKey, Resource, Signer, event_digest, hash_reader,
    key_fingerprint,
    wire::{Envelope, Wire, write_framed},
};
use rusqlite::{Connection, DatabaseName, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App, Error, Web, block, file_body,
    model::{Account, Document},
    public::Site,
    store::{self, Operation},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Signed {
    canonical: String,
    signature: String,
}

impl Signed {
    pub(crate) fn new(signer: &Signer, context: &str, canonical: Vec<u8>) -> Result<Self> {
        Ok(Self::from_binary(
            &canonical,
            &signer.sign(context, &canonical)?,
        ))
    }

    pub(crate) fn from_binary(canonical: &[u8], signature: &[u8]) -> Self {
        Self {
            canonical: URL_SAFE_NO_PAD.encode(canonical),
            signature: URL_SAFE_NO_PAD.encode(signature),
        }
    }

    pub(crate) fn binary(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        Ok((
            URL_SAFE_NO_PAD.decode(&self.canonical)?,
            URL_SAFE_NO_PAD.decode(&self.signature)?,
        ))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Batch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_key: Option<String>,
    records: Vec<String>,
    pub(crate) checkpoint: Signed,
    manifests: Vec<Signed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) payload: Option<Signed>,
}

pub fn provider() -> OpenSsl {
    OpenSsl::new(
        env::var_os("MUNI_OPENSSL").map_or_else(|| PathBuf::from("openssl"), PathBuf::from),
    )
}

pub fn configured_signer() -> Result<Option<Signer>> {
    env::var_os("MUNI_SIGNING_KEY")
        .map(|path| provider().signer(&PathBuf::from(path)))
        .transpose()
}

pub fn identity(conn: &Connection) -> Result<Option<(Identity, PublicKey)>> {
    let row = conn
        .query_row(
            "SELECT municipality,chain,key_id,public_key FROM audit_identity WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(municipality, chain, key, public)| {
        let public: PublicKey = fixed(public)?;
        let identity = Identity {
            municipality: Uuid::from_slice(&municipality)?,
            chain: Uuid::from_slice(&chain)?,
            key: fixed(key)?,
        };
        ensure!(
            key_fingerprint(&public)? == identity.key,
            "Stored audit key fingerprint mismatch"
        );
        Ok((identity, public))
    })
    .transpose()
}

fn fixed<const N: usize>(value: Vec<u8>) -> Result<[u8; N]> {
    value
        .try_into()
        .ok()
        .context("Invalid stored audit value length")
}

pub fn head(conn: &Connection) -> Result<Option<(u64, Digest)>> {
    let row = conn
        .query_row(
            "SELECT sequence,digest FROM audit_events ORDER BY sequence DESC LIMIT 1",
            [],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?;
    row.map(|(sequence, digest)| Ok((u64::from_be_bytes(fixed(sequence)?), fixed(digest)?)))
        .transpose()
}

pub fn genesis(signer: &Signer, municipality: Uuid, time: &str) -> Result<Batch> {
    let identity = Identity {
        municipality,
        chain: Uuid::new_v4(),
        key: key_fingerprint(signer.public_key())?,
    };
    let record = Event {
        identity,
        sequence: 0,
        previous: [0; 64],
        id: Uuid::new_v4(),
        utc_millis: timestamp(time)?,
        employee: None,
        action: Action::Genesis,
    };
    let (canonical, hash) = encode_event(&record)?;
    Ok(Batch {
        initial_key: Some(URL_SAFE_NO_PAD.encode(signer.public_key())),
        records: vec![canonical],
        checkpoint: sign_checkpoint(signer, &record, hash)?,
        manifests: Vec::new(),
        payload: None,
    })
}

fn timestamp(time: &str) -> Result<u64> {
    Ok(u64::try_from(
        chrono::DateTime::parse_from_rfc3339(time)?.timestamp_millis(),
    )?)
}

fn encode_event(event: &Event) -> Result<(String, Digest)> {
    let canonical = event.canonical()?;
    Ok((URL_SAFE_NO_PAD.encode(&canonical), event_digest(&canonical)))
}

fn sign_checkpoint(signer: &Signer, event: &Event, digest: Digest) -> Result<Signed> {
    let checkpoint = Checkpoint {
        identity: event.identity.clone(),
        sequence: event.sequence,
        event: digest,
        utc_millis: event.utc_millis,
    };
    Signed::new(signer, CHECKPOINT_CONTEXT, checkpoint.canonical()?)
}

fn resource(kind: &str) -> Option<Resource> {
    Some(match kind {
        "settings" | "emergency" => Resource::Settings,
        "page" => Resource::Page,
        "document" => Resource::Document,
        "record" => Resource::Record,
        "ordinance_item" => Resource::OrdinanceItem,
        "virtual_host" => Resource::VirtualHost,
        _ => return None,
    })
}

fn public_changes(changes: &[Operation]) -> impl Iterator<Item = (Resource, &str, Option<&Value>)> {
    changes.iter().filter_map(|op| match op {
        Operation::Put { kind, id, value } => Some((resource(kind)?, id.as_str(), Some(value))),
        Operation::Delete { kind, id } => Some((resource(kind)?, id.as_str(), None)),
        Operation::Asset { .. } => None,
    })
}

pub fn captures_site(entry: &store::Event) -> bool {
    public_changes(&entry.changes).next().is_some()
        || entry
            .audit
            .as_ref()
            .is_some_and(|batch| batch.initial_key.is_some())
}

fn document_hash(conn: &Connection, value: &Value) -> Result<(String, DocumentHash)> {
    let doc: Document = serde_json::from_value(value.clone())?;
    let (rowid, mime): (i64, String) = conn.query_row(
        "SELECT rowid,mime FROM assets WHERE digest=?1",
        [&doc.asset],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut blob = conn.blob_open(DatabaseName::Main, "assets", "data", rowid, true)?;
    let (length, digest) = hash_reader(&mut blob)?;
    Ok((mime, DocumentHash { length, digest }))
}

fn target_id(resource: Resource, id: &str) -> Result<Uuid> {
    if resource == Resource::Settings && id == "site" {
        Ok(Uuid::nil())
    } else {
        Ok(Uuid::parse_str(id)?)
    }
}

fn supplemental(conn: &Connection, entry: &store::Event) -> Result<Vec<Action>> {
    let mut actions = crate::provenance::actions(conn, entry)?;
    if identity(conn)?.is_some() {
        crate::traffic::actions(entry, &mut actions)?;
    }
    Ok(actions)
}

pub fn prepare(conn: &Connection, entry: &mut store::Event, signer: Option<&Signer>) -> Result<()> {
    let editorial = supplemental(conn, entry)?;
    if public_changes(&entry.changes).next().is_none() && editorial.is_empty() {
        return Ok(());
    }
    let Some((identity, public)) = identity(conn)? else {
        ensure!(
            editorial.is_empty(),
            "Editorial provenance requires public signing"
        );
        return Ok(());
    };
    let signer = signer.context("A signing key is required to publish on this installation")?;
    ensure!(
        signer.public_key() == &public,
        "The configured key does not match the municipal audit identity"
    );
    let (mut sequence, mut previous) =
        head(conn)?.context("The audit ledger is missing genesis")?;
    let employee = if editorial
        .iter()
        .any(|a| matches!(a, Action::DailyTraffic { .. }))
    {
        None
    } else if let Some(account) = store::object(conn, "account", &entry.actor)? {
        let mut value: Account = account.decode("account")?;
        if value.audit_actor.is_none() {
            value.audit_actor = Some(Uuid::new_v4());
            entry
                .changes
                .push(Operation::put("account", &entry.actor, &value)?);
        }
        value.audit_actor
    } else {
        None
    };
    let mut records = Vec::new();
    let mut manifests = Vec::new();
    let mut last = None;
    let utc_millis = timestamp(&entry.time)?;
    for action in editorial {
        let event = Event {
            identity: identity.clone(),
            sequence: sequence.checked_add(1).context("Audit sequence overflow")?,
            previous,
            id: Uuid::new_v4(),
            utc_millis,
            employee,
            action,
        };
        let (canonical, digest) = encode_event(&event)?;
        (sequence, previous) = (event.sequence, digest);
        records.push(canonical);
        last = Some(event);
    }
    for (resource, id, value) in public_changes(&entry.changes) {
        let target = target_id(resource, id)?;
        let document = value
            .filter(|_| resource == Resource::Document)
            .map(|value| document_hash(conn, value))
            .transpose()?;
        let event = Event {
            identity: identity.clone(),
            sequence: sequence.checked_add(1).context("Audit sequence overflow")?,
            previous,
            id: Uuid::new_v4(),
            utc_millis,
            employee,
            action: match value {
                Some(_) => Action::Publish {
                    resource,
                    target,
                    document: document.as_ref().map(|(_, hash)| hash.clone()),
                },
                None => Action::Remove { resource, target },
            },
        };
        let (canonical, digest) = encode_event(&event)?;
        if let Some((media_type, bytes)) = document {
            let manifest = Manifest {
                identity: identity.clone(),
                document: target,
                version: event.id,
                media_type,
                bytes,
                sequence: event.sequence,
                event: digest,
            };
            manifests.push(Signed::new(
                signer,
                MANIFEST_CONTEXT,
                manifest.canonical()?,
            )?);
        }
        (sequence, previous) = (event.sequence, digest);
        records.push(canonical);
        last = Some(event);
    }
    let event = last.context("Expected a witnessed change")?;
    let checkpoint = sign_checkpoint(signer, &event, previous)?;
    let (canonical, signature) = checkpoint.binary()?;
    Wire::Record {
        event: event.canonical()?,
        checkpoint: Some(Envelope {
            canonical,
            signature,
        }),
    }
    .canonical()?;
    entry.audit = Some(Batch {
        initial_key: None,
        records,
        manifests,
        payload: None,
        checkpoint,
    });
    Ok(())
}

pub fn apply(conn: &Connection, entry: &store::Event) -> Result<()> {
    let mut changes = public_changes(&entry.changes).peekable();
    let mut editorial = supplemental(conn, entry)?.into_iter().peekable();
    let known = identity(conn)?;
    let Some(batch) = &entry.audit else {
        ensure!(
            editorial.peek().is_none() && (known.is_none() || changes.peek().is_none()),
            "An unsigned change cannot extend the audit ledger"
        );
        return Ok(());
    };
    let (identity, public, bootstrap) = match (known, &batch.initial_key) {
        (Some((identity, public)), None) => (identity, public, false),
        (None, Some(public)) => {
            ensure!(
                batch.records.len() == 1 && changes.peek().is_none() && editorial.peek().is_none(),
                "Invalid audit bootstrap"
            );
            let public = fixed(URL_SAFE_NO_PAD.decode(public)?)?;
            let first = Event::parse(&URL_SAFE_NO_PAD.decode(&batch.records[0])?)?;
            ensure!(
                first.identity.key == key_fingerprint(&public)?,
                "Unexpected audit genesis key"
            );
            conn.execute(
                "INSERT INTO audit_identity VALUES (1,?1,?2,?3,?4)",
                params![
                    first.identity.municipality.as_bytes(),
                    first.identity.chain.as_bytes(),
                    first.identity.key,
                    public,
                ],
            )?;
            (first.identity, public, true)
        }
        _ => anyhow::bail!("A different audit history cannot replace the installed identity"),
    };
    let provider = provider();
    let mut prior = head(conn)?;
    let mut manifests = batch.manifests.iter();
    for canonical in &batch.records {
        let canonical = URL_SAFE_NO_PAD.decode(canonical)?;
        let event = Event::parse(&canonical)?;
        event.check_next(&identity, prior)?;
        ensure!(
            event.utc_millis == timestamp(&entry.time)?,
            "Unexpected audit publication time"
        );
        let digest = event_digest(&canonical);
        let sequence = event.sequence.to_be_bytes();
        conn.execute(
            "INSERT INTO audit_events VALUES (?1,?2,?3,?4,?5)",
            params![sequence, event.id.as_bytes(), canonical, digest, entry.seq],
        )?;
        prior = Some((event.sequence, digest));
        if bootstrap {
            continue;
        }
        if let Some(action) = editorial.next() {
            ensure!(
                event.action == action,
                "Audit event differs from its journal entry"
            );
            continue;
        }
        let (resource, id, value) = changes
            .next()
            .context("Audit has an unexpected public change")?;
        let target = target_id(resource, id)?;
        let document = value
            .filter(|_| resource == Resource::Document)
            .map(|value| document_hash(conn, value))
            .transpose()?;
        let expected = if value.is_some() {
            Action::Publish {
                resource,
                target,
                document: document.as_ref().map(|(_, hash)| hash.clone()),
            }
        } else {
            Action::Remove { resource, target }
        };
        ensure!(
            expected == event.action,
            "Audit event differs from its public mutation"
        );
        if let Some((media_type, bytes)) = document {
            let (canonical, signature) = manifests
                .next()
                .context("Missing signed document manifest")?
                .binary()?;
            let manifest = Manifest::parse(&canonical)?;
            ensure!(
                manifest
                    == (Manifest {
                        identity: identity.clone(),
                        document: target,
                        version: event.id,
                        media_type,
                        bytes,
                        sequence: event.sequence,
                        event: digest,
                    }),
                "Manifest differs from its public mutation"
            );
            provider.verify(&public, MANIFEST_CONTEXT, &canonical, &signature)?;
            conn.execute(
                "INSERT INTO audit_manifests VALUES (?1,?2,?3,?4,?5)",
                params![sequence, id, entry.seq, canonical, signature],
            )?;
        }
    }
    ensure!(
        changes.next().is_none()
            && editorial.next().is_none()
            && manifests.next().is_none()
            && !batch.records.is_empty(),
        "Incomplete audit publication batch"
    );
    let (sequence, digest) = prior.context("Missing audit events")?;
    let (canonical, signature) = batch.checkpoint.binary()?;
    let checkpoint = Checkpoint::parse(&canonical)?;
    ensure!(
        checkpoint.identity == identity
            && checkpoint.sequence == sequence
            && checkpoint.event == digest
            && checkpoint.utc_millis == timestamp(&entry.time)?,
        "Audit checkpoint does not cover this batch"
    );
    provider.verify(&public, CHECKPOINT_CONTEXT, &canonical, &signature)?;
    conn.execute(
        "INSERT INTO audit_checkpoints VALUES (?1,?2,?3)",
        params![sequence.to_be_bytes(), canonical, signature],
    )?;
    Ok(())
}

pub fn router() -> Router<App> {
    Router::new()
        .route("/audit/head", get(public_head))
        .route("/audit/export", get(export_history))
        .route("/audit/stream", get(crate::audit_stream::upgrade))
        .route("/audit/genesis", get(public_genesis))
        .route("/audit/events/{sequence}", get(public_event))
        .route("/audit/checkpoints/{sequence}", get(public_checkpoint))
        .route("/documents/{id}/verification", get(document_proof))
        .route(
            "/documents/{id}/verification/{artifact}",
            get(document_artifact),
        )
}

fn key_view(identity: &Identity, key: &PublicKey) -> Value {
    json!({
        "version": 1, "municipality": identity.municipality, "chain": identity.chain,
        "hash_algorithm": "SHA3-512", "signature_algorithm": "ML-DSA-87",
        "key_id": hex::encode(identity.key), "public_key": URL_SAFE_NO_PAD.encode(key),
    })
}

fn checkpoint(conn: &Connection, sequence: &[u8; 8]) -> Result<Option<Signed>> {
    Ok(conn
        .query_row(
            "SELECT canonical,signature FROM audit_checkpoints WHERE sequence=?1",
            [sequence],
            |row| {
                let canonical: Vec<u8> = row.get(0)?;
                let signature: Vec<u8> = row.get(1)?;
                Ok(Signed::from_binary(&canonical, &signature))
            },
        )
        .optional()?)
}

fn event(conn: &Connection, sequence: u64) -> Result<Option<Value>> {
    Ok(conn
        .query_row(
            "SELECT canonical,digest FROM audit_events WHERE sequence=?1",
            [sequence.to_be_bytes()],
            |row| {
                let canonical: Vec<u8> = row.get(0)?;
                let digest: Vec<u8> = row.get(1)?;
                Ok(json!({ "sequence": sequence.to_string(),
                "canonical": URL_SAFE_NO_PAD.encode(canonical), "digest": hex::encode(digest) }))
            },
        )
        .optional()?)
}

async fn public_head(State(app): State<App>) -> Web<Json<Value>> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let (identity, key) =
        identity(&tx)?.ok_or_else(|| Error::missing("Public signing is not configured"))?;
    let (sequence, digest) = head(&tx)?.context("Missing audit head")?;
    Ok(Json(json!({
        "identity": key_view(&identity, &key), "sequence": sequence.to_string(), "digest": hex::encode(digest),
        "checkpoint": checkpoint(&tx, &sequence.to_be_bytes())?,
    })))
}

async fn public_genesis(State(app): State<App>) -> Web<Json<Value>> {
    public_event(State(app), Path(0)).await
}

async fn public_event(State(app): State<App>, Path(sequence): Path<u64>) -> Web<Json<Value>> {
    let result = event(&app.store.read()?, sequence)?
        .ok_or_else(|| Error::missing("Audit event not found"))?;
    Ok(Json(result))
}

async fn public_checkpoint(State(app): State<App>, Path(sequence): Path<u64>) -> Web<Json<Signed>> {
    let result = checkpoint(&app.store.read()?, &sequence.to_be_bytes())?
        .ok_or_else(|| Error::missing("Audit checkpoint not found"))?;
    Ok(Json(result))
}

async fn document_proof(State(app): State<App>, Path(id): Path<String>) -> Web<Json<Value>> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    Ok(Json(visible_proof(&tx, &id)?))
}

async fn document_artifact(
    State(app): State<App>,
    Path((id, artifact)): Path<(String, String)>,
) -> Web<Response> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let proof = visible_proof(&tx, &id)?;
    let (path, mime) = match artifact.as_str() {
        "manifest.cbor" => ("/manifest/canonical", "application/cbor"),
        "manifest.sig" => ("/manifest/signature", "application/octet-stream"),
        "public-key.bin" => ("/identity/public_key", "application/octet-stream"),
        _ => return Err(Error::missing("Verification artifact not found")),
    };
    let encoded = proof
        .pointer(path)
        .and_then(Value::as_str)
        .context("Missing verification artifact")?;
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(anyhow::Error::from)?;
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

fn visible_proof(conn: &Connection, id: &str) -> Web<Value> {
    let site = Site::load(conn)?;
    let object =
        store::object(conn, "document", id)?.ok_or_else(|| Error::missing("Document not found"))?;
    let revision = object.revision;
    if !site.visible_doc(&object.decode("document")?) {
        return Err(Error::missing("Document not found"));
    }
    proof(conn, id, revision)?
        .ok_or_else(|| Error::missing("This version does not have a signed manifest"))
}

pub fn proof(conn: &Connection, id: &str, revision: i64) -> Result<Option<Value>> {
    let artifacts: Option<(Vec<u8>, Vec<u8>, Vec<u8>)> = conn.query_row(
        "SELECT sequence,canonical,signature FROM audit_manifests WHERE document=?1 AND revision=?2",
        params![id, revision], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let Some((sequence, canonical, signature)) = artifacts else {
        return Ok(None);
    };
    let (identity, key) = identity(conn)?.context("Missing audit identity for document proof")?;
    let manifest = Manifest::parse(&canonical)?;
    let sequence = u64::from_be_bytes(fixed(sequence)?);
    let coverage: Vec<u8> = conn.query_row(
        "SELECT sequence FROM audit_checkpoints WHERE sequence >= ?1 ORDER BY sequence LIMIT 1",
        [sequence.to_be_bytes()],
        |row| row.get(0),
    )?;
    let coverage = fixed(coverage)?;
    Ok(Some(json!({
        "sha3_512":hex::encode(manifest.bytes.digest),
        "identity": key_view(&identity, &key), "manifest": Signed::from_binary(&canonical, &signature),
        "event": event(conn, sequence)?, "checkpoint_sequence": u64::from_be_bytes(coverage).to_string(),
        "checkpoint": checkpoint(conn, &coverage)?,
    })))
}

async fn export_history(State(app): State<App>) -> Web<Response> {
    if identity(&app.store.read()?)?.is_none() {
        return Err(Error::missing("Public signing is not configured"));
    }
    let file = block(move || {
        let mut conn = app.store.read()?;
        let tx = conn.transaction()?;
        let (_, public) = identity(&tx)?.context("Missing audit identity")?;
        let mut file = tempfile::tempfile()?;
        let mut output = BufWriter::new(&mut file);
        write_framed(
            &mut output,
            &Wire::Key {
                public: Box::new(public),
            },
        )?;
        let mut query = tx.prepare(
            "SELECT e.canonical,c.canonical,c.signature FROM audit_events e
             LEFT JOIN audit_checkpoints c USING(sequence) ORDER BY e.sequence",
        )?;
        let mut rows = query.query([])?;
        let mut checkpoint = None;
        while let Some(row) = rows.next()? {
            checkpoint = row
                .get::<_, Option<Vec<u8>>>(1)?
                .map(|canonical| -> Result<Envelope> {
                    Ok(Envelope {
                        canonical,
                        signature: row.get(2)?,
                    })
                })
                .transpose()?;
            write_framed(
                &mut output,
                &Wire::Record {
                    event: row.get(0)?,
                    checkpoint: checkpoint.clone(),
                },
            )?;
        }
        write_framed(
            &mut output,
            &Wire::Head(checkpoint.context("Missing signed audit head")?),
        )?;
        output.flush()?;
        drop(output);
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    })
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=municipal-audit.munaudit",
            ),
        ],
        file_body(file)?,
    )
        .into_response())
}
