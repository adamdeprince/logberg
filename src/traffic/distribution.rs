//! Absolute hourly checkpoints make replay, promotion and mid-hour restarts safe.
//! Daily reports use a separate dictionary cursor so chain-only witnesses can
//! reconstruct daily counts without ever receiving the private hourly journal.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use muni_audit_protocol::{Action, SIGNATURE_BYTES, wire::MAX_FRAME};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::storage::{HOURS, unpack};
use crate::{
    audit,
    store::{Event, Operation, Store},
};
use muni_audit_protocol::traffic::{self, NAMES, pack};

pub(super) fn daily(counts: &[u64]) -> Result<Vec<u64>> {
    let (rows, remainder) = counts.as_chunks::<HOURS>();
    ensure!(remainder.is_empty(), "Incomplete day of hourly counts");
    rows.iter()
        .map(|row| {
            row.iter().try_fold(0u64, |sum, n| {
                sum.checked_add(*n).context("Daily traffic overflow")
            })
        })
        .collect()
}

pub(super) fn load(db: &Connection, day: i64) -> Result<Option<Vec<u64>>> {
    db.query_row(
        "SELECT resources,compressed,counts FROM traffic_days WHERE day=?",
        [day],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()?
    .map(|(size, compressed, data)| unpack(size, compressed, data))
    .transpose()
}

pub(super) fn totals(
    db: &Connection,
    values: Vec<u64>,
    documents: bool,
) -> Result<std::collections::HashMap<super::Host, super::SiteCounts>> {
    let mut sites = std::collections::HashMap::<super::Host, super::SiteCounts>::new();
    let mut stmt = db.prepare("SELECT host,action,uuid FROM traffic_resource ORDER BY id")?;
    let mut rows = stmt.query([])?;
    for n in values {
        let row = rows.next()?.context("Missing resource")?;
        if n == 0 {
            continue;
        }
        let host = super::Host::from_bytes(row.get_ref(0)?.as_blob()?)?;
        let action = row.get_ref(1)?.as_str()?;
        let i = NAMES
            .iter()
            .position(|a| *a == action)
            .context("Invalid traffic action")?;
        sites.try_reserve(1)?;
        let site = sites.entry(host).or_default();
        site.totals[i] = site.totals[i]
            .checked_add(n)
            .context("Daily total overflow")?;
        if documents && i > 0 {
            site.documents.try_reserve(1)?;
            site.documents
                .entry(uuid::Uuid::from_bytes(row.get(2)?))
                .or_default()[i - 1] = n;
        }
    }
    Ok(sites)
}

fn cursor(db: &Connection, public: bool) -> Result<usize> {
    let sql = if public && audit::identity(db)?.is_none() {
        "SELECT coalesce(max(resources),0) FROM traffic_days WHERE totals IS NOT NULL"
    } else if public {
        "SELECT coalesce(max(resources),0) FROM traffic_days WHERE witness IS NOT NULL"
    } else {
        "SELECT coalesce(max(id),0) FROM traffic_resource WHERE sent=1"
    };
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}

// Two big-endian u64 dictionary lengths, one compression flag, newly
// introduced (UUID, scoped action, optional virtual host UUID) keys, then unsigned LEB128 values.
fn encode(db: &Connection, public: bool, values: &[u64]) -> Result<String> {
    let prefix = cursor(db, public)?.min(values.len());
    let (compressed, bytes) = pack(values)?;
    let mut block = Vec::new();
    let length = (values.len() - prefix)
        .checked_mul(17)
        .and_then(|n| n.checked_add(17))
        .and_then(|n| n.checked_add(bytes.len()))
        .context("Traffic block too large")?;
    block.try_reserve_exact(length)?;
    block.extend(u64::try_from(prefix)?.to_be_bytes());
    block.extend(u64::try_from(values.len())?.to_be_bytes());
    block.push(u8::from(compressed));
    let mut stmt = db.prepare(
        "SELECT uuid,action,host FROM traffic_resource WHERE id>? AND id<=? ORDER BY id",
    )?;
    let mut rows = stmt.query(params![prefix, values.len()])?;
    while let Some(row) = rows.next()? {
        let uuid = row.get_ref(0)?.as_blob()?;
        block.try_reserve(uuid.len())?;
        block.extend_from_slice(uuid);
        let action = row.get_ref(1)?.as_str()?;
        super::Host::from_bytes(row.get_ref(2)?.as_blob()?)?.encode(
            &mut block,
            u8::try_from(
                NAMES
                    .iter()
                    .position(|name| *name == action)
                    .context("Traffic action")?,
            )?,
        )?;
    }
    block.try_reserve(bytes.len())?;
    block.extend(bytes);
    Ok(B64.encode(block))
}

fn decode(db: &Connection, public: bool, value: &Value) -> Result<Vec<u64>> {
    let bytes = B64.decode(value.as_str().context("Missing traffic data")?)?;
    let known = cursor(db, public)?;
    let values = traffic::decode_scoped(&bytes, known, |id, host, uuid, action| {
        let args = params![id, uuid.as_bytes(), action, host.bytes()];
        if !public {
            db.prepare_cached(
                "INSERT OR IGNORE INTO traffic_resource(id,uuid,action,host) VALUES (?,?,?,?)",
            )?
            .execute(args)?;
        }
        db.prepare_cached(
            "SELECT 1 FROM traffic_resource WHERE id=? AND uuid=? AND action=? AND host=?",
        )?
        .query_row(args, |_| Ok(()))
        .context("Conflicting traffic dictionary")?;
        Ok(())
    })?;
    if !public && values.len() > known {
        db.execute(
            "UPDATE traffic_resource SET sent=1 WHERE id>? AND id<=?",
            params![known, values.len()],
        )?;
    }
    Ok(values)
}

pub(super) fn rollover(store: &Store, now: i64, stopping: bool) -> Result<()> {
    let today = now.div_euclid(HOURS as i64);
    loop {
        let changed = store.change("system", "checkpoint traffic", |tx| {
            let hour = tx.query_row(
                "SELECT min(hour) FROM traffic_dirty WHERE hour<? OR (? AND hour=?)",
                params![now, stopping, now],
                |r| r.get::<_, Option<i64>>(0),
            )?;
            let Some(hour) = hour else {
                return Ok((vec![], false));
            };
            let counts = load(tx, hour.div_euclid(HOURS as i64))?.context("Missing traffic day")?;
            let slot = hour.rem_euclid(HOURS as i64) as usize;
            let column: Vec<_> = counts.into_iter().skip(slot).step_by(HOURS).collect();
            let op = Operation::put(
                "traffic_hour",
                &hour.to_string(),
                encode(tx, false, &column)?,
            )?;
            Ok((vec![op], true))
        })?;
        if !changed {
            break;
        }
    }
    loop {
        let changed = store.change("system", "publish daily traffic", |tx| {
            let day = tx.query_row(
                "SELECT min(day) FROM traffic_days WHERE day<? AND totals IS NULL",
                [today],
                |r| r.get::<_, Option<i64>>(0),
            )?;
            let Some(day) = day else {
                return Ok((vec![], false));
            };
            let values = daily(&load(tx, day)?.context("Missing traffic day")?)?;
            let op = Operation::put("traffic_day", &day.to_string(), encode(tx, true, &values)?)?;
            Ok((vec![op], true))
        })?;
        if !changed {
            break;
        }
    }
    Ok(())
}

pub(crate) fn apply(
    db: &Connection,
    kind: &str,
    id: &str,
    value: &Value,
    audit: Option<&audit::Batch>,
) -> Result<()> {
    let public = kind == "traffic_day";
    let period: i64 = id.parse()?;
    let values = decode(db, public, value)?;
    if public {
        let counts = load(db, period)?.context("Missing hourly checkpoints")?;
        ensure!(
            daily(&counts)? == values,
            "Daily traffic disagrees with hourly checkpoints"
        );
        let sites = totals(db, values, false)?;
        let mut totals = [0u128; NAMES.len()];
        for (host, site) in sites {
            for (sum, n) in totals.iter_mut().zip(site.totals) {
                *sum += u128::from(n);
            }
            db.prepare_cached("INSERT INTO traffic_totals(host,day,totals) VALUES (?,?,?)")?
                .execute(params![
                    host.bytes(),
                    period,
                    serde_json::to_string(&site.totals)?
                ])?;
        }
        let witness = if audit.is_some() {
            Some(
                audit::head(db)?
                    .context("Missing audit head")?
                    .0
                    .to_be_bytes(),
            )
        } else {
            None
        };
        ensure!(
            db.execute(
                "UPDATE traffic_days SET totals=?, witness=? WHERE day=? AND totals IS NULL",
                params![serde_json::to_string(&totals)?, witness, period]
            )? == 1,
            "Traffic day already closed"
        );
    } else {
        ensure!(audit.is_none(), "Unexpected public hourly checkpoint");
        let day = period.div_euclid(HOURS as i64);
        let slot = period.rem_euclid(HOURS as i64) as usize;
        let mut counts = load(db, day)?.unwrap_or_default();
        let len = values
            .len()
            .checked_mul(HOURS)
            .context("Traffic day too large")?;
        ensure!(counts.len() <= len, "Traffic dictionary shrank");
        counts.try_reserve(len - counts.len())?;
        counts.resize(len, 0);
        for (cell, n) in counts.iter_mut().skip(slot).step_by(HOURS).zip(values) {
            *cell = n;
        }
        let (compressed, data) = pack(&counts)?;
        ensure!(db.execute("INSERT INTO traffic_days(day,resources,compressed,counts) VALUES (?,?,?,?)
            ON CONFLICT(day) DO UPDATE SET counts=excluded.counts,compressed=excluded.compressed,resources=excluded.resources WHERE totals IS NULL",
            params![day,len/HOURS,compressed,data])?==1,"Checkpoint after daily publication");
        db.execute("DELETE FROM traffic_dirty WHERE hour=?", [period])?;
    }
    Ok(())
}

pub(crate) fn actions(entry: &Event, actions: &mut Vec<Action>) -> Result<()> {
    for op in &entry.changes {
        if let Operation::Put { kind, id, value } = op
            && kind == "traffic_day"
        {
            ensure!(
                entry.changes.len() == 1,
                "A daily traffic report must stand alone"
            );
            let day = id.parse()?;
            let bytes = B64.decode(value.as_str().context("Expected traffic data")?)?;
            // Reserve the protocol's checkpoint and envelope space, just as
            // editorial fragments do. All fragments share one signature.
            let parts = bytes.chunks(MAX_FRAME - SIGNATURE_BYTES - 512);
            let count = parts.len();
            for (i, data) in parts.enumerate() {
                actions.push(Action::DailyTraffic {
                    day,
                    part: u64::try_from(i)?,
                    last: i + 1 == count,
                    data: data.to_vec(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traffic::{Batch, Resource, storage};
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    use uuid::Uuid;

    fn copy_events(primary: &Store, spare: &Store) -> Result<()> {
        while let Some(event) = primary.next(spare.position()?.checkpoint)? {
            let term = primary.position()?.term;
            spare.receive(&event, term)?;
            spare.receive(&event, term)?;
        }
        Ok(())
    }

    async fn get(router: &Router, path: &str) -> Result<Vec<u8>> {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty())?)
            .await?;
        ensure!(
            response.status().is_success(),
            "GET {path} failed with {}",
            response.status()
        );
        Ok(to_bytes(response.into_body(), usize::MAX).await?.to_vec())
    }

    #[tokio::test]
    async fn signed_days_survive_snapshot_delta_restart_promotion_and_witness_import() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("primary.sqlite3");
        let replica = tmp.path().join("spare.sqlite3");
        crate::sovereignty::create(&path, "admin", None, None)?;
        let mut primary = Store::open(path.clone(), "primary")?;
        let signer = audit::provider().generate(&tmp.path().join("key.pem"))?;
        let identity = primary.init_audit(&signer, Uuid::new_v4())?;
        primary.configure_audit_signer(Some(signer.clone()))?;
        let before = audit::head(&primary.read()?)?;
        let page = Resource {
            host: Default::default(),
            id: Uuid::new_v4(),
            action: "page",
        };
        let doc = Resource {
            host: Default::default(),
            id: Uuid::new_v4(),
            action: "original",
        };
        let scope = traffic::Host::Virtual(Uuid::new_v4());
        let other = Resource {
            host: scope,
            ..page
        };
        let main = Resource {
            host: traffic::Host::Primary,
            ..page
        };
        let mut batch = Batch::from([((22, page), 1000), ((22, other), 213), ((22, main), 303)]);
        for _ in 0..600 {
            batch.insert(
                (
                    22,
                    Resource {
                        host: Default::default(),
                        id: Uuid::new_v4(),
                        action: "document",
                    },
                ),
                1,
            );
        }
        storage::save(&mut *primary.lock()?, &batch)?;
        let checkpoint = primary.position()?.checkpoint;
        rollover(&primary, 22, false)?;
        assert_eq!(checkpoint, primary.position()?.checkpoint);
        let snapshot = tmp.path().join("seed");
        primary.make_snapshot(&snapshot)?;
        let mut spare = Store::open(replica, "spare")?;
        spare.seed(&snapshot, primary.position()?.term)?;
        rollover(&primary, 22, true)?;
        drop(primary);
        let mut primary = Store::open(path.clone(), "primary")?;
        primary.configure_audit_signer(Some(signer.clone()))?;
        storage::save(
            &mut *primary.lock()?,
            &Batch::from([((22, page), 3), ((23, doc), 4)]),
        )?;
        rollover(&primary, 23, false)?;
        copy_events(&primary, &spare)?;
        assert_eq!(audit::head(&spare.read()?)?, before);
        assert_eq!(audit::head(&primary.read()?)?, before);
        let public = crate::public_router(crate::tests::app(primary.clone())?);
        assert_eq!(
            get(&public, "/exports/traffic.csv").await?,
            b"date_utc,uuid,action,count\n"
        );
        rollover(&primary, 24, false)?;
        let daily_head = audit::head(&primary.read()?)?;
        assert!(daily_head.unwrap().0 > before.unwrap().0 + 1);
        rollover(&primary, 24, false)?;
        assert_eq!(daily_head, audit::head(&primary.read()?)?);
        copy_events(&primary, &spare)?;
        assert_eq!(daily_head, audit::head(&spare.read()?)?);
        let mut original = Vec::new();
        storage::report(&path, &mut original)?;
        let mut copied = Vec::new();
        storage::report(&spare.path, &mut copied)?;
        assert_eq!(original, copied);
        let html = String::from_utf8(get(&public, "/traffic.html").await?)?;
        assert!(
            html.contains("1970-01-01")
                && html.contains("<dd>1003</dd>")
                && html.contains("<dd>600</dd>")
                && html.contains("<dd>4</dd>")
        );
        let data = serde_json::from_slice::<Value>(&get(&public, "/exports/site.json").await?)?;
        assert!(
            data["collections"]
                .as_object()
                .unwrap()
                .values()
                .any(|v| v[0]["pages"] == 1003)
        );
        let checkpoint = primary.position()?.checkpoint;
        storage::save(
            &mut *primary.lock()?,
            &Batch::from([((24, page), 5), ((25, page), 99)]),
        )?;
        rollover(&primary, 25, false)?;
        assert_eq!(checkpoint + 1, primary.position()?.checkpoint);
        copy_events(&primary, &spare)?;
        drop(public);
        drop(primary);
        spare.promote()?;
        spare.configure_audit_signer(Some(signer))?;
        storage::save(&mut *spare.lock()?, &Batch::from([((25, doc), 7)]))?;
        rollover(&spare, 48, false)?;
        let public = crate::public_router(crate::tests::app(spare.clone())?);
        let csv = get(&public, "/exports/traffic.csv").await?;
        let text = std::str::from_utf8(&csv)?;
        assert!(text.contains(&format!("1970-01-02,{},page,5", page.id)));
        assert!(text.contains(&format!("1970-01-02,{},original,7", doc.id)));
        let archive = get(&public, "/audit/export").await?;
        let mut witness = muni_witness::Log::open_write(&tmp.path().join("witness"), identity)?;
        muni_witness::import(&mut witness, archive.as_slice()).await?;
        let mut independent = Vec::new();
        muni_witness::traffic_report(&witness, &mut independent)?;
        assert_eq!(csv, independent);
        for (host, count) in [(scope, 213), (traffic::Host::Primary, 303)] {
            let mut export = Vec::new();
            muni_witness::traffic_report_for(&witness, &mut export, host)?;
            assert_eq!(
                String::from_utf8(export)?,
                format!(
                    "date_utc,uuid,action,count\n1970-01-01,{},page,{count}\n",
                    page.id
                )
            );
            let mut summaries = Vec::new();
            crate::traffic::rows(&spare.read()?, host, |row, _| {
                summaries.push(row);
                Ok(())
            })?;
            assert_eq!(summaries.len(), 1);
            assert_eq!(summaries[0]["pages"], count);
        }
        Ok(())
    }
}
