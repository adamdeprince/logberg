use crate::{
    model::{self, Record, Text},
    store::{Operation, Store},
    workflow::{self, Proposed},
};
use anyhow::{Context, Result, ensure};
use muni_audit_protocol::Signer;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

pub fn create(
    destination: &Path,
    staff: &str,
    password: Option<&str>,
    signer: Option<Signer>,
    clerk: &str,
    origin: &str,
    publish: impl FnOnce(&Store, &str) -> Result<()>,
) -> Result<()> {
    ensure!(
        !destination.try_exists()?,
        "Choose a new database file. {} already exists",
        destination.display()
    );
    ensure!(
        model::slug(staff),
        "Use a lowercase staff username with hyphens"
    );
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let work = tempfile::tempdir_in(parent)?;
    let mut store = Store::open(work.path().join("demo.sqlite3"), "primary")?;
    if let Some(signer) = &signer {
        store.init_audit(signer, uuid::Uuid::new_v4())?;
    }
    store.configure_audit_signer(signer)?;
    let mut random = [0; 32]; // 256 bits of entropy for the undisclosed demo password.
    let generated = if password.is_none() {
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| anyhow::anyhow!("Could not generate a demonstration account password"))?;
        Some(hex::encode(random))
    } else {
        None
    };
    workflow::bootstrap(&store, staff, password.or(generated.as_deref()))?;
    store.change(staff, "set demo public attribution", |tx| {
        let mut account: model::Account = crate::store::object(tx, "account", staff)?
            .context("Missing demo clerk")?
            .decode("account")?;
        account.public_attribution = clerk.into();
        Ok((vec![Operation::put("account", staff, account)?], ()))
    })?;
    store.configure_public_files(&crate::env_value("MUNI_PUBLIC_ORIGIN", origin))?;
    publish(&store, staff)?;
    let snapshot = tempfile::NamedTempFile::new_in(parent)?;
    store.make_snapshot(snapshot.path())?;
    // Ship a standalone snapshot that can also be inspected on read-only media.
    // The server switches it to WAL when it opens a working copy.
    let mode: String = rusqlite::Connection::open(snapshot.path())?.query_row(
        "PRAGMA journal_mode=DELETE",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        mode == "delete",
        "Could not finalize the standalone demo database"
    );
    snapshot.as_file().sync_all()?;
    snapshot
        .persist_noclobber(destination)
        .with_context(|| format!("Installing demo at {}", destination.display()))?;
    Ok(())
}

pub fn proposal(kind: &str, target: String, value: impl Serialize) -> Result<Proposed> {
    Ok(Proposed {
        kind: kind.into(),
        target,
        value: Some(serde_json::to_value(value)?),
        observed_revision: None,
    })
}

pub fn record(
    widget: &str,
    title: Text,
    when: (&str, &str),
    fields: impl IntoIterator<Item = (&'static str, Value)>,
) -> Result<Proposed> {
    proposal(
        "record",
        model::id(),
        Record {
            widget: widget.into(),
            title,
            date: when.0.into(),
            occurred_time: Some(when.1.into()),
            cancelled: false,
            fields: fields
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        },
    )
}
