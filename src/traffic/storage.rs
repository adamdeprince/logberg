use std::{io::Write, path::Path, sync::mpsc, thread, time::Duration};

use anyhow::{Context, Result, ensure};
use muni_audit_protocol::traffic::{pack, unpack_values};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use super::{Batch, Counters, distribution};
use crate::store::{self, Store};

// Import the old local statistics once. Leave the source untouched.
fn import(store: &Store) -> Result<()> {
    let path = store.path.with_added_extension("traffic.sqlite3");
    if !path.try_exists()? {
        return Ok(());
    }
    let mut db = store.lock()?;
    if store::local(&db, "traffic_imported")?.is_some()
        || db.query_row("SELECT EXISTS(SELECT 1 FROM traffic_days)", [], |r| {
            r.get::<_, bool>(0)
        })?
    {
        return Ok(());
    }
    db.execute(
        "ATTACH DATABASE ? AS legacy",
        [path.to_str().context("Invalid traffic path")?],
    )?;
    let result = (|| -> Result<()> {
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO traffic_resource(id,uuid,action) SELECT id,uuid,action FROM legacy.resource;
             INSERT INTO traffic_days(day,resources,compressed,counts) SELECT day,resources,compressed,counts FROM legacy.days;"
        )?;
        {
            let mut query =
                tx.prepare("SELECT day,resources,compressed,counts FROM legacy.days")?;
            let mut days = query.query([])?;
            while let Some(row) = days.next()? {
                let day: i64 = row.get(0)?;
                let counts = unpack(row.get(1)?, row.get(2)?, row.get(3)?)?;
                for slot in 0..HOURS {
                    if counts.iter().skip(slot).step_by(HOURS).any(|n| *n > 0) {
                        let hour = day
                            .checked_mul(HOURS as i64)
                            .and_then(|n| n.checked_add(slot as i64))
                            .context("Invalid legacy traffic day")?;
                        tx.execute("INSERT INTO traffic_dirty VALUES (?)", [hour])?;
                    }
                }
            }
        }
        store::set(&tx, "traffic_imported", 1)?;
        tx.commit()?;
        Ok(())
    })();
    db.execute_batch("DETACH DATABASE legacy")?;
    result
}

fn checkpoint(
    store: &Store,
    counters: &Counters,
    pending: &mut Batch,
    stopping: bool,
    primary: &mut bool,
) -> Result<()> {
    if store.position()?.role != "primary" {
        *primary = false;
        return Ok(());
    }
    if !*primary {
        counters.resume(&store.read()?)?;
        *primary = true;
    }
    if !pending.is_empty() {
        save(&mut *store.lock()?, pending)?;
        pending.clear();
    }
    // Take the cutoff under the same lock as the request clock. A read that
    // arrives during a midnight checkpoint belongs to the next open day.
    let now = {
        let mut live = counters.live.lock().unwrap();
        std::mem::swap(pending, &mut live.batch);
        chrono::Utc::now().timestamp().div_euclid(3600)
    };
    if !pending.is_empty() {
        save(&mut *store.lock()?, pending)?;
        pending.clear();
    }
    distribution::rollover(store, now, stopping)
}

// One separate SQLite writer. The request path never waits for disk or zstd.
pub struct Writer {
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<Result<()>>,
}

impl Writer {
    pub fn start(store: Store, counters: Counters) -> Result<Self> {
        let mut primary = store.position()?.role == "primary";
        if primary {
            import(&store)?;
            counters.resume(&store.read()?)?;
        }
        let (stop, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("traffic".into())
            .spawn(move || {
                let mut pending = Batch::new();
                let mut stopping = false;
                loop {
                    let result =
                        checkpoint(&store, &counters, &mut pending, stopping, &mut primary);
                    if stopping {
                        return result;
                    }
                    if let Err(error) = result {
                        tracing::error!(%error, "Traffic checkpoint failed, will retry");
                    }
                    let now = chrono::Utc::now();
                    let delay = 60_000 - now.timestamp_millis().rem_euclid(60_000);
                    stopping = !matches!(
                        rx.recv_timeout(Duration::from_millis(delay as u64)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    );
                }
            })?;
        Ok(Self { stop, thread })
    }

    pub async fn stop(self) -> Result<()> {
        let _ = self.stop.send(());
        tokio::task::spawn_blocking(move || {
            self.thread
                .join()
                .map_err(|_| anyhow::anyhow!("Traffic writer panicked"))?
        })
        .await?
    }
}

// A UTC day has 24 hourly slots per append-only resource/action ID. New
// resources extend today's vector without changing the meaning of old days.
pub(super) const HOURS: usize = 24;

pub(super) fn unpack(resources: usize, compressed: bool, bytes: Vec<u8>) -> Result<Vec<u64>> {
    let length = resources
        .checked_mul(HOURS)
        .context("Traffic day too large")?;
    unpack_values(length, compressed, bytes)
}

pub(super) fn save(db: &mut Connection, batch: &Batch) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut days = std::collections::BTreeMap::new();
    let mut hours = std::collections::BTreeSet::new();
    for (&(hour, key), &count) in batch {
        let args = params![key.id.as_bytes(), key.action, key.host.bytes()];
        let id: usize = match tx
            .prepare_cached("SELECT id FROM traffic_resource WHERE uuid=? AND action=? AND host=?")?
            .query_row(args, |r| r.get(0))
            .optional()?
        {
            Some(id) => id,
            None => {
                tx.prepare_cached("INSERT INTO traffic_resource(uuid,action,host) VALUES (?,?,?)")?
                    .execute(args)?;
                tx.last_insert_rowid().try_into()?
            }
        };
        hours.insert(hour);
        let day = hour.div_euclid(HOURS as i64);
        let slot = hour.rem_euclid(HOURS as i64) as usize;
        let end = id.checked_mul(HOURS).context("Traffic index overflow")?;
        days.entry(day)
            .or_insert_with(Vec::new)
            .push((end, slot, count));
    }
    for hour in hours {
        tx.prepare_cached("INSERT OR IGNORE INTO traffic_dirty VALUES (?)")?
            .execute([hour])?;
    }
    for (day, increments) in days {
        let mut counts = distribution::load(&tx, day)?.unwrap_or_default();
        for (end, slot, count) in increments {
            if counts.len() < end {
                counts.try_reserve(end - counts.len())?;
                counts.resize(end, 0);
            }
            let n = &mut counts[end - HOURS + slot];
            *n = n.checked_add(count).context("Traffic count overflow")?;
        }
        let (compressed, bytes) = pack(&counts)?;
        let updated = tx.execute(
            "INSERT INTO traffic_days(day,resources,compressed,counts) VALUES (?,?,?,?)
             ON CONFLICT(day) DO UPDATE SET resources=excluded.resources,compressed=excluded.compressed,counts=excluded.counts WHERE totals IS NULL",
            params![day, counts.len() / HOURS, compressed, bytes],
        )?;
        ensure!(updated == 1, "Traffic day has already been published");
    }
    tx.commit()?;
    Ok(())
}

pub fn report(site: &Path, output: impl Write) -> Result<()> {
    let mut db = Connection::open_with_flags(site, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let legacy: bool = db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='traffic_days')",
        [],
        |r| r.get(0),
    )?;
    if legacy {
        db = Connection::open_with_flags(
            site.with_added_extension("traffic.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
    }
    let tx = db.transaction()?;
    let mut csv = csv::Writer::from_writer(output);
    let scoped = !legacy
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('traffic_resource') WHERE name='host')",
            [],
            |r| r.get::<_, bool>(0),
        )?
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM traffic_resource WHERE host!=X'')",
            [],
            |r| r.get::<_, bool>(0),
        )?;
    if scoped {
        csv.write_record(["hour_utc", "uuid", "action", "count", "host"])?;
    } else {
        csv.write_record(["hour_utc", "uuid", "action", "count"])?;
    }
    let mut keys = Vec::new();
    let mut resources = tx.prepare(if legacy {
        "SELECT id,uuid,action,X'' FROM resource ORDER BY id"
    } else if scoped {
        "SELECT id,uuid,action,host FROM traffic_resource ORDER BY id"
    } else {
        "SELECT id,uuid,action,X'' FROM traffic_resource ORDER BY id"
    })?;
    let mut rows = resources.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(
            row.get::<_, usize>(0)? == keys.len() + 1,
            "Missing traffic resource"
        );
        keys.push((
            Uuid::from_slice(row.get_ref(1)?.as_blob()?)?,
            row.get::<_, String>(2)?,
            super::Host::from_bytes(row.get_ref(3)?.as_blob()?)?,
        ));
    }
    let mut days = tx.prepare(if legacy {
        "SELECT day,resources,compressed,counts FROM days ORDER BY day"
    } else {
        "SELECT day,resources,compressed,counts FROM traffic_days ORDER BY day"
    })?;
    let mut rows = days.query([])?;
    while let Some(row) = rows.next()? {
        let day: i64 = row.get(0)?;
        let resources = row.get(1)?;
        ensure!(resources <= keys.len(), "Invalid resource count");
        let counts = unpack(resources, row.get(2)?, row.get(3)?)?;
        for slot in 0..HOURS {
            let timestamp = day
                .checked_mul(86400)
                .and_then(|t| t.checked_add(slot as i64 * 3600))
                .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                .context("Invalid traffic date")?
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            for ((id, action, host), count) in
                keys.iter().zip(counts.iter().skip(slot).step_by(HOURS))
            {
                if *count != 0 {
                    if scoped {
                        csv.serialize((&timestamp, id, action, count, host.to_string()))?;
                    } else {
                        csv.serialize((&timestamp, id, action, count))?;
                    }
                }
            }
        }
    }
    csv.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traffic::Resource;

    #[test]
    fn import_old_statistics_once_and_close_only_active_hours() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = dir.path().join("site.sqlite3");
        let store = Store::open(site.clone(), "primary")?;
        let legacy = Connection::open(site.with_added_extension("traffic.sqlite3"))?;
        legacy.execute_batch("CREATE TABLE resource(id INTEGER PRIMARY KEY, uuid BLOB, action TEXT);
            CREATE TABLE days(day INTEGER PRIMARY KEY, resources INTEGER, compressed INTEGER, counts BLOB);")?;
        let uuid = Uuid::new_v4();
        legacy.execute("INSERT INTO resource VALUES(1,?,'page')", [uuid.as_bytes()])?;
        let mut counts = vec![0; HOURS];
        counts[3] = 999;
        let (compressed, bytes) = pack(&counts)?;
        legacy.execute(
            "INSERT INTO days VALUES(0,1,?,?)",
            params![compressed, bytes],
        )?;
        drop(legacy);
        import(&store)?;
        import(&store)?;
        distribution::rollover(&store, 24, false)?;
        assert_eq!(store.position()?.checkpoint, 2);
        let mut csv = Vec::new();
        report(&site, &mut csv)?;
        assert_eq!(
            String::from_utf8(csv)?,
            format!("hour_utc,uuid,action,count\n1970-01-01T03:00:00Z,{uuid},page,999\n")
        );
        Ok(())
    }

    #[test]
    fn roundtrip_and_corrupt_blocks() -> Result<()> {
        let mut input = vec![0; HOURS * 10000];
        input[..5].copy_from_slice(&[1, 127, 128, 16384, u64::MAX]);
        let (compressed, data) = pack(&input)?;
        assert!(compressed);
        assert_eq!(unpack(10000, compressed, data)?, input);
        assert!(unpack(1, false, vec![128; HOURS]).is_err());
        assert!(unpack(1, false, vec![0; HOURS - 1]).is_err());
        assert!(unpack(1, false, vec![0; HOURS + 1]).is_err());
        Ok(())
    }

    #[test]
    fn upgrade_preserves_legacy_ordinals_and_totals() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("../../migrations/020_traffic.sql"))?;
        let id = Uuid::new_v4();
        db.execute(
            "INSERT INTO traffic_resource VALUES(1,?,'page',1)",
            [id.as_bytes()],
        )?;
        let old = vec![2; HOURS];
        let (compressed, bytes) = pack(&old)?;
        db.execute(
            "INSERT INTO traffic_days VALUES(0,1,?,?,'[48,0,0]',?)",
            params![compressed, bytes, 12u64.to_be_bytes()],
        )?;
        db.execute_batch(include_str!("../../migrations/021_traffic_hosts.sql"))?;
        let host = crate::traffic::Host::Virtual(Uuid::new_v4());
        save(
            &mut db,
            &Batch::from([(
                (
                    24,
                    Resource {
                        id,
                        host,
                        action: "page",
                    },
                ),
                5,
            )]),
        )?;
        assert_eq!(distribution::load(&db, 0)?.unwrap(), old);
        assert_eq!(distribution::load(&db, 1)?.unwrap()[HOURS], 5);
        assert_eq!(
            db.query_row(
                "SELECT sent FROM traffic_resource WHERE id=1 AND host=X''",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        let mut summaries = Vec::new();
        for scope in [crate::traffic::Host::Unscoped, host] {
            crate::traffic::rows(&db, scope, |row, _| {
                summaries.push(row);
                Ok(())
            })?;
            assert_eq!(summaries.len(), 1);
        }
        assert_eq!(summaries[0]["pages"], 48);
        assert_eq!(summaries[0]["witness"], "12");
        Ok(())
    }

    #[test]
    fn append_resources_and_merge_checkpoints_across_days() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("site.sqlite3");
        let key = Resource {
            host: Default::default(),
            id: Uuid::new_v4(),
            action: "original",
        };
        let view = Resource {
            action: "document",
            ..key
        };
        let mut db = Connection::open(&path)?;
        db.execute_batch(include_str!("../../migrations/020_traffic.sql"))?;
        db.execute_batch(include_str!("../../migrations/021_traffic_hosts.sql"))?;
        save(&mut db, &Batch::from([((22, key), 1), ((23, key), 127)]))?;
        drop(db);
        let mut db = Connection::open(&path)?;
        save(
            &mut db,
            &Batch::from([((23, key), 1), ((23, view), 4), ((24, key), u64::MAX)]),
        )?;
        assert!(save(&mut db, &Batch::from([((23, key), 1), ((24, key), 1)])).is_err());
        let mut csv = Vec::new();
        report(&path, &mut csv)?;
        let id = key.id;
        assert_eq!(
            String::from_utf8(csv)?,
            format!(
                "hour_utc,uuid,action,count\n1970-01-01T22:00:00Z,{id},original,1\n1970-01-01T23:00:00Z,{id},original,128\n1970-01-01T23:00:00Z,{id},document,4\n1970-01-02T00:00:00Z,{id},original,{}\n",
                u64::MAX
            )
        );
        Ok(())
    }
}
