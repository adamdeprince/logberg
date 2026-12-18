use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use muni_audit_protocol::{
    CHECKPOINT_CONTEXT, Checkpoint, Digest, Event, Identity, OpenSsl, PublicKey, event_digest,
    key_fingerprint,
    wire::{Envelope, MAX_FRAME, Wire, read_framed, write_framed},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use uuid::Uuid;

pub mod payload;

const TIMEOUT: Duration = Duration::from_secs(20);

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=FULL;
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS identity (
  singleton INTEGER PRIMARY KEY CHECK (singleton=1),
  municipality TEXT NOT NULL, chain TEXT NOT NULL, fingerprint BLOB NOT NULL,
  key BLOB
) STRICT;
CREATE TABLE IF NOT EXISTS events (
  sequence BLOB PRIMARY KEY CHECK (length(sequence)=8),
  id BLOB UNIQUE NOT NULL, canonical BLOB NOT NULL, digest BLOB NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS checkpoints (
  sequence BLOB PRIMARY KEY REFERENCES events(sequence),
  canonical BLOB NOT NULL, signature BLOB NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS evidence (
  id INTEGER PRIMARY KEY, observed TEXT NOT NULL, message BLOB, reason TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS status (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1), last_sync TEXT NOT NULL
) STRICT;
CREATE TRIGGER IF NOT EXISTS immutable_events_update BEFORE UPDATE ON events
  BEGIN SELECT RAISE(ABORT,'Events are immutable'); END;
CREATE TRIGGER IF NOT EXISTS immutable_events_delete BEFORE DELETE ON events
  BEGIN SELECT RAISE(ABORT,'Events are immutable'); END;
CREATE TRIGGER IF NOT EXISTS immutable_checkpoints_update BEFORE UPDATE ON checkpoints
  BEGIN SELECT RAISE(ABORT,'Checkpoints are immutable'); END;
CREATE TRIGGER IF NOT EXISTS immutable_checkpoints_delete BEFORE DELETE ON checkpoints
  BEGIN SELECT RAISE(ABORT,'Checkpoints are immutable'); END;
";

pub fn openssl() -> OpenSsl {
    OpenSsl::new(
        std::env::var_os("MUNI_OPENSSL").map_or_else(|| PathBuf::from("openssl"), PathBuf::from),
    )
}

pub struct Log {
    conn: Connection,
    pub pin: Identity,
    pub key: Option<PublicKey>,
}

impl Log {
    pub fn export(&self, writer: &mut impl Write) -> Result<()> {
        self.verify()?
            .context("The witness has no verified history")?;
        let public = *self.key.as_ref().context("Missing pinned public key")?;
        write_framed(
            writer,
            &Wire::Key {
                public: Box::new(public),
            },
        )?;
        let mut query = self.conn.prepare(
            "SELECT e.canonical,c.canonical,c.signature FROM events e
             LEFT JOIN checkpoints c USING(sequence) ORDER BY e.sequence",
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
                writer,
                &Wire::Record {
                    event: row.get(0)?,
                    checkpoint: checkpoint.clone(),
                },
            )?;
        }
        write_framed(
            writer,
            &Wire::Head(checkpoint.context("Missing signed archive head")?),
        )
    }
    pub fn open_write(path: &Path, pin: Identity) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(payload::SCHEMA)?;
        conn.execute(
            "INSERT OR IGNORE INTO identity VALUES (1,?1,?2,?3,NULL)",
            params![pin.municipality.to_string(), pin.chain.to_string(), pin.key],
        )?;
        let log = Self::read_identity(conn)?;
        ensure!(
            pin == log.pin,
            "Configured identity differs from the existing witness pin"
        );
        Ok(log)
    }

    pub fn open_read(path: &Path) -> Result<Self> {
        Self::read_identity(Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    }

    fn read_identity(conn: Connection) -> Result<Self> {
        let (municipality, chain, fingerprint, key): (String, String, Vec<u8>, Option<Vec<u8>>) =
            conn.query_row(
                "SELECT municipality,chain,fingerprint,key FROM identity WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let pin = Identity {
            municipality: Uuid::parse_str(&municipality)?,
            chain: Uuid::parse_str(&chain)?,
            key: fingerprint
                .try_into()
                .ok()
                .context("Invalid pinned fingerprint")?,
        };
        let key: Option<PublicKey> = key
            .map(|key| key.try_into().ok().context("Invalid stored public key"))
            .transpose()?;
        if let Some(key) = &key {
            ensure!(
                key_fingerprint(key)? == pin.key,
                "Stored witness key conflicts with its pin"
            );
        }
        Ok(Self { conn, pin, key })
    }

    pub fn event(&self, sequence: u64) -> Result<Option<(Vec<u8>, Digest)>> {
        let row = self
            .conn
            .query_row(
                "SELECT canonical,digest FROM events WHERE sequence=?1",
                [sequence.to_be_bytes()],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        row.map(|(body, digest)| {
            Ok((
                body,
                digest.try_into().ok().context("Invalid persisted digest")?,
            ))
        })
        .transpose()
    }

    pub fn checkpoint(&self, sequence: u64) -> Result<Option<Envelope>> {
        Ok(self
            .conn
            .query_row(
                "SELECT canonical,signature FROM checkpoints WHERE sequence=?1",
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

    pub fn head(&self) -> Result<Option<(u64, Digest)>> {
        let row = self
            .conn
            .query_row(
                "SELECT sequence,digest FROM events ORDER BY sequence DESC LIMIT 1",
                [],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        row.map(|(sequence, digest)| {
            Ok((
                u64::from_be_bytes(
                    sequence
                        .try_into()
                        .ok()
                        .context("Invalid persisted sequence")?,
                ),
                digest.try_into().ok().context("Invalid persisted digest")?,
            ))
        })
        .transpose()
    }

    pub fn status(&self) -> Result<Value> {
        let last_sync: Option<String> = self
            .conn
            .query_row(
                "SELECT last_sync FROM status WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let discrepancies: u64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM evidence", [], |row| row.get(0))?;
        let head = self.head()?;
        let count = head.map_or(0u128, |(sequence, _)| u128::from(sequence) + 1);
        let payloads = payload::status(&self.conn)?;
        Ok(json!({
            "municipality": self.pin.municipality, "chain": self.pin.chain,
            "pinned_fingerprint": hex::encode(self.pin.key), "trust":"independently supplied key fingerprint",
            "head_sequence": head.map(|(sequence, _)| sequence.to_string()),
            "head_digest": head.map(|(_, digest)| hex::encode(digest)),
            "signature_covered_sequence": head.map(|(sequence, _)| sequence.to_string()),
            "records": count.to_string(), "last_successful_sync": last_sync, "discrepancies":discrepancies,
            "site_payloads": payloads
        }))
    }

    pub fn verify(&self) -> Result<Option<(u64, Digest)>> {
        // A single read savepoint prevents checking against a moving collection head.
        self.conn.execute_batch("SAVEPOINT verify_history")?;
        let result = (|| {
            let mut rows = self.conn.prepare(
                "SELECT e.sequence,e.id,e.canonical,e.digest,c.canonical,c.signature
                   FROM events e LEFT JOIN checkpoints c USING(sequence) ORDER BY e.sequence",
            )?;
            let mut rows = rows.query([])?;
            let mut prior = None;
            let mut coverage = None;
            let provider = openssl();
            while let Some(row) = rows.next()? {
                let sequence: Vec<u8> = row.get(0)?;
                let id: Vec<u8> = row.get(1)?;
                let canonical: Vec<u8> = row.get(2)?;
                let stored: Vec<u8> = row.get(3)?;
                let event = Event::parse(&canonical)?;
                event.check_next(&self.pin, prior)?;
                let digest = event_digest(&canonical);
                ensure!(
                    sequence == event.sequence.to_be_bytes()
                        && id == event.id.as_bytes()
                        && digest.as_slice() == stored,
                    "The local witness log has mismatched event storage"
                );
                if let Some(checkpoint) = row.get::<_, Option<Vec<u8>>>(4)? {
                    self.verify_checkpoint(
                        &provider,
                        &Envelope {
                            canonical: checkpoint,
                            signature: row.get(5)?,
                        },
                        (event.sequence, digest),
                    )?;
                    coverage = Some(event.sequence);
                }
                prior = Some((event.sequence, digest));
            }
            ensure!(
                coverage == prior.map(|(sequence, _)| sequence),
                "The local witness head lacks a verified signature"
            );
            Ok(prior)
        })();
        self.conn.execute_batch("RELEASE verify_history")?;
        result
    }

    fn verify_checkpoint(
        &self,
        provider: &OpenSsl,
        env: &Envelope,
        position: (u64, Digest),
    ) -> Result<()> {
        let key = self
            .key
            .as_ref()
            .context("The witness has not pinned a public key")?;
        let checkpoint = Checkpoint::parse(&env.canonical)?;
        ensure!(
            checkpoint.identity == self.pin && (checkpoint.sequence, checkpoint.event) == position,
            "Checkpoint does not commit to the received history"
        );
        provider.verify(key, CHECKPOINT_CONTEXT, &env.canonical, &env.signature)
    }

    fn mark_sync(&self) -> Result<()> {
        self.conn.execute(
            "INSERT INTO status VALUES (1,?1)
            ON CONFLICT(singleton) DO UPDATE SET last_sync=excluded.last_sync",
            [chrono::Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    fn evidence(&self, message: &[u8], reason: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO evidence(observed,message,reason) VALUES (?1,?2,?3)",
            params![chrono::Utc::now().to_rfc3339(), message, reason],
        )?;
        Ok(())
    }

    pub fn evidence_export(&self, id: i64) -> Result<Value> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        Ok(self.conn.query_row("SELECT observed,message,reason FROM evidence WHERE id=?1", [id], |row| {
            let observed: String = row.get(0)?;
            let message: Vec<u8> = row.get(1)?;
            let reason: String = row.get(2)?;
            Ok(json!({"observed":observed, "wire":URL_SAFE_NO_PAD.encode(message), "reason":reason}))
        })?)
    }
}

pub async fn sync(log: &mut Log, endpoint: &str, once: bool) -> Result<()> {
    let url = url::Url::parse(endpoint)?;
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "Use a public witness URL without credentials"
    );
    let host = url
        .host_str()
        .context("Missing witness stream hostname")?
        .trim_matches(['[', ']']);
    let local = host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    ensure!(
        url.scheme() == "wss" || (url.scheme() == "ws" && local),
        "Use wss:// for public witnesses. Plain WebSockets are limited to numeric loopback addresses"
    );
    let port = url
        .port_or_known_default()
        .context("Missing witness port")?;
    let tcp = timeout(TIMEOUT, TcpStream::connect((host, port))).await??;
    if url.scheme() == "wss" {
        let config = tls_config()?;
        let name = rustls::pki_types::ServerName::try_from(host.to_owned())?;
        let tls = timeout(
            TIMEOUT,
            tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp),
        )
        .await??;
        connect(log, endpoint, tls, once).await
    } else {
        connect(log, endpoint, tcp, once).await
    }
}

fn tls_config() -> Result<rustls::ClientConfig> {
    Ok(rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_root_certificates(rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    ))
    .with_no_client_auth())
}

pub async fn import(log: &mut Log, mut archive: impl Read) -> Result<()> {
    use tokio_tungstenite::tungstenite::protocol::Role;
    // Reuse the network verifier on a local in-memory transport. The archive
    // cannot write directly to the database or skip the pinned identity checks.
    log.verify()?;
    let (server, client) = tokio::io::duplex(MAX_FRAME * 2);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let replay = async {
        let greeting = server
            .next()
            .await
            .context("Missing local witness hello")??;
        ensure!(
            matches!(greeting, Message::Binary(_)),
            "Invalid local witness hello"
        );
        loop {
            let message =
                read_framed(&mut archive)?.context("Archive ended before its signed head")?;
            let complete = matches!(message, Wire::Head(_));
            if complete {
                ensure!(
                    read_framed(&mut archive)?.is_none(),
                    "Unexpected data after archive head"
                );
            }
            server
                .send(Message::Binary(message.canonical()?.into()))
                .await?;
            if complete {
                return Ok(());
            }
        }
    };
    let result = tokio::try_join!(replay, collect(log, &mut client, true));
    if !log.conn.is_autocommit() {
        log.conn.execute_batch("ROLLBACK")?;
    }
    result?;
    Ok(())
}

async fn connect<T: AsyncRead + AsyncWrite + Unpin>(
    log: &mut Log,
    endpoint: &str,
    transport: T,
    once: bool,
) -> Result<()> {
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME))
        .max_message_size(Some(MAX_FRAME))
        .read_buffer_size(MAX_FRAME)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_FRAME * 2);
    let (mut socket, _) = timeout(
        TIMEOUT,
        client_async_with_config(endpoint, transport, Some(config)),
    )
    .await??;
    collect(log, &mut socket, once).await
}

pub async fn collect<T: AsyncRead + AsyncWrite + Unpin>(
    log: &mut Log,
    socket: &mut WebSocketStream<T>,
    once: bool,
) -> Result<()> {
    let initial = log.head()?;
    let hello = Wire::Hello {
        municipality: log.pin.municipality,
        chain: log.pin.chain,
        position: initial,
    };
    timeout(
        TIMEOUT,
        socket.send(Message::Binary(hello.canonical()?.into())),
    )
    .await??;
    let mut prior = initial;
    let mut pending = false;
    let mut accepted_key = false;
    let provider = openssl();
    loop {
        let received = timeout(TIMEOUT, socket.next()).await;
        let bytes = match received {
            Ok(Some(Ok(Message::Binary(bytes)))) => bytes,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {
                if let Err(error) = timeout(TIMEOUT, socket.flush())
                    .await
                    .context("Witness transport write timed out")
                    .and_then(|r| Ok(r?))
                {
                    if pending {
                        log.conn.execute_batch("ROLLBACK")?;
                    }
                    return Err(error);
                }
                continue;
            }
            other => {
                if pending {
                    log.conn.execute_batch("ROLLBACK")?;
                }
                anyhow::bail!("Witness stream interrupted: {other:?}");
            }
        };
        let result = (|| -> Result<bool> {
            match Wire::parse(&bytes)? {
                Wire::Key { public } => {
                    ensure!(
                        !accepted_key && key_fingerprint(&public)? == log.pin.key,
                        "Municipal key differs from pinned fingerprint"
                    );
                    ensure!(
                        log.key.as_ref().is_none_or(|key| key == public.as_ref()),
                        "Municipal key conflicts with local store"
                    );
                    if log.key.is_none() {
                        log.conn.execute(
                            "UPDATE identity SET key=?1 WHERE singleton=1 AND key IS NULL",
                            [public.as_slice()],
                        )?;
                        log.key = Some(*public);
                    }
                    accepted_key = true;
                }
                Wire::Record { event, checkpoint } if accepted_key => {
                    let parsed = Event::parse(&event)?;
                    let digest = event_digest(&event);
                    if prior.is_some_and(|(sequence, _)| parsed.sequence <= sequence) {
                        ensure!(
                            log.event(parsed.sequence)?
                                .is_some_and(|saved| saved == (event, digest))
                                && log.checkpoint(parsed.sequence)? == checkpoint,
                            "Conflicting duplicate replay"
                        );
                        return Ok(false);
                    }
                    parsed.check_next(&log.pin, prior)?;
                    if !pending {
                        log.conn.execute_batch("BEGIN IMMEDIATE")?;
                        pending = true;
                    }
                    let sequence = parsed.sequence.to_be_bytes();
                    log.conn.execute(
                        "INSERT INTO events VALUES (?1,?2,?3,?4)",
                        params![sequence, parsed.id.as_bytes(), event, digest],
                    )?;
                    let position = (parsed.sequence, digest);
                    prior = Some(position);
                    if let Some(checkpoint) = checkpoint {
                        log.verify_checkpoint(&provider, &checkpoint, position)?;
                        log.conn.execute(
                            "INSERT INTO checkpoints VALUES (?1,?2,?3)",
                            params![sequence, checkpoint.canonical, checkpoint.signature],
                        )?;
                        log.mark_sync()?;
                        log.conn.execute_batch("COMMIT")?;
                        pending = false;
                    }
                }
                Wire::Head(env) if accepted_key => {
                    ensure!(!pending, "Municipal head is missing a covering checkpoint");
                    let position = prior.context("Missing witness genesis")?;
                    ensure!(
                        log.checkpoint(position.0)?.as_ref() == Some(&env),
                        "Remote head differs from the durable signed checkpoint"
                    );
                    log.mark_sync()?;
                    return Ok(once);
                }
                Wire::Divergence { reason, head } if accepted_key => {
                    let remote = Checkpoint::parse(&head.canonical)?;
                    let key = log.key.as_ref().context("Missing pinned key")?;
                    provider.verify(key, CHECKPOINT_CONTEXT, &head.canonical, &head.signature)?;
                    ensure!(
                        remote.identity == log.pin,
                        "Remote signed head identifies a different chain"
                    );
                    anyhow::bail!(
                        "Server reported divergence ({reason}), signed head at {}",
                        remote.sequence
                    );
                }
                _ => anyhow::bail!("Unexpected witness message"),
            }
            Ok(false)
        })();
        match result {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => {
                if pending {
                    log.conn.execute_batch("ROLLBACK")?;
                }
                log.evidence(&bytes, &error.to_string())?;
                return Err(error);
            }
        }
    }
}

/// Rebuild the public daily CSV from a verified chain without site payloads.
pub fn traffic_report(log: &Log, output: &mut impl std::io::Write) -> Result<()> {
    traffic_report_for(log, output, muni_audit_protocol::traffic::Host::Unscoped)
}

pub fn traffic_report_for(
    log: &Log,
    output: &mut impl std::io::Write,
    scope: muni_audit_protocol::traffic::Host,
) -> Result<()> {
    use muni_audit_protocol::{Action, traffic};
    let head = log.verify()?;
    writeln!(output, "date_utc,uuid,action,count")?;
    let Some((end, _)) = head else { return Ok(()) };
    let mut keys = Vec::new();
    let mut pending = None;
    let mut data = Vec::new();
    for sequence in 0..=end {
        let (bytes, _) = log.event(sequence)?.context("Missing audit event")?;
        let Action::DailyTraffic {
            day,
            part,
            last,
            data: chunk,
        } = Event::parse(&bytes)?.action
        else {
            ensure!(pending.is_none(), "Interrupted traffic report");
            continue;
        };
        ensure!(
            pending.unwrap_or((day, 0)) == (day, part),
            "Traffic fragment out of order"
        );
        data.try_reserve(chunk.len())?;
        data.extend(chunk);
        if !last {
            pending = Some((day, part.checked_add(1).context("Traffic part overflow")?));
            continue;
        }
        ensure!(
            log.checkpoint(sequence)?.is_some(),
            "Missing traffic signature"
        );
        pending = None;
        let date = chrono::NaiveDate::from_epoch_days(day.try_into()?).context("Invalid date")?;
        let values = traffic::decode_scoped(&data, keys.len(), |_, host, id, action| {
            keys.try_reserve(1)?;
            keys.push((host, id, action));
            Ok(())
        })?;
        for ((host, id, action), n) in keys.iter().zip(values) {
            if n > 0 && *host == scope {
                writeln!(output, "{date},{id},{action},{n}")?;
            }
        }
        data.clear();
    }
    ensure!(pending.is_none(), "Incomplete traffic report");
    Ok(())
}
