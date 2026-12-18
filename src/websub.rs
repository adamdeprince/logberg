use std::{env, fmt::Write as _, io::Write, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::Query,
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{StreamExt, stream};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    App, Web, block, exports,
    model::{self, Document, Page, Record, Settings, Text, WidgetBody},
    public::{Search, Site, esc, local_url, tr},
    store, workflow,
};

pub const TOPICS: [(&str, &str); 5] = [
    ("/changes.atom", "Public change history"),
    ("/publications.atom", "New publications"),
    ("/news.atom", "Municipal news"),
    ("/meetings.atom", "Public meetings"),
    (crate::emergency::FEED, "Emergency alerts"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Feed {
    Changes,
    Publications,
    News,
    Meetings,
}

impl Feed {
    fn topic(self) -> (&'static str, &'static str) {
        TOPICS[match self {
            Self::Changes => 0,
            Self::Publications => 1,
            Self::News => 2,
            Self::Meetings => 3,
        }]
    }
}

pub fn configured() -> Result<Option<Url>> {
    env::var("MUNI_WEBSUB_HUB")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| {
            let url = Url::parse(&value).context("Invalid MUNI_WEBSUB_HUB URL")?;
            let loopback = url
                .host_str()
                .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]"));
            ensure!(
                (url.scheme() == "https" || (url.scheme() == "http" && loopback))
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && url.query().is_none(),
                "MUNI_WEBSUB_HUB must be a public HTTPS URL without credentials or a local HTTP hub"
            );
            Ok(url)
        })
        .transpose()
}

pub fn router() -> Router<App> {
    Router::new()
        .route(
            "/changes.atom",
            get(|app: App, Query(query)| atom(app, query, Feed::Changes)),
        )
        .route(
            "/publications.atom",
            get(|app: App, Query(query)| atom(app, query, Feed::Publications)),
        )
        .route(
            "/news.atom",
            get(|app: App, Query(query)| atom(app, query, Feed::News)),
        )
        .route(
            "/meetings.atom",
            get(|app: App, Query(query)| atom(app, query, Feed::Meetings)),
        )
}

pub(crate) fn canonical_topic(origin: &str, path: &str, lang: &str) -> String {
    format!("{}{}", origin.trim_end_matches('/'), local_url(path, lang))
}

pub(crate) fn hub_link(hub: Option<&Url>) -> String {
    hub.map_or_else(String::new, |hub| {
        format!(r#"<link rel="hub" href="{}"/>"#, esc(hub.as_str()))
    })
}

pub(crate) fn advertise(headers: &mut HeaderMap, topic: &str, hub: Option<&Url>) {
    if let Some(hub) = hub
        && let Ok(link) =
            HeaderValue::from_str(&format!("<{topic}>; rel=\"self\", <{hub}>; rel=\"hub\""))
    {
        headers.append(header::LINK, link);
    }
}

pub(crate) fn element(out: &mut String, name: &str, value: &str) {
    let valid = value.replace(
        |ch| !matches!(ch, '\u{9}' | '\u{a}' | '\u{d}' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'),
        "\u{fffd}",
    );
    let _ = writeln!(out, "<{name}>{}</{name}>", esc(&valid));
}

async fn atom(app: App, query: Search, feed: Feed) -> Web<Response> {
    let conn = app.store.read()?;
    conn.execute_batch("BEGIN").map_err(anyhow::Error::from)?;
    let site = Site::for_store(&conn, &app.store)?;
    let lang = site.lang(query.lang.as_deref()).to_owned();
    let (path, label) = feed.topic();
    let origin = app.public_origin.trim_end_matches('/').to_owned();
    let topic = canonical_topic(&origin, path, &lang);
    let name = model::localized(&site.settings.name, &lang, &site.settings.default_language).0;
    let (sequence, updated) = head(&conn, false)?;
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<feed xmlns=\"http://www.w3.org/2005/Atom\" xml:lang=\"{lang}\">\n"
    );
    element(&mut xml, "id", &topic);
    element(&mut xml, "title", &format!("{name} · {}", tr(&lang, label)));
    element(&mut xml, "updated", &updated);
    xml.push_str("<author>\n");
    element(&mut xml, "name", name);
    xml.push_str("</author>\n");
    let _ = write!(
        xml,
        r#"<link rel="self" href="{}"/>{}"#,
        esc(&topic),
        hub_link(app.websub_hub.as_ref())
    );
    let date = chrono::Utc::now().date_naive();
    let day = if feed == Feed::News {
        date.to_string()
    } else {
        String::new()
    };
    let tag = format!(
        "W/\"municipal-atom-v1-{sequence}-{day}-{}\"",
        hex::encode(Sha256::digest(xml.as_bytes()))
    );
    let body = exports::stream_bytes(move |out| {
        let entries = Entries {
            lang: &lang,
            origin: &origin,
            site: &site,
        };
        out.write_all(xml.as_bytes())?;
        match feed {
            Feed::Changes => changes(out, &conn, &entries)?,
            Feed::News => news(out, &conn, &entries, date)?,
            Feed::Publications | Feed::Meetings => publications(out, &conn, &entries, feed)?,
        }
        out.write_all(b"</feed>\n")?;
        Ok(())
    })
    .await?;
    let mut response = (
        [(header::CONTENT_TYPE, "application/atom+xml; charset=utf-8")],
        body,
    )
        .into_response();
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&tag).map_err(anyhow::Error::from)?,
    );
    advertise(response.headers_mut(), &topic, app.websub_hub.as_ref());
    Ok(response)
}

struct Entries<'a> {
    lang: &'a str,
    origin: &'a str,
    site: &'a Site,
}

impl Entries<'_> {
    fn local<'a>(&self, title: &'a Text) -> &'a str {
        model::localized(title, self.lang, &self.site.settings.default_language).0
    }

    fn write(
        &self,
        out: &mut dyn Write,
        id: &str,
        title: &str,
        updated: &str,
        uri: &str,
        summary: &str,
    ) -> Result<()> {
        let url = format!("{}{}", self.origin, local_url(uri, self.lang));
        let mut xml = String::from("<entry>\n");
        element(&mut xml, "id", &format!("{}{id}", self.origin));
        element(&mut xml, "title", title);
        element(&mut xml, "updated", updated);
        if !summary.is_empty() {
            element(&mut xml, "summary", summary);
        }
        let _ = writeln!(xml, r#"<link rel="alternate" href="{}"/>"#, esc(&url));
        out.write_all(xml.as_bytes())?;
        out.write_all(b"</entry>\n")?;
        Ok(())
    }
}

fn changes(out: &mut dyn Write, conn: &Connection, entries: &Entries<'_>) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT sequence, MIN(published_at), COUNT(*) FROM public_history GROUP BY sequence ORDER BY sequence DESC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let sequence: i64 = row.get(0)?;
        let time = row.get_ref(1)?.as_str()?;
        let count: i64 = row.get(2)?;
        entries.write(
            out,
            &format!("/trust#publication-{sequence}"),
            &format!("{} #{sequence}", tr(entries.lang, "Published change")),
            time,
            &format!("/trust?before={}", sequence.saturating_add(1)),
            &format!("{} · {count}", tr(entries.lang, "Changed items")),
        )?;
    }
    Ok(())
}

fn publications(
    out: &mut dyn Write,
    conn: &Connection,
    entries: &Entries<'_>,
    feed: Feed,
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT h.sequence,h.kind,h.id,h.published_at,o.value
         FROM public_history h JOIN objects o ON o.kind=h.kind AND o.id=h.id AND o.revision=h.sequence
         WHERE h.action='Published' AND h.kind IN ('page','document','record','ordinance_item')
         ORDER BY h.sequence DESC,h.kind,h.id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let sequence: i64 = row.get(0)?;
        let kind = row.get_ref(1)?.as_str()?;
        let id = row.get_ref(2)?.as_str()?;
        let sent = row.get_ref(3)?.as_str()?;
        let raw = row.get_ref(4)?.as_str()?;
        let (title, target, summary) = match kind {
            "document" => {
                let item: Document = serde_json::from_str(raw)?;
                if !entries.site.visible_doc(&item)
                    || !item.in_language(entries.lang)
                    || (feed == Feed::Meetings
                        && !item.viewers.iter().any(|id| {
                            entries
                                .site
                                .widget(id)
                                .is_some_and(|viewer| viewer.meeting_materials)
                        }))
                {
                    continue;
                }
                (item.title, format!("/documents/{id}"), String::new())
            }
            "record" => {
                let item: Record = serde_json::from_str(raw)?;
                let Some(widget) = entries.site.record_viewer(&item.widget) else {
                    continue;
                };
                if feed == Feed::Meetings && !matches!(widget.body, WidgetBody::Calendar { .. }) {
                    continue;
                }
                if !matches!(
                    widget.body,
                    WidgetBody::Records { .. } | WidgetBody::Calendar { .. }
                ) {
                    continue;
                }
                let summary = if item.cancelled {
                    format!("{} · {}", tr(entries.lang, "Cancelled"), item.occurrence())
                } else {
                    item.occurrence().into_owned()
                };
                (item.title, format!("/records/{id}"), summary)
            }
            "page" if feed == Feed::Publications => {
                let page: Page = serde_json::from_str(raw)?;
                let Some(path) = entries.site.path(id) else {
                    continue;
                };
                (page.title, path, String::new())
            }
            "ordinance_item" if feed == Feed::Publications => {
                let item: model::OrdinanceItem = serde_json::from_str(raw)?;
                if !entries
                    .site
                    .widget(&item.widget)
                    .is_some_and(|widget| matches!(widget.body, WidgetBody::Ordinances))
                {
                    continue;
                }
                (item.title, format!("/ordinances/{id}"), String::new())
            }
            _ => continue,
        };
        entries.write(
            out,
            &format!("/trust/{sequence}/{kind}/{id}"),
            entries.local(&title),
            sent,
            &target,
            &summary,
        )?;
    }
    Ok(())
}

fn news(
    out: &mut dyn Write,
    conn: &Connection,
    entries: &Entries<'_>,
    date: chrono::NaiveDate,
) -> Result<()> {
    let today = date.to_string();
    let mut stmt = conn.prepare(
        "SELECT h.sequence,h.published_at,o.value FROM public_history h
         JOIN objects o ON o.kind='page' AND o.id=h.id AND o.revision=h.sequence
         WHERE h.kind='page' AND h.action='Published' ORDER BY h.sequence DESC,h.id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let sequence: i64 = row.get(0)?;
        let published = row.get_ref(1)?.as_str()?;
        let page: Page = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
        for widget in page.rows.into_iter().flatten() {
            let WidgetBody::Notice { text, starts, ends } = &widget.body else {
                continue;
            };
            if (!starts.is_empty() && starts > &today) || (!ends.is_empty() && ends < &today) {
                continue;
            }
            let target = format!("/widgets/{}", widget.id);
            entries.write(
                out,
                &format!("{target}#publication-{sequence}"),
                entries.local(&widget.title),
                published,
                &target,
                entries.local(text),
            )?;
        }
    }
    Ok(())
}

fn head(conn: &Connection, alerts: bool) -> Result<(i64, String)> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(sequence),0), COALESCE(MAX(published_at),'1970-01-01T00:00:00Z')
         FROM public_history WHERE NOT ?1 OR kind IN ('settings','emergency')",
        [alerts],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

struct Ping {
    topic: String,
    key: String,
    version: String,
}

fn pending(app: &App, hub: &Url) -> Result<Vec<Ping>> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction()?;
    if store::local(&tx, "role")?.as_deref() != Some("primary") {
        return Ok(Vec::new());
    }
    let Settings { languages, .. } = workflow::settings(&tx)?;
    let (site, _) = head(&tx, false)?;
    let (alerts, _) = head(&tx, true)?;
    let mut pending = Vec::new();
    // Put emergencies first so a slow hub cannot delay them behind all other topics.
    for (path, _) in TOPICS.into_iter().rev() {
        let version = if path == crate::emergency::FEED {
            alerts.to_string()
        } else if path == "/news.atom" {
            format!("{site}:{}", chrono::Utc::now().date_naive())
        } else {
            site.to_string()
        };
        for lang in &languages {
            let topic = canonical_topic(&app.public_origin, path, lang);
            let key = format!(
                "websub:{}",
                hex::encode(Sha256::digest(format!("{hub}\n{topic}")))
            );
            if store::local(&tx, &key)?.as_deref() != Some(&version) {
                pending.push(Ping {
                    topic,
                    key,
                    version: version.clone(),
                });
            }
        }
    }
    Ok(pending)
}

pub async fn run(app: App) {
    let Some(hub) = app.websub_hub.clone() else {
        return;
    };
    let mut changes = app.store.updates();
    loop {
        let jobs = block({
            let (app, hub) = (app.clone(), hub.clone());
            move || pending(&app, &hub)
        })
        .await;
        match jobs {
            Ok(jobs) => {
                stream::iter(jobs)
                    .map(|job| publish(&app, &hub, job))
                    .buffer_unordered(8)
                    .for_each(|result| async {
                        if let Err(error) = result {
                            tracing::warn!(%error, "WebSub hub notification will retry");
                        }
                    })
                    .await
            }
            Err(error) => tracing::warn!(%error, "Read WebSub publication state"),
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(30)) => {},
            result = changes.changed() => if result.is_err() { break; }
        }
    }
}

async fn publish(app: &App, hub: &Url, job: Ping) -> Result<()> {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("hub.mode", "publish")
        .append_pair("hub.url", &job.topic)
        .finish();
    let response = app
        .http
        .post(hub.clone())
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(12))
        .body(form)
        .send()
        .await?;
    ensure!(
        response.status().is_success(),
        "WebSub hub responded with {}",
        response.status()
    );
    let store = app.store.clone();
    block(move || store::set(&*store.lock()?, &job.key, job.version)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn websub_tracks_public_topics_and_does_not_ping_working_drafts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store::Store::open(dir.path().join("websub.sqlite3"), "primary")?;
        workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
        let mut app = crate::tests::app(store.clone())?;
        let hub = Url::parse("https://hub.example.test/")?;
        app.websub_hub = Some(hub.clone());
        let (public, _) = crate::routers(app.clone());
        let get_feed = |path| {
            let public = public.clone();
            async move {
                let response = public
                    .oneshot(Request::get(path).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), axum::http::StatusCode::OK);
                assert!(
                    response.headers()[header::LINK]
                        .to_str()?
                        .contains("https://hub.example.test/")
                );
                let bytes = to_bytes(response.into_body(), usize::MAX).await?;
                Ok::<_, anyhow::Error>(String::from_utf8(bytes.to_vec())?)
            }
        };
        let initial = pending(&app, &hub)?;
        assert_eq!(initial.len(), TOPICS.len());
        {
            let conn = store.lock()?;
            for job in initial {
                assert!(
                    job.topic.starts_with("https://example.test/")
                        && job.topic.ends_with("?lang=en")
                );
                store::set(&conn, &job.key, job.version)?;
            }
        }
        let draft = workflow::new_draft(&store, "admin", "Working changes".into())?;
        assert!(pending(&app, &hub)?.is_empty());
        let settings = workflow::settings(&store.read()?)?;
        let new_page = model::id();
        workflow::save(
            &store,
            "admin",
            &draft,
            vec![workflow::Proposed {
                kind: "page".into(),
                target: new_page,
                value: Some(serde_json::json!({
                    "slug":"new", "title":{"en":"Published page"},
                    "rows":[[{
                        "id":model::id(), "type":"notice", "title":{"en":"Street sweeping"},
                        "text":{"en":"Move cars by nine."}, "starts":"", "ends":""
                    }]]
                })),
                observed_revision: None,
            }],
            workflow::draft(&store.read()?, &draft)?.revision,
        )?;
        assert_eq!(settings.home, workflow::settings(&store.read()?)?.home);
        assert!(pending(&app, &hub)?.is_empty());
        assert!(!get_feed("/news.atom").await?.contains("Street sweeping"));
        workflow::action(&store, "admin", &draft, "submit")?;
        workflow::action(&store, "admin", &draft, "approve")?;
        let jobs = pending(&app, &hub)?;
        assert_eq!(jobs.len(), TOPICS.len() - 1);
        assert!(jobs.iter().all(|job| !job.topic.contains("/alerts.atom")));
        let news = get_feed("/news.atom").await?;
        let news = roxmltree::Document::parse(&news)?;
        assert!(
            news.descendants().any(|node| {
                node.has_tag_name("title") && node.text() == Some("Street sweeping")
            })
        );
        assert!(
            get_feed("/publications.atom")
                .await?
                .contains("Published page")
        );
        assert!(get_feed("/changes.atom").await?.contains("/trust?before="));
        Ok(())
    }
}
