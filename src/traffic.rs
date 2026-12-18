//! Only published resources explicitly marked by a handler can enter statistics.
mod distribution;
mod documents;
mod storage;
mod widget;
pub(crate) use distribution::{actions, apply};
pub use storage::{Writer, report};
pub(crate) use widget::{download, render, rows, script, today};

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    extract::{ConnectInfo, Request, State, connect_info::Connected},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    serve::IncomingStream,
};
use chrono::{NaiveDate, Utc};
pub(crate) use muni_audit_protocol::traffic::Host;
use muni_audit_protocol::traffic::NAMES;
use tokio::net::TcpListener;
use uuid::Uuid;

const READ_GAP: Duration = Duration::from_secs(30);

// The connection itself owns this state. No address, cookie, user agent or
// cross-connection identifier is needed, even for a new hour or day.
#[derive(Clone, Default)]
pub struct Reads(Arc<Mutex<Window>>);

#[derive(Default)]
struct Window {
    seen: HashMap<(Host, Uuid), (HeaderValue, Instant)>,
    expiry: Option<tokio::task::AbortHandle>,
}

impl Drop for Window {
    fn drop(&mut self) {
        // Short-lived connections should not leave idle timers behind.
        if let Some(task) = self.expiry.take() {
            task.abort();
        }
    }
}

impl Connected<IncomingStream<'_, TcpListener>> for Reads {
    fn connect_info(_: IncomingStream<'_, TcpListener>) -> Self {
        Self::default()
    }
}

impl Reads {
    fn continuation(
        &self,
        id: (Host, Uuid),
        version: &HeaderValue,
        partial: bool,
        now: Instant,
    ) -> bool {
        let mut reads = self.0.lock().unwrap();
        if let Err(error) = reads.seen.try_reserve(1) {
            tracing::error!(%error, "Cannot group this PDF read");
            return false;
        }
        if reads.seen.is_empty() {
            let weak = Arc::downgrade(&self.0);
            let task = tokio::spawn(async move {
                let mut delay = READ_GAP;
                loop {
                    tokio::time::sleep(delay).await;
                    let Some(shared) = weak.upgrade() else { return };
                    let mut reads = shared.lock().unwrap();
                    let now = Instant::now();
                    reads
                        .seen
                        .retain(|_, (_, last)| now.duration_since(*last) < READ_GAP);
                    let Some(oldest) = reads.seen.values().map(|(_, last)| *last).min() else {
                        reads.seen = HashMap::new();
                        reads.expiry = None;
                        return;
                    };
                    delay = READ_GAP - now.duration_since(oldest);
                }
            });
            reads.expiry = Some(task.abort_handle());
        }
        // A full GET always starts a read. Viewers can follow it with ranges.
        let previous = reads.seen.insert(id, (version.clone(), now));
        partial
            && previous
                .is_some_and(|(tag, last)| tag == *version && now.duration_since(last) < READ_GAP)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Resource {
    host: Host,
    id: Uuid,
    action: &'static str,
}

pub fn mark(response: impl IntoResponse, id: &str, action: &'static str) -> Response {
    let mut response = response.into_response();
    if let Ok(id) = Uuid::parse_str(id) {
        response.extensions_mut().insert(Resource {
            host: Host::Unscoped,
            id,
            action,
        });
    }
    response
}

type Batch = HashMap<(i64, Resource), u64>;

// The running total is independent of batch rotation. A checkpoint can be
// writing to SQLite (or retrying) without hiding or double counting reads.
#[derive(Default)]
struct Live {
    batch: Batch,
    date: Option<NaiveDate>,
    sites: HashMap<Host, SiteCounts>,
}

#[derive(Default)]
struct SiteCounts {
    totals: [u64; NAMES.len()],
    documents: HashMap<Uuid, [u64; 2]>,
}

#[derive(Clone, Copy)]
pub(crate) struct Today {
    date: NaiveDate,
    totals: [u64; NAMES.len()],
}

impl Live {
    fn on(&mut self, date: NaiveDate) -> &mut HashMap<Host, SiteCounts> {
        if self.date != Some(date) {
            self.sites.clear();
            self.date = Some(date);
        }
        &mut self.sites
    }

    fn count(&mut self, resource: Resource, now: chrono::DateTime<Utc>) -> Result<()> {
        let hour = now.timestamp().div_euclid(3600);
        let i = NAMES
            .iter()
            .position(|&a| a == resource.action)
            .context("Unknown traffic action")?;
        self.on(now.date_naive()).try_reserve(1)?;
        self.batch.try_reserve(1)?;
        let site = self.sites.entry(resource.host).or_default();
        let total = site.totals[i]
            .checked_add(1)
            .context("Daily traffic counter overflow")?;
        if i > 0 {
            site.documents.try_reserve(1)?;
        }
        let count = self.batch.entry((hour, resource)).or_default();
        *count = count
            .checked_add(1)
            .context("Hourly traffic counter overflow")?;
        // Each document count is bounded by the daily action total above.
        if i > 0 {
            site.documents.entry(resource.id).or_default()[i - 1] += 1;
        }
        site.totals[i] = total;
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct Counters {
    live: Arc<Mutex<Live>>,
    pub(crate) host: Host,
}

impl Counters {
    fn count(&self, resource: Resource) -> Result<()> {
        self.live.lock().unwrap().count(resource, Utc::now())
    }

    pub(crate) fn today(&self) -> Today {
        let mut live = self.live.lock().unwrap();
        let date = Utc::now().date_naive();
        let totals = live
            .on(date)
            .get(&self.host)
            .map(|s| s.totals)
            .unwrap_or_default();
        Today { date, totals }
    }

    fn snapshot(&self) -> Result<(Today, HashMap<Uuid, [u64; 2]>)> {
        let mut live = self.live.lock().unwrap();
        let date = Utc::now().date_naive();
        let mut docs = HashMap::new();
        let mut totals = Default::default();
        if let Some(site) = live.on(date).get(&self.host) {
            docs.try_reserve(site.documents.len())?;
            docs.extend(site.documents.iter().map(|(&id, &counts)| (id, counts)));
            totals = site.totals;
        }
        Ok((Today { date, totals }, docs))
    }

    // Run once before accepting requests, and on promotion before the first
    // primary checkpoint. Include any new reads since promotion.
    fn resume(&self, db: &rusqlite::Connection) -> Result<()> {
        let date = Utc::now().date_naive();
        let Some(counts) = distribution::load(db, date.to_epoch_days().into())? else {
            return Ok(());
        };
        let mut restored = distribution::totals(db, distribution::daily(&counts)?, true)?;
        let mut live = self.live.lock().unwrap();
        if Utc::now().date_naive() == date {
            for (&host, current) in live.on(date).iter() {
                restored.try_reserve(1)?;
                let saved = restored.entry(host).or_default();
                for (n, increment) in saved.totals.iter_mut().zip(current.totals) {
                    *n = n
                        .checked_add(increment)
                        .context("Daily traffic counter overflow")?;
                }
                saved.documents.try_reserve(current.documents.len())?;
                for (&id, counts) in &current.documents {
                    for (sum, n) in saved
                        .documents
                        .entry(id)
                        .or_default()
                        .iter_mut()
                        .zip(counts)
                    {
                        *sum = sum.checked_add(*n).context("Document counter overflow")?;
                    }
                }
            }
            live.sites = restored;
        }
        Ok(())
    }
}

pub(crate) fn scope(response: &mut Response, host: Host, staff: bool) {
    if staff {
        response.extensions_mut().remove::<Resource>();
    } else if let Some(resource) = response.extensions_mut().get_mut::<Resource>() {
        resource.host = host;
    }
}

// Outside security_headers so HEAD, cache validation and failures don't count.
pub async fn measure(State(counters): State<Counters>, request: Request, next: Next) -> Response {
    if request.method() != Method::GET {
        return next.run(request).await;
    }
    let reads = request.extensions().get::<ConnectInfo<Reads>>().cloned();
    let response = next.run(request).await;
    if matches!(
        response.status(),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT
    ) && let Some(&resource) = response.extensions().get::<Resource>()
    {
        if resource.action == "original"
            && let Some(ConnectInfo(reads)) = reads
            && response.headers().contains_key(header::ACCEPT_RANGES)
            && let Some(tag) = response.headers().get(header::ETAG)
            && reads.continuation(
                (resource.host, resource.id),
                tag,
                response.status() == StatusCode::PARTIAL_CONTENT,
                Instant::now(),
            )
        {
            return response;
        }
        if let Err(error) = counters.count(resource) {
            tracing::error!(%error, "Recording traffic");
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    #[test]
    fn midnight_resets_the_display_without_discarding_pending_reads() -> Result<()> {
        let mut live = Live::default();
        let page = Resource {
            host: Default::default(),
            id: Uuid::new_v4(),
            action: "page",
        };
        let midnight = chrono::DateTime::from_timestamp(86400, 0).unwrap();
        let before = midnight - chrono::Duration::seconds(1);
        live.count(page, before)?;
        assert_eq!(live.on(before.date_naive())[&page.host].totals, [1, 0, 0]);
        assert!(live.on(midnight.date_naive()).is_empty());
        live.count(
            Resource {
                action: "document",
                ..page
            },
            midnight,
        )?;
        assert_eq!(live.on(midnight.date_naive())[&page.host].totals, [0, 1, 0]);
        assert_eq!(live.batch.len(), 2);
        assert_eq!(live.batch[&(23, page)], 1);
        Ok(())
    }

    #[tokio::test]
    async fn sliding_window_is_per_connection_document_and_revision() {
        let first = Reads::default();
        let second = Reads::default();
        let id = (Host::Unscoped, Uuid::new_v4());
        let tag = HeaderValue::from_static("\"one\"");
        let start = Instant::now();
        let partial =
            |seconds| first.continuation(id, &tag, true, start + Duration::from_secs(seconds));
        assert!(!partial(0));
        assert!(!first.continuation((Host::Primary, id.1), &tag, true, start));
        assert!(!second.continuation(id, &tag, true, start));
        assert!(!first.continuation((Host::Unscoped, Uuid::new_v4()), &tag, true, start));
        assert!(partial(20));
        assert!(partial(40));
        assert!(!partial(70));
        assert!(!first.continuation(
            id,
            &HeaderValue::from_static("\"two\""),
            true,
            start + Duration::from_secs(71)
        ));
    }

    #[tokio::test]
    #[ignore = "requires a loopback listener"]
    async fn keep_alive_groups_ranges_on_real_connections() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("site.sqlite3");
        crate::sovereignty::create(&path, "admin", None, None)?;
        let store = crate::store::Store::open(path, "primary")?;
        let doc = crate::store::list(&store.read()?, "document")?.remove(0);
        let app = crate::tests::app(store)?;
        let counters = app.traffic.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!(
            "http://{}/documents/{}/original",
            listener.local_addr()?,
            doc.id
        );
        let task = tokio::spawn(crate::serve_public_http(Some((
            listener,
            crate::public_router(app),
        ))));
        for _ in 0..2 {
            let tls = rustls::ClientConfig::builder_with_provider(crate::https::provider())
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth();
            let client = reqwest::Client::builder()
                .no_proxy()
                .use_preconfigured_tls(tls)
                .build()?;
            for range in ["bytes=0-7", "bytes=-8", "bytes=8-15"] {
                let response = client.get(&url).header(header::RANGE, range).send().await?;
                assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
                assert_eq!(response.bytes().await?.len(), 8);
            }
        }
        task.abort();
        assert_eq!(counters.live.lock().unwrap().batch.values().sum::<u64>(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn pdf_reads_and_public_pages_survive_shutdown() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("site.sqlite3");
        crate::sovereignty::create(&path, "admin", None, None)?;
        let store = crate::store::Store::open(path.clone(), "primary")?;
        let doc = crate::store::list(&store.read()?, "document")?.remove(0);
        let opens = store.read_opens.clone();
        let app = crate::tests::app(store)?;
        let writer = Writer::start(app.store.clone(), app.traffic.clone())?;
        let router = crate::public_router(app);
        let url = format!("/documents/{}/original", doc.id);
        let first = Reads::default();
        let send = async |reads: &Reads,
                          method: &str,
                          path: &str,
                          headers: &[(&str, &str)]|
               -> Result<_> {
            let mut req = Request::builder()
                .uri(path)
                .method(method)
                .extension(ConnectInfo(reads.clone()));
            for &(name, value) in headers {
                req = req.header(name, value);
            }
            let response = router.clone().oneshot(req.body(Body::empty())?).await?;
            let (parts, body) = response.into_parts();
            Ok((
                parts.status,
                parts.headers,
                to_bytes(body, usize::MAX).await?,
            ))
        };
        let (status, headers, bytes) = send(
            &first,
            "GET",
            &url,
            &[("if-match", "\"stale\""), ("range", "bytes=0-6")],
        )
        .await?;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert!(!headers.contains_key(header::CONTENT_RANGE));
        assert!(bytes.is_empty());
        let (status, headers, pdf) = send(&first, "GET", &url, &[]).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
        let etag = headers[header::ETAG].to_str()?;
        let (status, headers, bytes) = send(
            &first,
            "GET",
            &url,
            &[("range", "bytes=0-6"), ("if-range", etag)],
        )
        .await?;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            headers[header::CONTENT_RANGE],
            format!("bytes 0-6/{}", pdf.len())
        );
        assert_eq!(headers[header::CONTENT_LENGTH], "7");
        assert_eq!(bytes, &pdf[..7]);
        for (range, expected) in [
            ("bytes=2-5", &pdf[2..6]),
            ("bytes=2-", &pdf[2..]),
            ("bytes=-10", &pdf[pdf.len() - 10..]),
        ] {
            let (status, _, bytes) = send(&first, "GET", &url, &[("range", range)]).await?;
            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            assert_eq!(bytes, expected);
        }
        let (status, headers, bytes) = send(
            &first,
            "GET",
            &url,
            &[("range", &format!("bytes={}-", pdf.len()))],
        )
        .await?;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            headers[header::CONTENT_RANGE],
            format!("bytes */{}", pdf.len())
        );
        assert!(bytes.is_empty());
        let before = opens.load(std::sync::atomic::Ordering::Relaxed);
        let (status, headers, bytes) =
            send(&first, "HEAD", &url, &[("range", "bytes=0-1")]).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_LENGTH], pdf.len().to_string());
        assert!(!headers.contains_key(header::CONTENT_RANGE));
        assert!(bytes.is_empty());
        let (status, _, bytes) = send(
            &first,
            "GET",
            &url,
            &[("range", "bytes=0-1"), ("if-none-match", etag)],
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(bytes.is_empty());
        assert_eq!(opens.load(std::sync::atomic::Ordering::Relaxed), before);
        let (status, _, bytes) = send(
            &first,
            "GET",
            &url,
            &[("range", "bytes=0-1"), ("if-range", "\"old\"")],
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, pdf);
        let other = Reads::default();
        for _ in 0..2 {
            assert_eq!(
                send(&other, "GET", &url, &[("range", "bytes=0-3")])
                    .await?
                    .0,
                StatusCode::PARTIAL_CONTENT
            );
        }
        assert_eq!(
            send(&first, "GET", "/?q=private", &[("user-agent", "private")])
                .await?
                .0,
            StatusCode::OK
        );
        assert_eq!(
            send(&first, "GET", &format!("/documents/{}", doc.id), &[])
                .await?
                .0,
            StatusCode::OK
        );
        send(&first, "GET", "/", &[("host", "admin.example.test")]).await?;
        // The live endpoint includes RAM, ignores its own requests and
        // excludes the fictional week. The finalized feed is still empty.
        for _ in 0..2 {
            let (_, _, json) = send(&first, "GET", "/traffic/today.json", &[]).await?;
            let live: serde_json::Value = serde_json::from_slice(&json)?;
            assert_eq!(live["pages"], "1");
            assert_eq!(live["documents"], "1");
            assert_eq!(live["originals"], "3");
        }
        let (_, _, csv) = send(&first, "GET", "/exports/traffic.csv", &[]).await?;
        assert_eq!(csv, "date_utc,uuid,action,count\n");
        writer.stop().await?;
        let mut csv = Vec::new();
        report(&path, &mut csv)?;
        let csv = String::from_utf8(csv)?;
        assert!(csv.contains(&format!(",{},original,3", doc.id)), "{csv}");
        assert!(csv.contains(&format!(",{},document,1", doc.id)), "{csv}");
        assert!(csv.contains(",page,1"), "{csv}");
        assert!(!csv.contains("private"));
        Ok(())
    }
}
