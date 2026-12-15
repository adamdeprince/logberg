use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufReader, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    write::EncoderWriter,
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use muni_audit_protocol::{
    DocumentHash, Event, HashWriter, PAYLOAD_CONTEXT, SitePayload, hash_reader, wire::MAX_FRAME,
};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::Value;

use crate::{Log, openssl};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS payload_history (
    sequence BLOB PRIMARY KEY REFERENCES checkpoints(sequence),
    state TEXT NOT NULL CHECK (state IN ('stored','absent','withdrawn')),
    canonical BLOB,
    signature BLOB
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS payload_warnings (
    sequence BLOB NOT NULL REFERENCES checkpoints(sequence),
    http_status INTEGER NOT NULL CHECK (http_status IN (404,410)),
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    PRIMARY KEY (sequence, http_status, kind, id)
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS payload_scan (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    sequence BLOB NOT NULL REFERENCES checkpoints(sequence)
) STRICT;
";

#[derive(Deserialize)]
struct Signed {
    canonical: String,
    signature: String,
}

#[derive(Deserialize)]
struct RemovedItem {
    kind: String,
    id: uuid::Uuid,
}

struct Gap {
    status: u16,
    kind: &'static str,
    id: String,
}

enum Download {
    Stored(Vec<u8>, Vec<u8>),
    Unavailable(Gap),
}

#[derive(Deserialize)]
struct Index {
    assets: BTreeMap<String, Asset>,
}

#[derive(Deserialize)]
struct Asset {
    mime: String,
    length: u64,
    sha3_512: String,
}

impl Asset {
    fn fingerprint(&self) -> Result<DocumentHash> {
        Ok(DocumentHash {
            length: self.length,
            digest: hex::decode(&self.sha3_512)?
                .try_into()
                .ok()
                .context("Invalid signed asset fingerprint")?,
        })
    }
}

pub struct Response {
    pub status: u16,
    pub body: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
}

pub fn directory(database: &Path) -> PathBuf {
    let mut path = database.as_os_str().to_owned();
    path.push(".payloads");
    path.into()
}

fn prepare_directory(path: &Path) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => File::open(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?
        .sync_all()?,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    ensure!(path.is_dir(), "Witness payload storage must be a directory");
    Ok(())
}

pub struct Client {
    http: reqwest::Client,
    origin: url::Url,
}

impl Client {
    pub fn new(endpoint: &str) -> Result<Self> {
        let mut origin = url::Url::parse(endpoint)?;
        let is_loopback = origin.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        });
        ensure!(
            origin.username().is_empty()
                && origin.password().is_none()
                && origin.fragment().is_none(),
            "Use a public witness URL without credentials"
        );
        let scheme = match origin.scheme() {
            "wss" => "https",
            "ws" if is_loopback => "http",
            _ => anyhow::bail!("Use wss:// or a numeric loopback witness address"),
        };
        origin
            .set_scheme(scheme)
            .map_err(|()| anyhow::anyhow!("Invalid payload origin"))?;
        origin.set_path("/");
        origin.set_query(None);
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(crate::tls_config()?)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http, origin })
    }

    pub async fn sync(&self, log: &Log, directory: &Path) -> Result<()> {
        self.sync_with_warnings(log, directory, |_| {}).await
    }

    pub async fn sync_with_warnings(
        &self,
        log: &Log,
        directory: &Path,
        warn: impl FnMut(Value),
    ) -> Result<()> {
        collect_with_warnings(
            log,
            directory,
            |path| async move {
                let response = self.http.get(self.origin.join(&path)?).send().await?;
                Ok(Response {
                    status: response.status().as_u16(),
                    body: Box::pin(response.bytes_stream().map_err(anyhow::Error::from)),
                })
            },
            warn,
        )
        .await
    }
}

pub async fn collect<F, Fut>(log: &Log, directory: &Path, fetch: F) -> Result<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    collect_with_warnings(log, directory, fetch, |_| {}).await
}

pub async fn collect_with_warnings<F, Fut>(
    log: &Log,
    directory: &Path,
    mut fetch: F,
    mut warn: impl FnMut(Value),
) -> Result<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    prepare_directory(directory)?;
    // Older clients tracked withdrawn checkpoints without emitting warnings.
    let mut legacy: Option<[u8; 8]> = None;
    while let Some(sequence) = log.conn.query_row(
        "SELECT sequence FROM payload_history WHERE state='withdrawn' AND (?1 IS NULL OR sequence>?1)
         AND NOT EXISTS (SELECT 1 FROM payload_warnings
                         WHERE payload_warnings.sequence=payload_history.sequence AND http_status=410)
         ORDER BY sequence LIMIT 1",
        [legacy], |row| row.get(0),
    ).optional()? {
        record_gone(log, sequence, "manifest", "", &mut fetch, &mut warn).await?;
        legacy = Some(sequence);
    }
    // Advance from the last attempted checkpoint, leaving transient failures
    // unrecorded so interrupted downloads are retried on the next connection.
    let start: Option<[u8; 8]> = log.conn.query_row(
        "SELECT MAX(sequence) FROM (
            SELECT MAX(sequence) AS sequence FROM payload_history
            UNION ALL SELECT sequence FROM payload_scan WHERE singleton=1
         )",
        [],
        |row| row.get(0),
    )?;
    let mut cursor = start;
    while let Some(sequence) = log.conn.query_row(
        "SELECT sequence FROM checkpoints WHERE (?1 IS NULL OR sequence>?1) ORDER BY sequence LIMIT 1",
        [cursor], |row| row.get::<_, [u8; 8]>(0),
    ).optional()? {
        let number = u64::from_be_bytes(sequence);
        if !captures_site(log, number)? {
            cursor = Some(sequence);
            continue;
        }
        let base = format!("/audit/payloads/{number}");
        let response = fetch(format!("{base}/manifest")).await?;
        let (state, envelope) = match response.status {
            404 => ("absent", None),
            410 => {
                record_gone(log, sequence, "manifest", "", &mut fetch, &mut warn).await?;
                ("withdrawn", None)
            }
            200 => {
                match collect_payload(log, directory, number, &base, response, &mut fetch, &mut warn).await? {
                    Download::Stored(canonical, signature) => ("stored", Some((canonical, signature))),
                    Download::Unavailable(gap) if gap.status == 410 => {
                        record_gone(log, sequence, gap.kind, &gap.id, &mut fetch, &mut warn).await?;
                        ("withdrawn", None)
                    }
                    Download::Unavailable(gap) => {
                        record_warning(log, sequence, gap.status, gap.kind, &gap.id, &mut warn)?;
                        anyhow::bail!("Witness snapshot {number} requests {} and received HTTP {}", gap.kind, gap.status);
                    }
                }
            }
            status => anyhow::bail!("Witness snapshot {number} manifest request returned HTTP {status}"),
        };
        let (canonical, signature) = envelope.unzip();
        let tx = log.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO payload_history VALUES (?1,?2,?3,?4)",
            params![sequence, state, canonical, signature],
        )?;
        tx.execute("DELETE FROM payload_warnings WHERE sequence=?1 AND http_status=404", [sequence])?;
        tx.commit()?;
        cursor = Some(sequence);
    }
    if let Some(sequence) = cursor.filter(|cursor| Some(*cursor) != start) {
        log.conn.execute(
            "INSERT INTO payload_scan VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET sequence=MAX(payload_scan.sequence, excluded.sequence)",
            [sequence],
        )?;
    }
    Ok(())
}

fn captures_site(log: &Log, number: u64) -> Result<bool> {
    let (canonical, _) = log.event(number)?.context("Missing checkpoint event")?;
    Ok(Event::parse(&canonical)?.action.captures_site())
}

async fn record_gone<F, Fut>(
    log: &Log,
    sequence: [u8; 8],
    kind: &str,
    id: &str,
    fetch: &mut F,
    warn: &mut impl FnMut(Value),
) -> Result<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    if kind == "asset" {
        return record_warning(log, sequence, 410, kind, id, warn);
    }
    let details = async {
        let path = format!("/audit/payloads/{}/removals", u64::from_be_bytes(sequence));
        let mut response = fetch(path).await?;
        if response.status != 200 {
            return Ok(false);
        }
        let mut found = false;
        let mut line = Vec::new();
        while let Some(chunk) = response.body.next().await {
            let chunk = chunk?;
            for part in chunk.split_inclusive(|byte| *byte == b'\n') {
                // Limit each protocol record, while accepting any number of records.
                ensure!(
                    part.len() <= MAX_FRAME - line.len(),
                    "Oversized payload removal record"
                );
                line.try_reserve(part.len())?;
                line.extend_from_slice(part);
                if part.ends_with(b"\n") {
                    let item: RemovedItem = serde_json::from_slice(&line)?;
                    ensure!(
                        matches!(item.kind.as_str(), "document" | "record" | "ordinance_item"),
                        "Unknown payload removal type"
                    );
                    record_warning(log, sequence, 410, &item.kind, &item.id.to_string(), warn)?;
                    found = true;
                    line.clear();
                }
            }
        }
        ensure!(line.is_empty(), "Incomplete payload removal record");
        anyhow::Ok(found)
    }
    .await;
    if !matches!(details, Ok(true)) {
        // A missing or invalid optional explanation must never hide the gap.
        record_warning(log, sequence, 410, kind, id, warn)?;
    }
    Ok(())
}

fn warning(log: &Log, sequence: [u8; 8], status: u16, kind: &str, id: &str) -> Value {
    serde_json::json!({
        "level": "warning",
        "event": "site_payload_unavailable",
        "chain": log.pin.chain,
        "checkpoint": u64::from_be_bytes(sequence).to_string(),
        "http_status": status,
        "kind": kind,
        "item_id": (!id.is_empty()).then_some(id),
        "message": if status == 410 {
            "The origin reports this published payload is gone. The signed audit history remains available."
        } else {
            "An expected payload file is missing. The witness will retry it."
        }
    })
}

fn record_warning(
    log: &Log,
    sequence: [u8; 8],
    status: u16,
    kind: &str,
    id: &str,
    warn: &mut impl FnMut(Value),
) -> Result<()> {
    let inserted = log.conn.execute(
        "INSERT OR IGNORE INTO payload_warnings VALUES (?1,?2,?3,?4)",
        params![sequence, status, kind, id],
    )?;
    if inserted != 0 {
        warn(warning(log, sequence, status, kind, id));
    }
    Ok(())
}

pub fn list_warnings(log: &Log, mut output: impl FnMut(Value) -> Result<()>) -> Result<()> {
    if has_warnings(&log.conn)? {
        let mut query = log.conn.prepare(
            "SELECT sequence,http_status,kind,id FROM payload_warnings ORDER BY sequence,kind,id",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            output(warning(
                log,
                row.get(0)?,
                row.get(1)?,
                row.get_ref(2)?.as_str()?,
                row.get_ref(3)?.as_str()?,
            ))?;
        }
    }
    Ok(())
}

async fn collect_payload<F, Fut>(
    log: &Log,
    directory: &Path,
    sequence: u64,
    base: &str,
    mut response: Response,
    fetch: &mut F,
    warn: &mut impl FnMut(Value),
) -> Result<Download>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    let mut bytes = Vec::new();
    while let Some(chunk) = response.body.next().await {
        let chunk = chunk?;
        ensure!(
            chunk.len() <= MAX_FRAME - bytes.len(),
            "Oversized payload manifest"
        );
        bytes.try_reserve(chunk.len())?;
        bytes.extend_from_slice(&chunk);
    }
    let envelope: Signed = serde_json::from_slice(&bytes)?;
    let canonical = URL_SAFE_NO_PAD.decode(envelope.canonical)?;
    let signature = URL_SAFE_NO_PAD.decode(envelope.signature)?;
    let snapshot = verify_manifest(log, sequence, &canonical, &signature)?;
    let metadata = directory.join(hex::encode(snapshot.metadata.digest));
    if !matches_file(&metadata, &snapshot.metadata)? {
        let response = fetch(format!("{base}/site.json")).await?;
        if matches!(response.status, 404 | 410) {
            return Ok(Download::Unavailable(Gap {
                status: response.status,
                kind: "site_metadata",
                id: String::new(),
            }));
        }
        save(directory, &metadata, &snapshot.metadata, response).await?;
    }
    let index: Index = serde_json::from_reader(BufReader::new(File::open(&metadata)?))?;
    let mut missing = None;
    for (id, asset) in index.assets {
        ensure!(
            matches!(id.len(), 64 | 128)
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "Invalid signed asset ID"
        );
        let expected = asset.fingerprint()?;
        let path = directory.join(hex::encode(expected.digest));
        if !matches_file(&path, &expected)? {
            let response = fetch(format!("{base}/assets/{id}")).await?;
            if matches!(response.status, 404 | 410) {
                record_warning(
                    log,
                    sequence.to_be_bytes(),
                    response.status,
                    "asset",
                    &id,
                    warn,
                )?;
                if missing
                    .as_ref()
                    .is_none_or(|gap: &Gap| gap.status < response.status)
                {
                    missing = Some(Gap {
                        status: response.status,
                        kind: "asset",
                        id,
                    });
                }
                continue;
            }
            save(directory, &path, &expected, response).await?;
        }
    }
    File::open(directory)?.sync_all()?;
    if let Some(gap) = missing {
        return Ok(Download::Unavailable(gap));
    }
    Ok(Download::Stored(canonical, signature))
}

fn verify_manifest(
    log: &Log,
    sequence: u64,
    canonical: &[u8],
    signature: &[u8],
) -> Result<SitePayload> {
    let checkpoint = log
        .checkpoint(sequence)?
        .context("Payload has no locally verified checkpoint")?;
    let snapshot = SitePayload::parse(canonical)?;
    ensure!(
        snapshot.sequence == sequence && snapshot.identity == log.pin,
        "Payload has an unexpected identity or sequence"
    );
    snapshot.check_checkpoint(&checkpoint.canonical)?;
    let key = log
        .key
        .as_ref()
        .context("Payload has no pinned municipal key")?;
    openssl().verify(key, PAYLOAD_CONTEXT, canonical, signature)?;
    Ok(snapshot)
}

fn matches_file(path: &Path, expected: &DocumentHash) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if file.metadata()?.len() != expected.length {
        return Ok(false);
    }
    Ok(hash_reader(&mut file)? == (expected.length, expected.digest))
}

async fn save(
    directory: &Path,
    path: &Path,
    expected: &DocumentHash,
    mut response: Response,
) -> Result<()> {
    ensure!(
        response.status == 200,
        "Witness snapshot content request returned HTTP {}",
        response.status
    );
    let file = tempfile::NamedTempFile::new_in(directory)?;
    let mut writer = HashWriter::new(file);
    let mut left = expected.length;
    while let Some(chunk) = response.body.next().await {
        let chunk = chunk?;
        left = left
            .checked_sub(u64::try_from(chunk.len())?)
            .context("Payload exceeds its signed length")?;
        writer.write_all(&chunk)?;
    }
    let (file, actual) = writer.finish();
    ensure!(
        actual == *expected,
        "Downloaded bytes differ from the signed site payload"
    );
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub fn recover(log: &Log, directory: &Path, requested: u64, destination: &Path) -> Result<u64> {
    ensure!(
        has_history(&log.conn)?,
        "Witness has no payload index. Run witnessd with --with-payload"
    );
    let head = log.verify()?.context("Witness has no verified history")?;
    ensure!(
        requested <= head.0,
        "Requested sequence is beyond the witness head"
    );
    let sequence = {
        let mut query = log.conn.prepare(
            "SELECT sequence FROM checkpoints WHERE sequence<=?1 ORDER BY sequence DESC",
        )?;
        let mut rows = query.query([requested.to_be_bytes()])?;
        loop {
            let row = rows
                .next()?
                .context("No publication checkpoint at the requested sequence")?;
            let sequence: [u8; 8] = row.get(0)?;
            if captures_site(log, u64::from_be_bytes(sequence))? {
                break sequence;
            }
        }
    };
    let number = u64::from_be_bytes(sequence);
    let (state, canonical, signature): (String, Option<Vec<u8>>, Option<Vec<u8>>) = log
        .conn
        .query_row(
            "SELECT state,canonical,signature FROM payload_history WHERE sequence=?1",
            [sequence],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .with_context(|| {
            format!("Witness did not collect a site payload at checkpoint {number}")
        })?;
    ensure!(
        state == "stored",
        "Site payload at checkpoint {number} is {state}"
    );
    let snapshot = verify_manifest(
        log,
        number,
        &canonical.context("Missing payload manifest")?,
        &signature.context("Missing payload signature")?,
    )?;
    let mut metadata = OpenOptions::new()
        .read(true)
        .open(directory.join(hex::encode(snapshot.metadata.digest)))?;
    use std::io::{Seek, SeekFrom};
    ensure!(
        hash_reader(&mut metadata)? == (snapshot.metadata.length, snapshot.metadata.digest),
        "Stored site metadata differs from its signed fingerprint"
    );
    metadata.seek(SeekFrom::Start(0))?;
    let mut state: Value = serde_json::from_reader(BufReader::new(metadata))?;
    let state = state
        .as_object_mut()
        .context("Invalid stored site metadata")?;
    let assets: BTreeMap<String, Asset> =
        serde_json::from_value(state.remove("assets").context("Missing site assets")?)?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut out = tempfile::NamedTempFile::new_in(parent)?;
    out.write_all(b"{")?;
    for (key, value) in state {
        serde_json::to_writer(&mut out, key)?;
        out.write_all(b":")?;
        serde_json::to_writer(&mut out, value)?;
        out.write_all(b",")?;
    }
    out.write_all(b"\"assets\":{")?;
    for (index, (id, asset)) in assets.into_iter().enumerate() {
        if index != 0 {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut out, &id)?;
        out.write_all(b":{\"mime\":")?;
        serde_json::to_writer(&mut out, &asset.mime)?;
        out.write_all(b",\"data\":\"")?;
        let expected = asset.fingerprint()?;
        let mut file = File::open(directory.join(hex::encode(expected.digest)))?;
        let mut encoder = EncoderWriter::new(&mut out, &STANDARD);
        let mut writer = HashWriter::new(&mut encoder);
        std::io::copy(&mut file, &mut writer)?;
        ensure!(
            writer.finish().1 == expected,
            "Stored original differs from its signed fingerprint"
        );
        encoder.finish()?;
        drop(encoder);
        out.write_all(b"\"}")?;
    }
    out.write_all(b"}}")?;
    out.as_file().sync_all()?;
    out.persist_noclobber(destination)?;
    File::open(parent)?.sync_all()?;
    Ok(number)
}

fn has_history(conn: &rusqlite::Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='payload_history')",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn status(conn: &rusqlite::Connection) -> Result<Value> {
    let warnings = if has_warnings(conn)? {
        conn.query_row("SELECT COUNT(*) FROM payload_warnings", [], |row| {
            row.get::<_, u64>(0)
        })?
    } else {
        0
    };
    let mut counts = serde_json::json!({"stored":0,"absent":0,"withdrawn":0,"warnings":warnings});
    if has_history(conn)? {
        let mut query =
            conn.prepare("SELECT state,COUNT(*) FROM payload_history GROUP BY state")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            counts[key] = row.get::<_, u64>(1)?.into();
        }
    }
    Ok(counts)
}

fn has_warnings(conn: &rusqlite::Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='payload_warnings')",
        [],
        |row| row.get(0),
    )?)
}

pub fn compare(local: &Log, peer: &Log, through: u64) -> Result<(u64, Option<Value>)> {
    if !has_history(&local.conn)? || !has_history(&peer.conn)? {
        return Ok((0, None));
    }
    let mut query = local.conn.prepare(
        "SELECT sequence,canonical,signature FROM payload_history
         WHERE state='stored' AND sequence<=?1 ORDER BY sequence",
    )?;
    let mut rows = query.query([through.to_be_bytes()])?;
    let mut peer_query = peer.conn.prepare_cached(
        "SELECT canonical,signature FROM payload_history WHERE sequence=?1 AND state='stored'",
    )?;
    let mut compared = 0u64;
    while let Some(row) = rows.next()? {
        let sequence: [u8; 8] = row.get(0)?;
        let match_peer: Option<(Vec<u8>, Vec<u8>)> = peer_query
            .query_row([sequence], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((peer_body, peer_sig)) = match_peer else {
            continue;
        };
        let number = u64::from_be_bytes(sequence);
        let local_body: Vec<u8> = row.get(1)?;
        let local_sig: Vec<u8> = row.get(2)?;
        verify_manifest(local, number, &local_body, &local_sig)?;
        verify_manifest(peer, number, &peer_body, &peer_sig)?;
        compared = compared
            .checked_add(1)
            .context("Payload comparison count overflow")?;
        if local_body != peer_body {
            return Ok((
                compared,
                Some(serde_json::json!({
                    "sequence": number.to_string(),
                    "local": {"canonical":URL_SAFE_NO_PAD.encode(local_body),"signature":URL_SAFE_NO_PAD.encode(local_sig)},
                    "peer": {"canonical":URL_SAFE_NO_PAD.encode(peer_body),"signature":URL_SAFE_NO_PAD.encode(peer_sig)},
                })),
            ));
        }
    }
    Ok((compared, None))
}

pub fn sequence_at(log: &Log, time: &str) -> Result<u64> {
    let at = chrono::DateTime::parse_from_rfc3339(time)?.timestamp_millis();
    let at = u64::try_from(at).context("Requested time predates the audit timestamp range")?;
    let mut query = log
        .conn
        .prepare("SELECT canonical FROM checkpoints ORDER BY sequence DESC")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let canonical = row.get_ref(0)?.as_blob()?;
        let checkpoint = muni_audit_protocol::Checkpoint::parse(canonical)?;
        if checkpoint.utc_millis <= at {
            return Ok(checkpoint.sequence);
        }
    }
    anyhow::bail!("No publication checkpoint at the requested time")
}
