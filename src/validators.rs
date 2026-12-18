//! Public GET/HEAD validators. Only response metadata is retained. A matching
//! conditional request can complete before host selection, rendering or opening SQLite.
use std::{
    fs, io,
    mem::size_of,
    path::Path,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use axum::{
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use hashlink::LinkedHashMap;
use sha2::{Digest, Sha256};

use crate::{App, model::WidgetBody};

// Arbitrarily many query strings and proxy Host values can name one page.
// Budget metadata, not the number of resources a site may publish. Eviction
// always falls back to the regular read and never affects the representation.
const METADATA_BUDGET: usize = 8 * 1024 * 1024;
type Key = [u8; 32];

#[derive(Default, Clone)]
pub(crate) struct Cache(Arc<Mutex<Index>>);

#[derive(Default)]
struct Index {
    generation: Option<Arc<Generation>>,
    entries: LinkedHashMap<Key, Entry>,
    used: usize,
}

struct Entry {
    headers: HeaderMap,
    cost: usize,
}

// Store clones share synchronous commit notifications. An operator can also
// run a separate CMS publisher against the live database. Check filesystem
// metadata for that case, without opening SQLite or reading the WAL.
#[derive(PartialEq, Eq)]
struct Stamp {
    db: (SystemTime, u64),
    wal: Option<(SystemTime, u64)>,
}

impl Stamp {
    fn read(path: &Path) -> Option<Self> {
        fn stat(path: &Path) -> io::Result<(SystemTime, u64)> {
            let meta = fs::metadata(path)?;
            Ok((meta.modified()?, meta.len()))
        }
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let wal = match stat(Path::new(&wal)) {
            Ok(s) => Some(s),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        Some(Self {
            db: stat(path).ok()?,
            wal,
        })
    }
}

struct Generation {
    stamp: Stamp,
    id: uuid::Uuid,
    timed_alert: std::sync::OnceLock<bool>,
}

pub(crate) struct Ticket {
    key: Key,
    generation: Arc<Generation>,
    stream: bool,
}

enum Lookup {
    Render(Ticket),
    Hit(Response),
}

impl Cache {
    pub(crate) fn invalidate(&self) {
        let old = std::mem::take(&mut *self.0.lock().unwrap_or_else(|p| p.into_inner()));
        drop(old);
    }

    fn lookup(&self, key: Key, stream: bool, stamp: Stamp, request: &Request) -> Lookup {
        let mut index = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if index.generation.as_ref().is_some_and(|g| g.stamp != stamp) {
            *index = Index::default();
        }
        let generation = index
            .generation
            .get_or_insert_with(|| {
                Arc::new(Generation {
                    stamp,
                    id: uuid::Uuid::new_v4(),
                    timed_alert: Default::default(),
                })
            })
            .clone();
        let head = request.method() == Method::HEAD;
        if (head
            || request.headers().contains_key(header::IF_NONE_MATCH)
            || request.headers().contains_key(header::IF_MATCH))
            && let Some(entry) = index.entries.to_back(&key)
        {
            let headers = entry.headers.clone();
            drop(index);
            let condition = super::conditional_status(request.headers(), &headers);
            if head || condition.is_some() {
                let mut response = Response::new(super::empty_response_body());
                *response.headers_mut() = headers;
                if let Some(status) = condition {
                    super::apply_condition(&mut response, status);
                }
                return Lookup::Hit(response);
            }
        }
        Lookup::Render(Ticket {
            key,
            generation,
            stream,
        })
    }

    pub(super) fn finish(&self, ticket: Ticket, response: &mut Response, path: &Path) {
        if !matches!(
            response.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT
        ) || response.headers().contains_key(header::VARY)
            || response.headers().contains_key(header::SET_COOKIE)
            || ticket.generation.timed_alert.get() != Some(&false)
            || response.extensions().get::<Volatile>().is_some()
        {
            return;
        }
        if !response.headers().contains_key(header::ETAG) {
            // Streaming handlers open a snapshot before returning their first
            // chunk. A weak validator names that generation and representation
            // without reading ahead or buffering the whole export. If a writer
            // raced snapshot selection, don't assign a potentially stale tag.
            if !ticket.stream
                || response.status() != StatusCode::OK
                || Stamp::read(path).as_ref() != Some(&ticket.generation.stamp)
            {
                return;
            }
            let mut h = Sha256::new();
            h.update(ticket.generation.id.as_bytes());
            h.update(ticket.key);
            let tag = format!("W/\"{}\"", hex::encode(h.finalize()));
            response
                .headers_mut()
                .insert(header::ETAG, HeaderValue::from_str(&tag).expect("hex ETag"));
        }
        let headers = response.headers_mut();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-cache"),
        );
        if let Some(range) = headers.get(header::CONTENT_RANGE) {
            // A PDF range validates the full file. Never replay the slice
            // length or a partial response as metadata for a full HEAD.
            let Some(size) = range
                .to_str()
                .ok()
                .and_then(|s| s.split_once('/'))
                .and_then(|(_, v)| v.parse::<u64>().ok())
            else {
                return;
            };
            let mut full = headers.clone();
            full.remove(header::CONTENT_RANGE);
            full.insert(header::CONTENT_LENGTH, size.into());
            self.remember(ticket, &full);
        } else {
            self.remember(ticket, headers);
        }
    }

    fn remember(&self, ticket: Ticket, headers: &HeaderMap) {
        let cost = headers
            .iter()
            .fold(size_of::<Entry>() + size_of::<Key>(), |n, (k, v)| {
                n.saturating_add(size_of::<(axum::http::HeaderName, HeaderValue)>())
                    .saturating_add(k.as_str().len())
                    .saturating_add(v.len())
            });
        if cost > METADATA_BUDGET {
            return;
        }
        let mut index = self.0.lock().unwrap_or_else(|p| p.into_inner());
        // A slow render that started before a commit must never repopulate
        // the new generation. Arc identity avoids a wrapping sequence counter.
        if !index
            .generation
            .as_ref()
            .is_some_and(|g| Arc::ptr_eq(g, &ticket.generation))
        {
            return;
        }
        if let Some(old) = index.entries.remove(&ticket.key) {
            index.used -= old.cost;
        }
        while index.used > METADATA_BUDGET - cost {
            let Some((_, old)) = index.entries.pop_front() else {
                return;
            };
            index.used -= old.cost;
        }
        index.used += cost;
        index.entries.insert(
            ticket.key,
            Entry {
                headers: headers.clone(),
                cost,
            },
        );
    }
}

// A time-dependent page may still have a correct content ETag after rendering,
// but its old validator cannot authorize a shortcut on the next request.
#[derive(Clone)]
struct Volatile;

pub(crate) fn widgets<'a>(
    mut response: Response,
    mut widgets: impl Iterator<Item = &'a crate::model::Widget>,
) -> Response {
    if widgets.any(|w| match &w.body {
        WidgetBody::Traffic { .. } | WidgetBody::Weather { .. } => true,
        WidgetBody::Notice { starts, ends, .. } => !starts.is_empty() || !ends.is_empty(),
        WidgetBody::Calendar { .. } => w.calendar_month_view,
        _ => false,
    }) {
        response.extensions_mut().insert(Volatile);
    }
    response
}

fn key(app: &App, request: &Request) -> Option<(Key, bool)> {
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        || app.store.is_preview()
        || request.headers().contains_key(header::AUTHORIZATION)
        || request.headers().contains_key(header::COOKIE)
        || request.headers().contains_key(header::IF_UNMODIFIED_SINCE)
        || request.headers().contains_key(header::UPGRADE)
    {
        return None;
    }
    // Match the router's template, not an untrusted path prefix. In
    // particular, account, suggestion, audit and preview routes stay private.
    let path = request.uri().path();
    let stream = match request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
    {
        Some(
            "/sitemap.xml"
            | "/llms.txt"
            | "/llmsfull.txt"
            | "/llms-full.txt"
            | "/blogs/{id}/feed.rss"
            | "/blogs/{id}/feed.atom"
            | "/calendar.ics"
            | "/calendar/{file}"
            | "/exports/traffic.csv"
            | "/exports/site.json"
            | "/exports/site.xml"
            | "/exports/{widget}/{format}",
        ) => true,
        None if path.starts_with("/sitemap-") && path.ends_with(".xml") => true,
        Some(
            "/"
            | "/pages/{slug}"
            | "/widgets/{id}"
            | "/blogs/{id}/posts/{post}"
            | "/documents/{id}"
            | "/documents/{id}/original"
            | "/records/{id}"
            | "/ordinances/{id}"
            | "/ordinances/{id}/inline"
            | "/ordinances/collections/{id}/inline"
            | "/favicon.ico"
            | "/media/{digest}"
            | "/media/{digest}/screen/{width}"
            | "/exports"
            | "/exports/schema.json"
            | "/trust/{sequence}/document/{id}/original"
            | "/trust/protocol"
            | "/trust/protocol.html"
            | "/trust/traffic.html"
            | "/trust/witness.tar"
            | "/changes.atom"
            | "/publications.atom"
            | "/meetings.atom"
            | "/alerts.atom"
            | "/emergency/alerts.atom"
            | "/alerts/{file}"
            | "/emergency/alerts/{sequence}/cap.xml",
        ) => false,
        Some(route) if route.starts_with("/assets/") => false,
        None if path.ends_with(".html") => false,
        _ => return None,
    };
    // No search terms, tokens or arbitrary query data in the index.
    if request.uri().query().is_some_and(|q| {
        !q.is_empty() && !q.strip_prefix("lang=").is_some_and(crate::model::language)
    }) {
        return None;
    }
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host = hosts.next().map_or(&[][..], HeaderValue::as_bytes);
    if hosts.next().is_some() {
        return None;
    }
    let mut h = Sha256::new();
    for field in [
        app.public_origin.as_bytes(),
        app.websub_hub
            .as_ref()
            .map_or("", url::Url::as_str)
            .as_bytes(),
        host,
        request
            .uri()
            .authority()
            .map_or("", |s| s.as_str())
            .as_bytes(),
        request.uri().path_and_query()?.as_str().as_bytes(),
    ] {
        h.update(field.len().to_be_bytes());
        h.update(field);
    }
    Some((h.finalize().into(), stream))
}

// Any page can carry an emergency banner, and an alert can also grant
// temporary access to media. Check once per generation, using the existing
// connection for public host selection. Missing state disables reuse.
pub(crate) fn check_alert(request: &Request, conn: &rusqlite::Connection) {
    if let Some(generation) = request.extensions().get::<Arc<Generation>>() {
        generation.timed_alert.get_or_init(|| {
            crate::workflow::settings(conn)
                .map(|settings| {
                    settings
                        .emergency
                        .is_some_and(|message| message.active && message.expires.is_some())
                })
                .unwrap_or(true)
        });
    }
}

pub(crate) async fn serve(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let cache = &app.store.validators;
    let ticket = match key(&app, &request)
        .and_then(|key| Stamp::read(&app.store.path).map(|stamp| (key, stamp)))
    {
        Some(((key, stream), stamp)) => match cache.lookup(key, stream, stamp, &request) {
            Lookup::Render(t) => {
                request.extensions_mut().insert(t.generation.clone());
                Some(t)
            }
            Lookup::Hit(hit) => return hit,
        },
        None => None,
    };
    super::respond(request, next, ticket.map(|t| (&app.store, t))).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model,
        store::{Operation, Store},
        workflow,
    };
    use anyhow::Result;
    use axum::body::{Body, to_bytes};
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use tower::ServiceExt;

    #[test]
    fn weak_lists_and_opaque_commas() {
        let etag_matches = |line: &str, tag: &str| crate::etag_matches(line, tag, false);
        let tag = r#""town""#;
        assert!(etag_matches(r#" "other,one", W/"town" "#, tag));
        assert!(etag_matches(r#""other", "town""#, r#"W/"town""#));
        assert!(etag_matches("*", tag));
        assert!(!crate::etag_matches(r#""town""#, r#"W/"town""#, true));
        assert!(crate::etag_matches(r#"W/"other", "town""#, tag, true));
        for line in [
            r#""town"garbage"#,
            r#""town,other""#,
            "town",
            "W/town",
            r#""TOWN""#,
        ] {
            assert!(!etag_matches(line, tag), "{line}");
        }
    }

    #[tokio::test]
    async fn streamed_and_embedded_validators() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("feeds.db"), "primary")?;
        workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
        store.configure_public_files("https://example.test")?;
        let router = crate::public_router(crate::tests::app(store.clone())?);
        for url in [
            "/calendar.ics?lang=en",
            "/changes.atom",
            "/exports/site.xml",
            "/exports/site.json",
            "/sitemap.xml",
            "/llms.txt",
            "/assets/fonts/NotoSans.woff",
        ] {
            let get = router
                .clone()
                .oneshot(Request::get(url).body(Body::empty())?)
                .await?;
            assert_eq!(get.status(), StatusCode::OK, "{url}");
            let tag = get.headers()[header::ETAG].clone();
            let length = get.headers().get(header::CONTENT_LENGTH).cloned();
            let bytes = to_bytes(get.into_body(), usize::MAX).await?;
            assert!(!bytes.is_empty());
            if url.starts_with("/assets/") {
                assert_eq!(tag, format!("\"{}\"", hex::encode(Sha256::digest(&bytes))));
            } else {
                assert!(tag.to_str()?.starts_with("W/"));
                assert!(length.is_none());
            }
            let before = store.read_opens.load(Ordering::Relaxed);
            let head = router
                .clone()
                .oneshot(Request::head(url).body(Body::empty())?)
                .await?;
            assert_eq!(
                head.headers().get(header::CONTENT_LENGTH),
                length.as_ref(),
                "{url}"
            );
            assert_eq!(head.headers()[header::ETAG], tag);
            let conditional = router
                .clone()
                .oneshot(
                    Request::get(url)
                        .header(header::IF_NONE_MATCH, &tag)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(store.read_opens.load(Ordering::Relaxed), before, "{url}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn public_revalidation_skips_sqlite_and_tracks_publications() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("site.db"), "primary")?;
        workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
        let app = crate::tests::app(store.clone())?;
        let router = crate::public_router(app);
        let page = workflow::settings(&store.read()?)?.home.unwrap();
        let widget = model::id();
        let publish = |writer: &Store, title: &str, live: bool| {
            let rows = if live {
                json!([[{"id":widget,"type":"traffic","title":{"en":"Traffic"}}]])
            } else {
                json!([])
            };
            writer.change("admin", "approve", |_| {
                Ok((
                    vec![Operation::put(
                        "page",
                        &page,
                        json!({"slug":"home","title":{"en":title},"rows":rows}),
                    )?],
                    (),
                ))
            })
        };
        publish(&store, "First edition", false)?;
        let reads = || store.read_opens.load(Ordering::Relaxed);
        let send = async |builder: axum::http::request::Builder| -> Result<_> {
            let response = router.clone().oneshot(builder.body(Body::empty())?).await?;
            let (parts, body) = response.into_parts();
            Ok((
                parts.status,
                parts.headers,
                to_bytes(body, usize::MAX).await?,
            ))
        };
        let (status, headers, bytes) = send(Request::get("/")).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
        let tag = headers[header::ETAG].to_str()?;
        assert_eq!(tag, format!("\"{}\"", hex::encode(Sha256::digest(&bytes))));
        let before = reads();
        let (status, head, body) = send(Request::head("/")).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(head[header::CONTENT_LENGTH], bytes.len().to_string());
        assert_eq!(head[header::ETAG], tag);
        assert!(body.is_empty());
        for request in [
            Request::get("/")
                .header(header::IF_NONE_MATCH, "\"old\"")
                .header(header::IF_NONE_MATCH, format!("W/{tag}")),
            Request::head("/").header(header::IF_NONE_MATCH, "*"),
        ] {
            let (status, h, body) = send(request).await?;
            assert_eq!(status, StatusCode::NOT_MODIFIED);
            assert!(body.is_empty());
            assert!(!h.contains_key(header::CONTENT_LENGTH));
            assert_eq!(h[header::ETAG], tag);
            assert_eq!(h[header::CACHE_CONTROL], headers[header::CACHE_CONTROL]);
            assert_eq!(
                h[header::CONTENT_SECURITY_POLICY],
                headers[header::CONTENT_SECURITY_POLICY]
            );
        }
        let (status, h, body) = send(
            Request::get("/")
                .header(header::IF_MATCH, format!("W/{tag}"))
                .header(header::IF_NONE_MATCH, tag),
        )
        .await?;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert!(body.is_empty());
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            send(Request::head("/").header(header::IF_MATCH, tag))
                .await?
                .0,
            StatusCode::OK
        );
        assert_eq!(reads(), before);
        for req in [
            Request::get("/?lang=es"),
            Request::get("/").header(header::HOST, "other.example.test"),
            Request::get("/").header(header::COOKIE, "session=test"),
            Request::get("/").header(header::AUTHORIZATION, "Bearer test"),
        ] {
            let before = reads();
            send(req.header(header::IF_NONE_MATCH, tag)).await?;
            assert!(reads() > before);
        }
        let (status, _, full) =
            send(Request::get("/").header(header::IF_NONE_MATCH, "\"other\"")).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(full, bytes);

        // Hold a pre-publication render open through a commit.
        let key = *store
            .validators
            .0
            .lock()
            .unwrap()
            .entries
            .keys()
            .next()
            .unwrap();
        let ticket = Ticket {
            key,
            stream: false,
            generation: store
                .validators
                .0
                .lock()
                .unwrap()
                .generation
                .clone()
                .unwrap(),
        };
        publish(&store, "Second edition", false)?;
        store.validators.remember(ticket, &headers);
        assert!(store.validators.0.lock().unwrap().entries.is_empty());
        let (status, updated, body) =
            send(Request::get("/").header(header::IF_NONE_MATCH, tag)).await?;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(updated[header::ETAG], tag);
        assert!(std::str::from_utf8(&body)?.contains("Second edition"));

        let other = Store::open_existing(store.path.clone())?;
        publish(&other, "Third edition", false)?;
        let (status, current, body) =
            send(Request::get("/").header(header::IF_NONE_MATCH, &updated[header::ETAG])).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(std::str::from_utf8(&body)?.contains("Third edition"));
        publish(&store, "Live counters", true)?;
        let (status, h, _) =
            send(Request::get("/").header(header::IF_NONE_MATCH, &current[header::ETAG])).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        let before = reads();
        send(Request::head("/")).await?;
        assert!(reads() > before);
        Ok(())
    }
}
