use std::{
    fs::File,
    io::{self, BufRead, BufReader, Seek, Write},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use lepton_jpeg::{
    DEFAULT_THREAD_POOL, EnabledFeatures, ExitCode, LeptonError, LeptonThreadPool,
    SingleThreadPool, catch_unwind_result, decode_lepton, encode_lepton,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::store::{self, Store};

static SINGLE_THREAD: SingleThreadPool = SingleThreadPool {};

struct StreamingDecoder;

impl LeptonThreadPool for StreamingDecoder {
    fn max_parallelism(&self) -> usize {
        // Otherwise Lepton buffers its entire input before running the codec task.
        // Here the caller feeds a single task that produces JPEG chunks.
        2
    }

    fn run(&self, work: Box<dyn FnOnce() + Send + 'static>) {
        DEFAULT_THREAD_POOL.run(work);
    }
}

fn features(encode: bool) -> EnabledFeatures {
    let mut features = if encode {
        EnabledFeatures::compat_lepton_vector_write()
    } else {
        EnabledFeatures::compat_lepton_vector_read()
    };
    // A JPEG SOF uses 16-bit dimensions, and SQLite's BLOB API uses signed 32-bit lengths.
    features.max_jpeg_width = u32::from(u16::MAX);
    features.max_jpeg_height = u32::from(u16::MAX);
    features.max_jpeg_file_size = i32::MAX as u32;
    features.max_processor_threads = 1;
    if encode {
        features.max_partitions = 1;
    }
    features
}

struct WriteErrors<W> {
    output: W,
    error: Option<io::ErrorKind>,
}

impl<W: Write> Write for WriteErrors<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.output
            .write(data)
            .inspect_err(|error| self.error = Some(error.kind()))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output
            .flush()
            .inspect_err(|error| self.error = Some(error.kind()))
    }
}

pub(crate) fn decode(input: &mut impl BufRead, output: impl Write) -> Result<()> {
    let mut writer = WriteErrors {
        output,
        error: None,
    };
    if let Err(error) = catch_unwind_result(|| {
        decode_lepton(input, &mut writer, &features(false), &StreamingDecoder)
    }) {
        if let Some(kind) = writer.error {
            return Err(io::Error::new(kind, error).into());
        }
        return Err(error.into());
    }
    Ok(())
}

struct Compare<R> {
    original: R,
    different: bool,
    legacy: Option<Sha256>,
}

impl<R: BufRead> Write for Compare<R> {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        let len = bytes.len();
        while !bytes.is_empty() {
            let original = self.original.fill_buf()?;
            let count = bytes.len().min(original.len());
            if count == 0 || original[..count] != bytes[..count] {
                self.different = true;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Lepton round trip changed the JPEG bytes",
                ));
            }
            self.original.consume(count);
            if let Some(hash) = &mut self.legacy {
                hash.update(&bytes[..count]);
            }
            bytes = &bytes[count..];
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn start(store: Store) -> Result<()> {
    thread::Builder::new()
        .name("jpeg-lepton".into())
        .spawn(move || {
            loop {
                // The database is the work queue. A crash or interrupted conversion leaves the JPEG pending.
                let mut after = String::new();
                loop {
                    let digest = match pending(&store, &after) {
                        Ok(Some(digest)) => digest,
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!(%error, "Read pending JPEGs");
                            break;
                        }
                    };
                    if let Err(error) = compress(&store, &digest) {
                        tracing::warn!(%error, %digest, "Retry JPEG compression on the next pass");
                    }
                    after = digest;
                }
                thread::sleep(Duration::from_secs(2));
            }
        })?;
    Ok(())
}

fn pending(store: &Store, after: &str) -> Result<Option<String>> {
    Ok(store.read()?.query_row(
        "SELECT digest FROM assets WHERE mime='image/jpeg' AND jpeg_storage='pending' AND digest>?1
         ORDER BY digest LIMIT 1",
        [after], |row| row.get(0),
    ).optional()?)
}

pub(crate) fn compress(store: &Store, digest: &str) -> Result<()> {
    // Release the database snapshot before running the CPU-intensive codec.
    let mut original = tempfile::tempfile()?;
    let original_size = {
        let mut read = store.read()?;
        let snapshot = read.transaction()?;
        let Some((row, size)) = snapshot.query_row(
            "SELECT rowid,length(data) FROM assets WHERE digest=?1 AND mime='image/jpeg' AND jpeg_storage='pending'",
            [digest], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, u64>(1)?)),
        ).optional()? else { return Ok(()) };
        let mut blob =
            snapshot.blob_open(rusqlite::DatabaseName::Main, "assets", "data", row, true)?;
        anyhow::ensure!(
            io::copy(&mut blob, &mut original)? == size,
            "JPEG changed during snapshot"
        );
        size
    };
    original.rewind()?;
    let mut original = BufReader::new(original);
    let mut encoded = tempfile::tempfile()?;
    let result = catch_unwind_result(|| {
        encode_lepton(&mut original, &mut encoded, &features(true), &SINGLE_THREAD)
    });
    if let Err(error) = result {
        if matches!(error.exit_code(), ExitCode::OsError | ExitCode::OutOfMemory) {
            return Err(error.into());
        }
        tracing::debug!(%error, %digest, "Keep original JPEG that Lepton could not encode");
        return reject(store, digest);
    }
    original.rewind()?;
    encoded.rewind()?;
    let mut comparison = Compare {
        original,
        different: false,
        // Legacy image IDs are hex-encoded SHA-256, including on older replicas.
        legacy: (digest.len() == 64).then(Sha256::new),
    };
    // Verify the bytes the decoder actually emits against the upload's immutable ID.
    let mut writer = muni_audit_protocol::HashWriter::new(&mut comparison);
    let result = decode(&mut BufReader::new(&mut encoded), &mut writer);
    let (_, fingerprint) = writer.finish();
    if comparison.different {
        tracing::warn!(%digest, "Keep original JPEG after Lepton byte mismatch");
        return reject(store, digest);
    }
    if let Err(error) = result {
        if error.downcast_ref::<LeptonError>().is_some_and(|error| {
            !matches!(error.exit_code(), ExitCode::OsError | ExitCode::OutOfMemory)
        }) {
            tracing::warn!(%error, %digest, "Keep original JPEG after Lepton decode failure");
            return reject(store, digest);
        }
        return Err(error);
    }
    if !comparison.original.fill_buf()?.is_empty() {
        tracing::warn!(%digest, "Keep original JPEG after a short Lepton round trip");
        return reject(store, digest);
    }
    let restored_digest = match comparison.legacy {
        Some(hash) => hex::encode(hash.finalize()),
        None => hex::encode(fingerprint.digest),
    };
    if restored_digest != digest {
        tracing::warn!(%digest, "Keep original JPEG after Lepton digest mismatch");
        return reject(store, digest);
    }
    replace(store, digest, original_size, &mut encoded)
}

fn reject(store: &Store, digest: &str) -> Result<()> {
    store.lock()?.execute(
        "UPDATE assets SET jpeg_storage='raw' WHERE digest=?1 AND jpeg_storage='pending'",
        [digest],
    )?;
    Ok(())
}

fn replace(store: &Store, digest: &str, size: u64, encoded: &mut File) -> Result<()> {
    let length = i32::try_from(encoded.metadata()?.len())
        .context("Lepton output exceeds SQLite's BLOB address range")?;
    let mut conn = store.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // The digest is immutable. The predicate also handles a withdrawal or a competing conversion.
    let row: Option<i64> = tx
        .query_row(
            "UPDATE assets SET data=zeroblob(?1),jpeg_original_size=?2,jpeg_storage='lepton'
         WHERE digest=?3 AND mime='image/jpeg' AND jpeg_storage='pending' RETURNING rowid",
            params![length, size, digest],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(row) = row {
        store::write_asset_blob(&tx, row, encoded, length)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lepton_requires_an_exact_round_trip_and_matching_asset_id() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("hash-check.sqlite3"), "primary")?;
        let mut bytes = Vec::new();
        crate::jpeg::resize(
            &mut &include_bytes!("../demos/dogpelier-town-hall.jpg")[..],
            &mut bytes,
            160,
        )?;
        let mut file = tempfile::tempfile()?;
        file.write_all(&bytes)?;
        let legacy = hex::encode(Sha256::digest(&bytes));
        let current = hex::encode(muni_audit_protocol::hash_reader(&mut bytes.as_slice())?.1);
        for valid in [legacy, current] {
            // A valid JPEG stored under the wrong digest still passes byte comparison.
            for (digest, expected) in [("0".repeat(valid.len()), "raw"), (valid, "lepton")] {
                store::write_asset(&*store.lock()?, &digest, "image/jpeg", &mut file)?;
                compress(&store, &digest)?;
                let state: String = store.read()?.query_row(
                    "SELECT jpeg_storage FROM assets WHERE digest=?1",
                    [&digest],
                    |row| row.get(0),
                )?;
                assert_eq!(state, expected);
                let mut restored = Vec::new();
                store.copy_asset(&digest, &mut restored)?;
                assert_eq!(restored, bytes);
            }
        }
        Ok(())
    }
}
