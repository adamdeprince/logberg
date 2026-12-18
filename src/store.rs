use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use muni_audit_protocol::{Identity, Signer};
use rusqlite::{
    Connection, DatabaseName, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
    params,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{audit, model};

pub const PROTOCOL: u16 = 1;

// Keep each readable envelope version here as newer senders are added.
pub const READABLE_PROTOCOLS: &[u16] = &[1];
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001_initial.sql"),
    include_str!("../migrations/002_replica_state.sql"),
    include_str!("../migrations/003_public_search.sql"),
    include_str!("../migrations/004_ordinances.sql"),
    include_str!("../migrations/005_publication_files.sql"),
    include_str!("../migrations/006_signed_publications.sql"),
    include_str!("../migrations/007_witness_payloads.sql"),
    include_str!("../migrations/008_payload_removals.sql"),
    include_str!("../migrations/009_draft_metadata.sql"),
    include_str!("../migrations/010_staff_access.sql"),
    include_str!("../migrations/011_emergency_weather.sql"),
    include_str!("../migrations/012_language_specific_search.sql"),
    include_str!("../migrations/013_public_history_resources.sql"),
    include_str!("../migrations/014_asset_fingerprints.sql"),
    include_str!("../migrations/015_refresh_menu_search.sql"),
    include_str!("../migrations/016_web_push.sql"),
    include_str!("../migrations/017_lepton_assets.sql"),
    include_str!("../migrations/018_citizen_accounts.sql"),
    include_str!("../migrations/019_virtual_hosts.sql"),
    include_str!("../migrations/020_traffic.sql"),
    include_str!("../migrations/021_traffic_hosts.sql"),
    include_str!("../migrations/022_favicons.sql"),
];

#[derive(Clone)]
pub struct Store {
    pub path: PathBuf,
    connection: Arc<Mutex<Connection>>,
    signer: Option<Arc<Signer>>,
    preview: Option<String>,
    pub virtual_host: Option<Arc<crate::virtual_hosts::VirtualHost>>,
    changes: tokio::sync::watch::Sender<()>,
    #[cfg(test)]
    pub(crate) read_opens: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) validators: crate::validators::Cache,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Object {
    pub id: String,
    pub value: Value,
    pub revision: i64,
}

impl Object {
    pub fn decode<T: serde::de::DeserializeOwned>(self, kind: &str) -> Result<T> {
        model::decode(self.value, kind)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Operation {
    Put {
        kind: String,
        id: String,
        value: Value,
    },
    Delete {
        kind: String,
        id: String,
    },
    Asset {
        digest: String,
    },
}

impl Operation {
    pub fn put(kind: &str, id: &str, value: impl Serialize) -> Result<Self> {
        Ok(Self::Put {
            kind: kind.into(),
            id: id.into(),
            value: serde_json::to_value(value)?,
        })
    }

    pub fn delete(kind: &str, id: &str) -> Self {
        Self::Delete {
            kind: kind.into(),
            id: id.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub protocol: u16,
    pub seq: i64,
    pub term: i64,
    pub time: String,
    pub actor: String,
    pub operation: String,
    pub changes: Vec<Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<audit::Batch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expired_uploads: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Position {
    pub protocol: u16,
    #[serde(default)]
    pub readable_protocols: Vec<u16>,
    pub schema: usize,
    pub term: i64,
    pub checkpoint: i64,
    pub role: String,
    pub peer: Option<String>,
}

pub fn object(conn: &Connection, kind: &str, id: &str) -> Result<Option<Object>> {
    let row = conn
        .query_row(
            "SELECT value, revision FROM objects WHERE kind = ?1 AND id = ?2",
            params![kind, id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    row.map(|(value, revision)| {
        Ok(Object {
            id: id.into(),
            value: serde_json::from_str(&value)?,
            revision,
        })
    })
    .transpose()
}

pub fn list(conn: &Connection, kind: &str) -> Result<Vec<Object>> {
    let mut stmt =
        conn.prepare("SELECT id, value, revision FROM objects WHERE kind = ?1 ORDER BY id")?;
    let mut rows = stmt.query([kind])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(Object {
            id: row.get(0)?,
            value: serde_json::from_str(row.get_ref(1)?.as_str()?)?,
            revision: row.get(2)?,
        });
    }
    Ok(out)
}

pub fn for_each(
    conn: &Connection,
    kind: &str,
    mut visit: impl FnMut(&str, Value) -> Result<()>,
) -> Result<()> {
    let mut stmt = conn.prepare("SELECT id, value FROM objects WHERE kind = ?1 ORDER BY id")?;
    let mut rows = stmt.query([kind])?;
    while let Some(row) = rows.next()? {
        visit(
            row.get_ref(0)?.as_str()?,
            serde_json::from_str(row.get_ref(1)?.as_str()?)?,
        )?;
    }
    Ok(())
}

pub fn edits(conn: &Connection, draft: &str) -> Result<Vec<model::Edit>> {
    let mut stmt = conn.prepare("SELECT value FROM objects WHERE kind = 'edit' AND json_extract(value, '$.draft') = ?1 ORDER BY id")?;
    let mut rows = stmt.query([draft])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        result.push(serde_json::from_str(row.get_ref(0)?.as_str()?)?);
    }
    Ok(result)
}

pub fn local(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM local WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

pub(crate) fn set(conn: &Connection, key: &str, value: impl ToString) -> Result<()> {
    conn.execute(
        "INSERT INTO local(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value.to_string()],
    )?;
    Ok(())
}

fn number(conn: &Connection, key: &str) -> Result<i64> {
    local(conn, key)?.map_or(Ok(0), |value| {
        value.parse().context("Invalid replication position")
    })
}

fn position(conn: &Connection) -> Result<Position> {
    Ok(Position {
        protocol: PROTOCOL,
        readable_protocols: READABLE_PROTOCOLS.to_vec(),
        schema: conn.query_row(
            "SELECT COALESCE(max(version),0) FROM migrations",
            [],
            |row| row.get(0),
        )?,
        term: number(conn, "term")?,
        checkpoint: number(conn, "checkpoint")?,
        role: local(conn, "role")?.context("Node role is missing")?,
        peer: local(conn, "peer")?,
    })
}

fn migrate(conn: &mut Connection) -> Result<()> {
    migrate_versions(conn, MIGRATIONS)
}

fn migrate_versions(conn: &mut Connection, migrations: &[&str]) -> Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS migrations(version INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied TEXT NOT NULL);")?;
    let latest: usize = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM migrations",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        latest <= migrations.len(),
        "Database schema is newer than this binary"
    );
    for (index, sql) in migrations.iter().enumerate() {
        let version = index + 1;
        let checksum = hex::encode(Sha256::digest(sql.as_bytes()));
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let applied: Option<String> = tx
            .query_row(
                "SELECT checksum FROM migrations WHERE version = ?1",
                [version],
                |row| row.get(0),
            )
            .optional()?;
        match applied {
            Some(applied) => ensure!(
                applied == checksum,
                "Migration {version} changed after release"
            ),
            None => {
                ensure!(
                    version > latest,
                    "Missing migration {version} in the database"
                );
                tx.execute_batch(sql)
                    .with_context(|| format!("Schema migration {version}"))?;
                tx.execute(
                    "INSERT INTO migrations VALUES (?1, ?2, ?3)",
                    params![version, checksum, model::now()],
                )?;
            }
        }
        tx.commit()?;
    }
    Ok(())
}

impl Store {
    pub fn init_audit(&self, signer: &Signer, municipality: uuid::Uuid) -> Result<Identity> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = position(&tx)?;
        ensure!(
            state.role == "primary",
            "Only the primary can initialize audit history"
        );
        ensure!(
            audit::identity(&tx)?.is_none(),
            "This installation already has an audit history"
        );
        let time = model::now();
        let batch = audit::genesis(signer, municipality, &time)?;
        apply(
            &tx,
            &mut Event {
                protocol: PROTOCOL,
                seq: state
                    .checkpoint
                    .checked_add(1)
                    .context("Replication position overflow")?,
                term: state.term,
                time,
                actor: "system".into(),
                operation: "initialize public audit".into(),
                changes: Vec::new(),
                audit: Some(batch),
                expired_uploads: Vec::new(),
            },
            Some(signer),
        )?;
        let (identity, _) = audit::identity(&tx)?.context("Missing audit identity")?;
        tx.commit()?;
        self.validators.invalidate();
        Ok(identity)
    }

    pub fn configure_audit_signer(&mut self, signer: Option<Signer>) -> Result<()> {
        {
            let conn = self.lock()?;
            let state = position(&conn)?;
            match (audit::identity(&conn)?, signer.as_ref()) {
                (Some((_, public)), Some(key)) => ensure!(
                    key.public_key() == &public,
                    "The configured key does not match the municipal audit identity"
                ),
                (Some(_), None) if state.role == "primary" => {
                    bail!("Set MUNI_SIGNING_KEY for the signed primary")
                }
                (None, Some(_)) if state.role == "primary" => {
                    bail!("Initialize the public audit with sovereignty audit-init")
                }
                _ => {}
            }
        }
        self.signer = signer.map(Arc::new);
        Ok(())
    }
    pub fn configure_public_files(&self, origin: &str) -> Result<()> {
        let origin = crate::publication::validate_origin(origin)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        set(&tx, "public_origin", &origin)?;
        crate::publication::rebuild(&tx, &origin)?;
        tx.commit()?;
        self.validators.invalidate();
        Ok(())
    }
    pub fn open(path: PathBuf, role: &str) -> Result<Self> {
        ensure!(
            matches!(role, "primary" | "spare"),
            "Role must be primary or spare"
        );
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = connect(&path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        migrate(&mut conn)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if local(&tx, "role")?.is_none() {
            set(&tx, "role", role)?;
            set(&tx, "term", if role == "primary" { 1 } else { 0 })?;
            set(&tx, "checkpoint", 0)?;
        }
        tx.commit()?;
        Ok(Self {
            path,
            connection: Arc::new(Mutex::new(conn)),
            signer: None,
            preview: None,
            virtual_host: None,
            changes: tokio::sync::watch::Sender::new(()),
            #[cfg(test)]
            read_opens: Default::default(),
            validators: Default::default(),
        })
    }

    pub fn open_existing(path: PathBuf) -> Result<Self> {
        let conn = connect_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let state = position(&conn)?;
        ensure!(
            state.schema <= MIGRATIONS.len(),
            "Database schema is newer than this binary"
        );
        Ok(Self {
            path,
            connection: Arc::new(Mutex::new(conn)),
            signer: None,
            preview: None,
            virtual_host: None,
            changes: tokio::sync::watch::Sender::new(()),
            #[cfg(test)]
            read_opens: Default::default(),
            validators: Default::default(),
        })
    }

    pub fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        ensure!(self.preview.is_none(), "Change set previews are read only");
        self.connection
            .lock()
            .map_err(|_| anyhow::anyhow!("Database connection lock failed"))
    }

    pub fn read(&self) -> Result<Connection> {
        #[cfg(test)]
        self.read_opens
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let conn = connect_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if let Some(id) = &self.preview {
            conn.execute_batch("CREATE TEMP TABLE preview_context(id TEXT NOT NULL);")?;
            conn.execute("INSERT INTO preview_context VALUES (?1)", [id])?;
            conn.execute_batch(
                "CREATE TEMP VIEW objects AS
                 WITH edits AS MATERIALIZED (
                    SELECT json_extract(value,'$.kind') AS kind,
                           json_extract(value,'$.target') AS id,
                           json_extract(value,'$.value') AS value, revision
                    FROM main.objects WHERE kind='edit'
                    AND json_extract(value,'$.draft')=(SELECT id FROM preview_context)
                    AND json_extract(value,'$.kind') IN ('page','settings','document','record','ordinance_item','virtual_host')
                 )
                 SELECT p.kind,p.id,p.value,p.revision FROM main.objects p
                 WHERE NOT EXISTS (SELECT 1 FROM edits e WHERE e.kind=p.kind AND e.id=p.id)
                 UNION ALL SELECT kind,id,value,revision FROM edits WHERE value IS NOT NULL;",
            )?;
        }
        Ok(conn)
    }

    pub fn for_preview(&self, id: String) -> Self {
        let mut store = self.clone();
        store.preview = Some(id);
        store
    }

    pub fn is_preview(&self) -> bool {
        self.preview.is_some()
    }

    pub fn updates(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub fn position(&self) -> Result<Position> {
        let conn = self.lock()?;
        position(&conn)
    }

    pub fn configure_peer(&self, url: &str) -> Result<()> {
        let parsed = url::Url::parse(url)?;
        ensure!(
            parsed.scheme() == "https"
                && parsed.host().is_some()
                && parsed.path() == "/"
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none(),
            "Peer URL must be an HTTPS origin"
        );
        let conn = self.lock()?;
        set(&conn, "peer", url.trim_end_matches('/'))
    }

    pub fn promote(&self) -> Result<Position> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = position(&tx)?;
        ensure!(
            before.role == "spare" && before.checkpoint > 0,
            "Only a seeded spare can be promoted"
        );
        set(&tx, "role", "primary")?;
        set(
            &tx,
            "term",
            before
                .term
                .checked_add(1)
                .context("Replication term overflow")?,
        )?;
        tx.execute("DELETE FROM local WHERE key = 'peer'", [])?;
        let after = position(&tx)?;
        tx.commit()?;
        self.validators.invalidate();
        Ok(after)
    }

    pub fn change<R>(
        &self,
        actor: &str,
        name: &str,
        f: impl FnOnce(&Transaction<'_>) -> Result<(Vec<Operation>, R)>,
    ) -> Result<R> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = position(&tx)?;
        ensure!(
            state.role == "primary",
            "This server is the read-only spare"
        );
        let (changes, response) = f(&tx)?;
        let changed = !changes.is_empty();
        if changed {
            let mut event = Event {
                protocol: PROTOCOL,
                seq: state
                    .checkpoint
                    .checked_add(1)
                    .context("Replication position overflow")?,
                term: state.term,
                time: model::now(),
                actor: actor.into(),
                operation: name.into(),
                changes,
                audit: None,
                expired_uploads: Vec::new(),
            };
            audit::prepare(&tx, &mut event, self.signer.as_deref())?;
            apply(&tx, &mut event, self.signer.as_deref())?;
        }
        tx.commit()?;
        if changed {
            self.validators.invalidate();
            self.changes.send_replace(());
        }
        Ok(response)
    }

    pub fn next(&self, after: i64) -> Result<Option<Event>> {
        let conn = self.lock()?;
        let event: Option<String> = conn
            .query_row(
                "SELECT event FROM events WHERE seq > ?1 ORDER BY seq LIMIT 1",
                [after],
                |row| row.get(0),
            )
            .optional()?;
        event
            .map(|value| {
                let mut event: Event = serde_json::from_str(&value)?;
                if event.operation == "upload draft asset" {
                    for operation in &event.changes {
                        if let Operation::Asset { digest } = operation
                            && asset_mime(&conn, digest)?.is_none()
                        && conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM discarded_draft_uploads WHERE digest=?1)",
                            [digest], |row| row.get::<_, bool>(0),
                        )?
                        {
                            event.expired_uploads.push(digest.clone());
                        }
                    }
                }
                Ok(event)
            })
            .transpose()
    }

    pub fn receive(&self, event: &Event, sender_term: i64) -> Result<i64> {
        ensure!(
            READABLE_PROTOCOLS.contains(&event.protocol) && event.seq > 0 && event.term > 0,
            "Invalid replication event"
        );
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = position(&tx)?;
        ensure!(state.role == "spare", "Replication receiver is primary");
        ensure!(
            sender_term >= state.term && sender_term >= event.term,
            "Stale primary term"
        );
        if event.seq <= state.checkpoint {
            let stored: Option<String> = tx
                .query_row(
                    "SELECT event FROM events WHERE seq = ?1",
                    [event.seq],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(stored) = stored {
                ensure!(
                    serde_json::from_str::<Value>(&stored)? == journal_event(event)?,
                    "Replication event conflicts with stored history"
                );
            }
            return Ok(state.checkpoint);
        }
        ensure!(
            state.checkpoint.checked_add(1) == Some(event.seq),
            "Replication sequence gap"
        );
        apply(&tx, &mut event.clone(), None)?;
        set(&tx, "term", sender_term)?;
        tx.commit()?;
        self.validators.invalidate();
        Ok(event.seq)
    }

    pub fn make_snapshot(&self, destination: &Path) -> Result<()> {
        let source = self.read()?;
        let mut destination = Connection::open(destination)?;
        let backup = rusqlite::backup::Backup::new(&source, &mut destination)?;
        // Page count is a scheduling batch. The backup runs until SQLite reports completion.
        backup.run_to_completion(128, Duration::from_millis(10), None)?;
        Ok(())
    }

    pub fn seed(&self, path: &Path, sender_term: i64) -> Result<Position> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = position(&tx)?;
        ensure!(
            current.role == "spare" && current.checkpoint == 0,
            "Snapshot seeding requires a blank spare"
        );
        tx.execute(
            "ATTACH DATABASE ?1 AS incoming",
            [path.to_str().context("Snapshot path must be UTF-8")?],
        )?;
        let load = || -> Result<()> {
            let checkpoint: i64 = tx.query_row(
                "SELECT CAST(value AS INTEGER) FROM incoming.local WHERE key='checkpoint'",
                [],
                |row| row.get(0),
            )?;
            let term: i64 = tx.query_row(
                "SELECT CAST(value AS INTEGER) FROM incoming.local WHERE key='term'",
                [],
                |row| row.get(0),
            )?;
            ensure!(
                checkpoint > 0 && sender_term >= term && sender_term >= current.term,
                "Invalid snapshot position"
            );
            let schema: usize =
                tx.query_row("SELECT max(version) FROM incoming.migrations", [], |row| {
                    row.get(0)
                })?;
            ensure!(
                schema <= MIGRATIONS.len(),
                "Upgrade the spare before seeding"
            );
            tx.execute_batch(
                "
                INSERT INTO objects SELECT kind,id,value,revision FROM incoming.objects;
                INSERT INTO events SELECT seq,term,event FROM incoming.events;
            ",
            )?;
            if schema >= 10 {
                tx.execute_batch("INSERT OR IGNORE INTO published_asset_digests SELECT digest FROM incoming.published_asset_digests")?;
            }
            if schema >= 17 {
                tx.execute_batch("INSERT OR IGNORE INTO assets(digest,mime,data,jpeg_storage,jpeg_original_size)
                                  SELECT digest,mime,data,jpeg_storage,jpeg_original_size FROM incoming.assets;")?;
            } else {
                tx.execute_batch("INSERT OR IGNORE INTO assets(digest,mime,data) SELECT digest,mime,data FROM incoming.assets;")?;
            }
            if schema >= 6 {
                tx.execute_batch(
                    "
                    INSERT INTO audit_identity SELECT * FROM incoming.audit_identity;
                    INSERT INTO audit_events SELECT * FROM incoming.audit_events;
                    INSERT INTO audit_checkpoints SELECT * FROM incoming.audit_checkpoints;
                    INSERT INTO audit_manifests SELECT * FROM incoming.audit_manifests;
                ",
                )?;
            }
            if schema >= 7 {
                tx.execute_batch(
                    "INSERT INTO audit_payloads SELECT * FROM incoming.audit_payloads;
                     INSERT INTO audit_payload_chunks SELECT * FROM incoming.audit_payload_chunks;
                     INSERT INTO audit_payload_parts SELECT * FROM incoming.audit_payload_parts;
                     INSERT INTO audit_payload_dependencies SELECT * FROM incoming.audit_payload_dependencies;
                     INSERT INTO audit_payload_assets SELECT * FROM incoming.audit_payload_assets;
                     INSERT INTO audit_payload_asset_refs SELECT * FROM incoming.audit_payload_asset_refs;",
                )?;
            }
            if schema >= 8 {
                tx.execute_batch(
                    "INSERT INTO audit_payload_removals SELECT * FROM incoming.audit_payload_removals;",
                )?;
            } else if schema == 7 {
                tx.execute_batch(
                    "INSERT INTO audit_payload_removals SELECT * FROM audit_payload_removal_history;",
                )?;
            }
            if schema >= 9 {
                tx.execute_batch(
                    "INSERT INTO discarded_draft_uploads SELECT * FROM incoming.discarded_draft_uploads;",
                )?;
            }
            if schema >= 14 {
                tx.execute_batch(
                    "INSERT OR IGNORE INTO asset_fingerprints SELECT * FROM incoming.asset_fingerprints;",
                )?;
            }
            if schema >= 20 {
                tx.execute_batch(
                    "INSERT INTO traffic_days SELECT * FROM incoming.traffic_days;
                     INSERT INTO traffic_dirty SELECT * FROM incoming.traffic_dirty;",
                )?;
                tx.execute_batch(if schema >= 21 {
                    "INSERT INTO traffic_resource SELECT * FROM incoming.traffic_resource;
                     INSERT INTO traffic_totals SELECT * FROM incoming.traffic_totals;"
                } else {
                    "INSERT INTO traffic_resource(id,uuid,action,sent) SELECT * FROM incoming.traffic_resource;
                     INSERT INTO traffic_totals SELECT X'',day,totals FROM traffic_days WHERE totals IS NOT NULL;"
                })?;
            }
            set(&tx, "checkpoint", checkpoint)?;
            set(&tx, "term", sender_term)?;
            if let Some(origin) = local(&tx, "public_origin")? {
                crate::publication::rebuild(&tx, &origin)?;
            }
            Ok(())
        };
        let result = load();
        if result.is_ok() {
            tx.commit()?;
            self.validators.invalidate();
        } else {
            tx.rollback()?;
        }
        conn.execute("DETACH DATABASE incoming", [])?;
        result?;
        position(&conn)
    }

    pub fn checkpoint_backup(&self, destination: &Path) -> Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)
            .context("Reserve a new backup destination")?;
        if let Err(error) = self.make_snapshot(destination) {
            let _ = std::fs::remove_file(destination);
            return Err(error);
        }
        Ok(())
    }

    pub fn add_asset(
        &self,
        actor: &str,
        file: &mut File,
        expected: Option<&str>,
        mime: &str,
    ) -> Result<String> {
        self.add_asset_for_draft(actor, file, expected, mime, None)
    }

    pub fn add_asset_for_draft(
        &self,
        actor: &str,
        file: &mut File,
        expected: Option<&str>,
        mime: &str,
        draft: Option<&str>,
    ) -> Result<String> {
        let sha3 =
            expected.map_or_else(|| mime.starts_with("image/"), |digest| digest.len() == 128);
        let (digest, fingerprint) = asset_hash(file, sha3)?;
        if let Some(expected) = expected {
            ensure!(expected == digest, "Asset checksum mismatch");
            let mut conn = self.lock()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure!(
                position(&tx)?.role == "spare",
                "Replication receiver is primary"
            );
            write_asset(&tx, &digest, mime, file)?;
            remember_fingerprint(&tx, &digest, &fingerprint)?;
            tx.commit()?;
        } else {
            let operation = if draft.is_some() {
                "upload draft asset"
            } else {
                "upload asset"
            };
            self.change(actor, operation, |tx| {
                crate::access::Access::load(tx, actor)?
                    .require(crate::access::Permission::Upload)?;
                if let Some(id) = draft {
                    let draft: model::Draft = crate::workflow::draft(tx, id)?.decode("draft")?;
                    crate::access::check(
                        draft.author == actor && draft.status == model::DraftStatus::Open,
                        "Upload to your open change set",
                    )?;
                }
                let added = write_asset(tx, &digest, mime, file)?;
                remember_fingerprint(tx, &digest, &fingerprint)?;
                let mut changes = if added {
                    vec![Operation::Asset {
                        digest: digest.clone(),
                    }]
                } else {
                    Vec::new()
                };
                if let Some(id) = draft {
                    changes.push(Operation::put(
                        "draft_asset",
                        &format!("{id}/{digest}"),
                        serde_json::json!({"draft":id,"asset":digest}),
                    )?);
                    if crate::workflow::settings(tx)?.save_metadata {
                        changes.push(crate::workflow::retained_edit(
                            id,
                            "upload",
                            serde_json::json!({"asset":digest,"mime":mime}),
                        )?);
                    }
                } else {
                    changes.push(Operation::put(
                        "account_asset",
                        &format!("{actor}/{digest}"),
                        serde_json::json!({"asset":digest}),
                    )?);
                }
                Ok((changes, ()))
            })?;
        }
        Ok(digest)
    }

    pub fn asset_mime(&self, digest: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        asset_mime(&conn, digest)
    }

    pub fn copy_asset(&self, digest: &str, output: impl Write) -> Result<(String, u64)> {
        let mut conn = self.read()?;
        let snapshot = conn.transaction()?;
        copy_asset_from(&snapshot, digest, output)
    }

    pub fn asset_fingerprint(&self, snapshot: &Connection, digest: &str) -> Result<String> {
        if digest.len() == 128 {
            return Ok(digest.to_owned());
        }
        let cached: Option<Vec<u8>> = snapshot
            .query_row(
                "SELECT sha3_512 FROM asset_fingerprints WHERE digest=?1
             UNION ALL SELECT sha3 FROM audit_payload_assets WHERE digest=?1 LIMIT 1",
                [digest],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(cached) = cached {
            return Ok(hex::encode(cached));
        }
        // Legacy assets are hashed once on demand. The blob is read from the
        // export snapshot before taking the writer lock to store the digest.
        let (_, fingerprint) = hash_asset(snapshot, digest)?;
        remember_fingerprint(&*self.lock()?, digest, &fingerprint)?;
        Ok(hex::encode(fingerprint))
    }
}

fn remember_fingerprint(conn: &Connection, digest: &str, fingerprint: &[u8; 64]) -> Result<()> {
    if digest.len() == 64 {
        conn.execute(
            "INSERT OR IGNORE INTO asset_fingerprints(digest, sha3_512)
             SELECT digest, ?2 FROM assets WHERE digest=?1",
            params![digest, fingerprint.as_slice()],
        )?;
    }
    Ok(())
}

pub(crate) struct AssetInfo {
    pub mime: String,
    pub size: u64,
    pub lepton: bool,
}

pub(crate) fn asset_info(conn: &Connection, digest: &str) -> Result<(i64, AssetInfo)> {
    let (rowid, mime, size, lepton): (i64, String, u64, bool) = conn
        .query_row(
            "SELECT rowid,mime,COALESCE(jpeg_original_size,length(data)),jpeg_storage='lepton'
             FROM assets WHERE digest=?1",
            [digest],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .context("Asset not found")?;
    Ok((rowid, AssetInfo { mime, size, lepton }))
}

pub(crate) fn hash_asset(conn: &Connection, digest: &str) -> Result<(u64, [u8; 64])> {
    let mut writer = muni_audit_protocol::HashWriter::new(std::io::sink());
    copy_asset_from(conn, digest, &mut writer)?;
    let (_, fingerprint) = writer.finish();
    Ok((fingerprint.length, fingerprint.digest))
}

pub fn copy_asset_from(
    conn: &Connection,
    digest: &str,
    mut output: impl Write,
) -> Result<(String, u64)> {
    let (rowid, info) = asset_info(conn, digest)?;
    let mut blob = conn.blob_open(DatabaseName::Main, "assets", "data", rowid, true)?;
    if info.lepton {
        crate::jpeg_storage::decode(&mut std::io::BufReader::new(blob), &mut output)?;
    } else {
        ensure!(
            std::io::copy(&mut blob, &mut output)? == info.size,
            "Stored asset length changed"
        );
    }
    Ok((info.mime, info.size))
}

fn connect(path: &Path) -> Result<Connection> {
    connect_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
}

fn connect_with_flags(path: &Path, flags: OpenFlags) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")?;
    Ok(conn)
}

pub fn asset_mime(conn: &Connection, digest: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT mime FROM assets WHERE digest=?1", [digest], |row| {
            row.get(0)
        })
        .optional()?)
}

fn apply(conn: &Connection, event: &mut Event, signer: Option<&Signer>) -> Result<()> {
    audit::apply(conn, event)?;
    let mut emergency_action = None;
    for change in &event.changes {
        match change {
            Operation::Put { kind, id, value } => {
                if matches!(kind.as_str(), "traffic_hour" | "traffic_day") {
                    crate::traffic::apply(conn, kind, id, value, event.audit.as_ref())?;
                    continue;
                }
                if kind == "settings"
                    && id == "site"
                    && object(conn, "emergency", "site")?.is_none()
                {
                    let previous = crate::workflow::settings(conn)?;
                    let next: model::Settings = model::decode(value.clone(), "settings")?;
                    if previous.emergency != next.emergency {
                        emergency_action = Some((
                            match (
                                previous.emergency.as_ref().filter(|m| m.active),
                                next.emergency.as_ref().filter(|m| m.active),
                            ) {
                                (None, Some(_)) => "Activated",
                                (Some(_), None) => "Ended",
                                _ => "Updated",
                            },
                            false,
                        ));
                    }
                }
                if kind == "emergency" && id == "site" {
                    let previous = crate::workflow::settings(conn)?;
                    let next: crate::emergency::Publication =
                        model::decode(value.clone(), "emergency")?;
                    emergency_action = Some((
                        match (
                            previous.emergency.as_ref().is_some_and(|m| m.active),
                            next.message.active,
                        ) {
                            (false, true) => "Activated",
                            (true, false) => "Ended",
                            _ => "Updated",
                        },
                        true,
                    ));
                    conn.execute(
                        "INSERT OR IGNORE INTO search_dirty(kind,id) VALUES ('settings','site')",
                        [],
                    )?;
                    if next.message.active {
                        for image in next.message.images {
                            conn.execute(
                                "INSERT OR IGNORE INTO published_asset_digests(digest) VALUES (?1)",
                                [&image.asset],
                            )?;
                        }
                    }
                }
                conn.execute(
                    "INSERT INTO objects VALUES (?1, ?2, ?3, ?4) ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value, revision=excluded.revision",
                    params![kind, id, serde_json::to_string(value)?, event.seq],
                )?;
            }
            Operation::Delete { kind, id } => {
                if kind == "discarded_upload" {
                    conn.execute("DELETE FROM assets WHERE digest=?1", [id])?;
                    conn.execute(
                        "INSERT OR IGNORE INTO discarded_draft_uploads VALUES (?1)",
                        [id],
                    )?;
                } else {
                    conn.execute(
                        "DELETE FROM objects WHERE kind=?1 AND id=?2",
                        params![kind, id],
                    )?;
                }
            }
            Operation::Asset { digest } => ensure!(
                asset_mime(conn, digest)?.is_some()
                    || (event.operation == "upload draft asset"
                        && event.expired_uploads.contains(digest)),
                "Missing asset {digest}"
            ),
        }
    }
    if audit::captures_site(event)
        && let Some(batch) = &mut event.audit
    {
        crate::payload::apply(conn, batch, signer)?;
    }
    conn.execute(
        "INSERT INTO events VALUES (?1, ?2, ?3)",
        params![event.seq, event.term, journal_event(event)?.to_string()],
    )?;
    if let Some((action, direct)) = emergency_action {
        if direct {
            let author = object(conn, "account", &event.actor)?
                .map(|object| object.decode::<model::Account>("account"))
                .transpose()?
                .map_or_else(String::new, |account| account.public_attribution);
            conn.execute(
                "INSERT INTO public_history VALUES (?1,'emergency','site',?2,?3,?4,'')",
                params![event.seq, action, event.time, author],
            )?;
        } else {
            conn.execute(
                "INSERT INTO public_history
                 SELECT sequence,'emergency','site',?2,published_at,author,approver FROM public_history
                 WHERE sequence=?1 AND kind='settings' AND id='site'",
                params![event.seq, action],
            )?;
        }
    }
    let publication: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM public_history WHERE sequence=?1)",
        [event.seq],
        |row| row.get(0),
    )?;
    if publication && let Some(origin) = local(conn, "public_origin")? {
        crate::publication::rebuild(conn, &origin)?;
    }
    set(conn, "checkpoint", event.seq)
}

fn journal_event(event: &Event) -> Result<Value> {
    let mut value = serde_json::to_value(event)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("expired_uploads");
    }
    Ok(value)
}

fn asset_hash(file: &mut File, sha3: bool) -> Result<(String, [u8; 64])> {
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.update(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    file.seek(SeekFrom::Start(0))?;
    if sha3 {
        let (_, digest) = muni_audit_protocol::hash_reader(file)?;
        file.seek(SeekFrom::Start(0))?;
        return Ok((hex::encode(digest), digest));
    }
    let mut hash = muni_audit_protocol::HashWriter::new(HashWriter(Sha256::new()));
    std::io::copy(file, &mut hash)?;
    file.seek(SeekFrom::Start(0))?;
    let (legacy, fingerprint) = hash.finish();
    Ok((hex::encode(legacy.0.finalize()), fingerprint.digest))
}

pub fn sniff(file: &mut File) -> Result<&'static str> {
    file.seek(SeekFrom::Start(0))?;
    let mut signature = Vec::new();
    // Twelve bytes cover the longest signature among these file formats.
    (&mut *file).take(12).read_to_end(&mut signature)?;
    file.seek(SeekFrom::Start(0))?;
    match signature.as_slice() {
        [b'%', b'P', b'D', b'F', b'-', ..] => Ok("application/pdf"),
        [137, b'P', b'N', b'G', 13, 10, 26, 10, ..] => Ok("image/png"),
        [255, 216, 255, ..] => Ok("image/jpeg"),
        [0, 0, 1, 0, ..] => {
            // Inspect the directory and the selected embedded PNG or bitmap.
            let result = image::ImageReader::with_format(
                std::io::BufReader::new(&mut *file),
                image::ImageFormat::Ico,
            )
            .into_dimensions();
            file.seek(SeekFrom::Start(0))?;
            result.context("Invalid ICO file")?;
            Ok("image/x-icon")
        }
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Ok("image/webp"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Ok("image/gif"),
        _ => bail!("Use a PDF, PNG, JPEG, WebP, GIF, or ICO"),
    }
}

pub(crate) fn write_asset(
    conn: &Connection,
    digest: &str,
    mime: &str,
    file: &mut File,
) -> Result<bool> {
    if asset_mime(conn, digest)?.is_some() {
        return Ok(false);
    }
    // SQLite incremental BLOB I/O addresses blob lengths with signed 32-bit integers.
    let size = i32::try_from(file.metadata()?.len())
        .context("File exceeds SQLite's BLOB address range")?;
    conn.execute(
        "INSERT INTO assets(digest, mime, data) VALUES (?1, ?2, zeroblob(?3))",
        params![digest, mime, size],
    )?;
    write_asset_blob(conn, conn.last_insert_rowid(), file, size)?;
    Ok(true)
}

pub(crate) fn write_asset_blob(
    conn: &Connection,
    rowid: i64,
    file: &mut File,
    size: i32,
) -> Result<()> {
    let mut blob = conn.blob_open(DatabaseName::Main, "assets", "data", rowid, false)?;
    file.seek(SeekFrom::Start(0))?;
    let written = std::io::copy(file, &mut blob)?;
    ensure!(
        written == u64::try_from(size)?,
        "Upload changed while it was being stored"
    );
    blob.close()?;
    Ok(())
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn interrupted_migration_is_atomic_and_retryable() -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        let original = MIGRATIONS[0];
        migrate_versions(&mut conn, &[original])?;
        let failed = migrate_versions(
            &mut conn,
            &[
                original,
                "CREATE TABLE backfill(id TEXT PRIMARY KEY); INSERT INTO backfill VALUES ('a'), ('a');",
            ],
        );
        assert!(failed.is_err());
        assert_eq!(
            conn.query_row("SELECT max(version) FROM migrations", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='backfill'",
                [],
                |row| row.get::<_, i64>(0)
            )?,
            0
        );
        migrate(&mut conn)?;
        migrate(&mut conn)?;
        assert_eq!(
            conn.query_row("SELECT max(version) FROM migrations", [], |row| row
                .get::<_, usize>(0))?,
            MIGRATIONS.len()
        );
        Ok(())
    }

    #[test]
    fn upgraded_spare_can_apply_older_primary_delta() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let spare_path = dir.path().join("spare.sqlite3");
        let mut old = connect(&spare_path)?;
        migrate_versions(&mut old, &[MIGRATIONS[0]])?;
        set(&old, "role", "spare")?;
        set(&old, "term", 1)?;
        set(&old, "checkpoint", 1)?;
        drop(old);
        let spare = Store::open(spare_path, "spare")?;
        let event_from_v1 = serde_json::from_str::<Event>(
            r#"{"protocol":1,"seq":2,"term":1,"time":"2026-12-05T00:00:00Z","actor":"clerk","operation":"publish","changes":[{"op":"put","kind":"page","id":"4159262f-8304-4778-a60f-71b1dcf0a31c","value":{"slug":"home","title":{"en":"Town home"},"rows":[]}}]}"#,
        )?;
        assert_eq!(spare.receive(&event_from_v1, 1)?, 2);
        let site = spare.lock()?;
        assert_eq!(list(&site, "page")?[0].value["title"]["en"], "Town home");
        Ok(())
    }

    #[test]
    fn staff_access_upgrade_remembers_previously_published_assets() -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        let previous = &MIGRATIONS[..9];
        migrate_versions(&mut conn, previous)?;
        let historical = "a".repeat(128);
        let working = "b".repeat(128);
        conn.execute(
            "INSERT INTO events VALUES(1,1,?1)",
            [serde_json::json!({"operation":"approve","changes":[
                {"op":"put","kind":"document","value":{"asset":historical}},
                {"op":"put","kind":"edit","value":{"value":{"asset":working}}},
            ]})
            .to_string()],
        )?;
        migrate(&mut conn)?;
        let remembered = |digest: &str| -> Result<bool> {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM published_asset_digests WHERE digest=?1)",
                [digest],
                |row| row.get(0),
            )?)
        };
        assert!(remembered(&historical)?);
        assert!(!remembered(&working)?);
        let current = "c".repeat(128);
        let replacement = "d".repeat(128);
        let value = |digest: &str| serde_json::json!({"asset":digest}).to_string();
        conn.execute(
            "INSERT INTO objects VALUES('document','report',?1,2)",
            [value(&current)],
        )?;
        conn.execute(
            "UPDATE objects SET value=?1 WHERE kind='document' AND id='report'",
            [value(&replacement)],
        )?;
        conn.execute(
            "DELETE FROM objects WHERE kind='document' AND id='report'",
            [],
        )?;
        assert!(remembered(&current)?);
        assert!(remembered(&replacement)?);
        Ok(())
    }
}
