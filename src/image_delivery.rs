use anyhow::{Context, Result};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, imageops::FilterType};
use regex::{Captures, Regex};
use std::{
    env,
    fs::{self, File, FileTimes},
    io::{self, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::SystemTime,
};

use rusqlite::{Connection, DatabaseName};

use crate::store::{self, AssetInfo, Store};

const CANDIDATES: &[u32] = &[160, 320, 480, 640, 960, 1280, 1920, 2560, 3840];
pub const RENDITION: &str = "screen-v2";

pub fn bypass_insert(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == "nocache")
    })
}

pub fn is_candidate(width: u32) -> bool {
    CANDIDATES.contains(&width) || matches!(width, 48 | 96)
}

pub fn attributes(digest: &str, percent: u8) -> String {
    let srcset = CANDIDATES
        .iter()
        .map(|width| format!("/media/{digest}/screen/{width} {width}w"))
        .collect::<Vec<_>>()
        .join(", ");
    let wide = f32::from(percent) * 0.75;
    format!(
        r#" loading="lazy" decoding="async" srcset="{srcset}" sizes="auto, (max-width:49rem) {percent}vw, {wide}rem""#
    )
}

pub fn responsive_markup(html: &str) -> String {
    // Input comes from the stored HTML allowlist. Recognize complete quoted
    // attributes, including descriptions that contain a greater-than sign.
    static IMAGES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<img\b(?:[^>'"]|"[^"]*"|'[^']*')*>"#).unwrap());
    static SOURCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\ssrc="/media/([a-f0-9]{64}|[a-f0-9]{128})""#).unwrap());
    static WIDTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\sstyle="width:([0-9]+)%""#).unwrap());
    IMAGES
        .replace_all(html, |image: &Captures<'_>| {
            let tag = &image[0];
            let Some(source) = SOURCE.captures(tag) else {
                return tag.to_owned();
            };
            let width = WIDTH
                .captures(tag)
                .and_then(|width| width[1].parse().ok())
                .unwrap_or(100);
            format!(
                "{}{}>",
                &tag[..tag.len() - 1],
                attributes(&source[1], width)
            )
        })
        .into_owned()
}

#[derive(Clone)]
pub struct Cache {
    path: PathBuf,
    budget: u64,
    reserve: u64,
    lock: Arc<Mutex<()>>,
}

impl Cache {
    pub fn for_database(database: &Path) -> Result<Self> {
        let setting = |name, default| -> Result<u64> {
            env::var(name).ok().map_or(Ok(default), |value| {
                value
                    .parse()
                    .with_context(|| format!("{name} must be a byte count"))
            })
        };
        let cache = Self::new(
            database.with_extension("image-cache"),
            setting("MUNI_IMAGE_CACHE_BYTES", 512 * 1024 * 1024)?,
            setting("MUNI_IMAGE_CACHE_RESERVE_BYTES", 128 * 1024 * 1024)?,
        );
        if cache.path.is_dir()
            && let Err(error) = cache.make_room(0)
        {
            tracing::warn!(%error, "Trim image cache at startup");
        }
        Ok(cache)
    }

    pub fn new(path: PathBuf, budget: u64, reserve: u64) -> Self {
        Self {
            path,
            budget,
            reserve,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn variant(
        &self,
        store: &Store,
        digest: &str,
        width: u32,
        mime: &str,
        nocache: bool,
    ) -> Result<Option<File>> {
        let format = match mime {
            "image/png" => ImageFormat::Png,
            "image/webp" => ImageFormat::WebP,
            _ => return Ok(None),
        };
        let target = self.target(digest, Some(width));
        if let Some(file) = self.hit(&target) {
            return Ok(Some(file));
        }
        let mut source = tempfile::tempfile()?;
        let (_, original_length) = store.copy_asset(digest, &mut source)?;
        source.seek(SeekFrom::Start(0))?;
        let input = BufReader::new(&mut source);
        if match format {
            ImageFormat::Png => image::codecs::png::PngDecoder::new(input)?.is_apng()?,
            ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(input)?.has_animation(),
            _ => false,
        } {
            return Ok(None);
        }
        source.seek(SeekFrom::Start(0))?;
        let mut decoder =
            ImageReader::with_format(BufReader::new(source), format).into_decoder()?;
        let orientation = decoder.orientation()?;
        let mut decoded = DynamicImage::from_decoder(decoder)?;
        decoded.apply_orientation(orientation);
        if decoded.width() <= width {
            return Ok(None);
        }
        let height = u32::try_from(
            (u64::from(decoded.height()) * u64::from(width) / u64::from(decoded.width())).max(1),
        )?;
        let resized = decoded.resize_exact(width, height, FilterType::Triangle);
        let stage = self.staging(nocache);
        let mut variant = match stage {
            Some(stage) => stage,
            None => tempfile::NamedTempFile::new()?,
        };
        resized.write_to(&mut variant, format)?;
        let length = variant.as_file().metadata()?.len();
        if length >= original_length {
            return Ok(None);
        }
        let file = variant.reopen()?;
        if !nocache && variant.path().parent() == Some(self.path.as_path()) {
            self.install(variant, &target, length);
        }
        Ok(Some(file))
    }

    pub(crate) fn target(&self, digest: &str, width: Option<u32>) -> PathBuf {
        let suffix = width.map_or_else(|| "original".into(), |width| width.to_string());
        self.path.join(format!("{RENDITION}-{digest}-{suffix}"))
    }

    pub(crate) fn hit(&self, target: &Path) -> Option<File> {
        // An open handle remains usable if another request evicts the entry.
        let _guard = self.lock.lock().ok()?;
        let file = File::open(target).ok()?;
        if let Err(error) = file.set_times(FileTimes::new().set_modified(SystemTime::now())) {
            tracing::debug!(%error, "Update image cache access time");
        }
        Some(file)
    }

    fn staging(&self, nocache: bool) -> Option<tempfile::NamedTempFile> {
        if nocache || self.budget == 0 {
            return None;
        }
        fs::create_dir_all(&self.path).ok()?;
        if fs2::available_space(&self.path).ok()? < self.reserve {
            let _guard = self.lock.lock().ok()?;
            if !self.make_room(0).ok()? {
                return None;
            }
        }
        tempfile::NamedTempFile::new_in(&self.path).ok()
    }

    fn install(&self, stage: tempfile::NamedTempFile, target: &Path, length: u64) {
        let saved = || -> Result<()> {
            let _guard = self
                .lock
                .lock()
                .map_err(|_| anyhow::anyhow!("Image cache lock was poisoned"))?;
            if !target.exists() && self.make_room(length)? {
                stage.persist(target)?;
            }
            Ok(())
        };
        if let Err(error) = saved() {
            tracing::debug!(%error, "Skip storing image in cache");
        }
    }

    pub(crate) fn original(
        &self,
        conn: &Connection,
        digest: &str,
        info: &AssetInfo,
        nocache: bool,
        output: &mut dyn Write,
    ) -> Result<()> {
        let target = self.target(digest, None);
        if let Some(mut cached) = self.hit(&target) {
            io::copy(&mut cached, output)?;
            return Ok(());
        }
        let mut tee = self.tee(output, nocache || !info.lepton || info.size > self.budget);
        store::copy_asset_from(conn, digest, &mut tee)?;
        anyhow::ensure!(tee.length == info.size, "Decoded JPEG length changed");
        tee.commit(self, &target);
        Ok(())
    }

    pub(crate) fn jpeg_variant(
        &self,
        store: &Store,
        digest: &str,
        width: u32,
        nocache: bool,
        output: &mut dyn Write,
    ) -> Result<()> {
        let target = self.target(digest, Some(width));
        let original = self.target(digest, None);
        let mut tee = self.tee(output, nocache);
        let mut conn = store.read()?;
        let snapshot = conn.transaction()?;
        let (row, info) = store::asset_info(&snapshot, digest)?;
        let resized = if let Some(mut cached) = self.hit(&original) {
            crate::jpeg::resize(&mut cached, &mut tee, width)
        } else if info.lepton {
            // Let libjpeg pull bytes while Lepton produces them, with OS pipe backpressure.
            io::pipe()
                .map_err(Into::into)
                .and_then(|(mut input, pipe)| {
                    std::thread::scope(|scope| {
                        let worker = std::thread::Builder::new()
                            .name("jpeg-decode".into())
                            .spawn_scoped(scope, move || store.copy_asset(digest, pipe))?;
                        let result = crate::jpeg::resize(&mut input, &mut tee, width);
                        let complete = if matches!(&result, Ok(true)) {
                            io::copy(&mut input, &mut io::sink()).map(|_| ())
                        } else {
                            Ok(())
                        };
                        drop(input);
                        let decoded = worker
                            .join()
                            .map_err(|_| anyhow::anyhow!("JPEG decode worker panicked"))?;
                        if matches!(&result, Ok(true)) {
                            complete?;
                            decoded?;
                        }
                        result
                    })
                })
        } else {
            let mut input = snapshot.blob_open(DatabaseName::Main, "assets", "data", row, true)?;
            crate::jpeg::resize(&mut input, &mut tee, width)
        };
        match resized {
            Ok(true) => {
                tee.commit(self, &target);
                Ok(())
            }
            Err(error)
                if tee.length > 0
                    || error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
            {
                Err(error)
            }
            result => {
                if let Err(error) = result {
                    tracing::debug!(%error, "Serve original after JPEG resize failure");
                }
                drop(tee);
                self.original(&snapshot, digest, &info, nocache, output)
            }
        }
    }

    fn tee<'a>(&self, output: &'a mut dyn Write, nocache: bool) -> CacheWriter<'a> {
        CacheWriter {
            output,
            stage: self.staging(nocache),
            length: 0,
            budget: self.budget,
        }
    }

    pub(crate) fn storage_available(&self, database: &Path) -> Result<u64> {
        let available = fs2::available_space(database)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let Ok(cache) = self.path.metadata() else {
                return Ok(available);
            };
            if cache.dev() == database.metadata()?.dev() {
                let _guard = self
                    .lock
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Image cache lock was poisoned"))?;
                let available = fs2::available_space(database)?;
                return self
                    .entries()?
                    .into_iter()
                    .try_fold(available, |total, (_, metadata)| {
                        // POSIX st_blocks is reported in 512-byte units, including for sparse files.
                        metadata
                            .blocks()
                            .checked_mul(512)
                            .and_then(|used| total.checked_add(used))
                            .context("Available storage size overflow")
                    });
            }
        }
        Ok(available)
    }

    fn entries(&self) -> Result<Vec<(PathBuf, fs::Metadata)>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with("screen-v1-") || name.starts_with("screen-v2-"))
                && entry.file_type()?.is_file()
            {
                entries.push((entry.path(), entry.metadata()?));
            }
        }
        Ok(entries)
    }

    fn make_room(&self, incoming: u64) -> Result<bool> {
        if incoming > self.budget {
            return Ok(false);
        }
        let mut entries = Vec::new();
        let mut total = 0u64;
        for (path, metadata) in self.entries()? {
            let used = metadata.len();
            total = total
                .checked_add(used)
                .context("Image cache size overflow")?;
            entries.push((metadata.modified()?, path, used));
        }
        entries.sort_unstable();
        for (_, path, used) in entries {
            if total <= self.budget - incoming && fs2::available_space(&self.path)? >= self.reserve
            {
                break;
            }
            fs::remove_file(path)?;
            total -= used;
        }
        Ok(total <= self.budget - incoming && fs2::available_space(&self.path)? >= self.reserve)
    }
}

struct CacheWriter<'a> {
    output: &'a mut dyn Write,
    stage: Option<tempfile::NamedTempFile>,
    length: u64,
    budget: u64,
}

impl CacheWriter<'_> {
    fn commit(self, cache: &Cache, target: &Path) {
        if let Some(stage) = self.stage {
            cache.install(stage, target, self.length);
        }
    }
}

impl Write for CacheWriter<'_> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        let written = self.output.write(input)?;
        self.length = self
            .length
            .checked_add(written as u64)
            .ok_or_else(|| io::Error::other("Image length overflow"))?;
        if self.length > self.budget
            || self
                .stage
                .as_mut()
                .is_some_and(|stage| stage.write_all(&input[..written]).is_err())
        {
            self.stage = None;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn evicts_least_recently_used_variants_and_keeps_other_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Cache::new(temp.path().to_owned(), 16, 0);
        for (name, age) in [
            ("screen-v1-old", 20),
            ("screen-v1-recent", 1),
            ("original", 30),
        ] {
            let path = temp.path().join(name);
            fs::write(&path, b"12345678")?;
            File::open(&path)?.set_times(
                FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(age)),
            )?;
        }
        assert!(cache.make_room(8)?);
        assert!(!temp.path().join("screen-v1-old").exists());
        assert!(temp.path().join("screen-v1-recent").exists());
        assert!(temp.path().join("original").exists());
        Ok(())
    }
}
