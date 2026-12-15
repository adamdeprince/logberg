use std::fmt::Write as _;

use anyhow::{Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path, Query},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use rusqlite::{Connection, params};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};

use crate::{
    App, Error, Web,
    model::{self, Document, OrdinanceItem, Record, Text, WidgetBody},
    public::{Site, esc, local_url, template, tr},
    store::{self, Store},
};

pub fn router() -> Router<App> {
    Router::new()
        .route("/sitemap.xml", get(sitemap))
        .route("/{file}", get(sitemap_part))
        .route("/llms.txt", get(llms))
        .route("/llmsfull.txt", get(llms_full))
        .route("/llms-full.txt", get(llms_full))
        .route("/trust", get(trust))
        .route(
            "/trust/{sequence}/{kind}/{id}",
            get(crate::history::compare),
        )
        .route(
            "/trust/{sequence}/document/{id}/original",
            get(crate::history::original),
        )
}

pub fn validate_origin(origin: &str) -> Result<String> {
    let url = url::Url::parse(origin)?;
    ensure!(
        matches!(url.scheme(), "https" | "http")
            && url.has_host()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "MUNI_PUBLIC_ORIGIN must be an HTTP or HTTPS origin"
    );
    Ok(url.origin().ascii_serialization())
}

fn write_fragment(conn: &Connection, name: &str, fragment: &str) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO publication_files SELECT ?1, COALESCE(MAX(position),0)+1, ?2
         FROM publication_files WHERE name=?1",
    )?
    .execute(params![name, fragment])?;
    Ok(())
}

const XML: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
    "<?xml-stylesheet type=\"text/css\" href=\"assets/site.css\"?>\n",
);
const URLSET: &str = "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n";
const URLSET_END: &str = "</urlset>\n";
// The sitemap format limits each uncompressed file to 50,000 URLs and 50 MiB.
const SITEMAP_ENTRIES: usize = 50_000;
const SITEMAP_BYTES: usize = 52_428_800;

struct Files<'a> {
    conn: &'a Connection,
    origin: &'a str,
    prefix: &'a str,
    part: u64,
    urls: usize,
    bytes: usize,
}

impl<'a> Files<'a> {
    fn new(conn: &'a Connection, origin: &'a str, prefix: &'a str) -> Result<Self> {
        let mut files = Self {
            conn,
            origin,
            prefix,
            part: 1,
            urls: 0,
            bytes: 0,
        };
        files.start_part()?;
        Ok(files)
    }

    fn write(&self, name: &str, fragment: &str) -> Result<()> {
        write_fragment(self.conn, &format!("{}{name}", self.prefix), fragment)
    }

    fn part_name(&self) -> String {
        format!("sitemap-{}.xml", self.part)
    }

    fn start_part(&mut self) -> Result<()> {
        self.urls = 0;
        self.bytes = XML.len() + URLSET.len() + URLSET_END.len();
        self.write(&self.part_name(), &format!("{XML}{URLSET}"))
    }

    fn add_url(&mut self, path: &str) -> Result<()> {
        let fragment = format!("<url><loc>{}{}</loc></url>\n", esc(self.origin), esc(path));
        if self.urls == SITEMAP_ENTRIES || fragment.len() > SITEMAP_BYTES - self.bytes {
            self.write(&self.part_name(), URLSET_END)?;
            self.part = self
                .part
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("Sitemap part overflow"))?;
            self.start_part()?;
        }
        ensure!(
            fragment.len() <= SITEMAP_BYTES - self.bytes,
            "URL is too large for a sitemap entry"
        );
        self.write(&self.part_name(), &fragment)?;
        self.bytes += fragment.len();
        self.urls += 1;
        Ok(())
    }

    fn finish(self) -> Result<()> {
        self.write(&self.part_name(), URLSET_END)?;
        if self.part == 1 {
            self.conn.execute(
                "UPDATE publication_files SET name=?1 WHERE name=?2",
                [
                    format!("{}sitemap.xml", self.prefix),
                    format!("{}sitemap-1.xml", self.prefix),
                ],
            )?;
        } else {
            ensure!(
                self.part <= SITEMAP_ENTRIES as u64,
                "Sitemap index exceeds the sitemap format"
            );
            let open = format!(
                "{XML}<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n"
            );
            let close = "</sitemapindex>\n";
            let mut bytes = open.len() + close.len();
            self.write("sitemap.xml", &open)?;
            for part in 1..=self.part {
                let fragment = format!(
                    "<sitemap><loc>{}/sitemap-{part}.xml</loc></sitemap>\n",
                    esc(self.origin)
                );
                ensure!(
                    fragment.len() <= SITEMAP_BYTES - bytes,
                    "Sitemap index exceeds the sitemap format"
                );
                bytes += fragment.len();
                self.write("sitemap.xml", &fragment)?;
            }
            self.write("sitemap.xml", close)?;
        }
        Ok(())
    }

    fn entry(
        &mut self,
        site: &Site,
        path: &str,
        title: &Text,
        body: impl Fn(&str) -> String,
        directory: bool,
        language: Option<&str>,
    ) -> Result<()> {
        for lang in &site.settings.languages {
            if language.is_some_and(|language| language != lang) {
                continue;
            }
            let primary = lang == &site.settings.default_language;
            let path = if primary {
                path.to_owned()
            } else {
                local_url(path, lang)
            };
            let url = format!("{}{path}", self.origin);
            let title = localized(site, title, lang);
            let title = markdown_label(title);
            self.add_url(&path)?;
            if directory && primary {
                self.write("llms.txt", &format!("- [{title}]({url})\n"))?;
            }
            let body = body(lang);
            self.write(
                "llmsfull.txt",
                &format!("\n## {title}\n\n<{url}>\n\n{}\n", body.trim()),
            )?;
        }
        Ok(())
    }
}

fn localized<'a>(site: &Site, text: &'a Text, lang: &str) -> &'a str {
    model::localized(text, lang, &site.settings.default_language).0
}

fn markdown_label(value: &str) -> String {
    value
        .replace(['\r', '\n'], " ")
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn rebuild(conn: &Connection, origin: &str) -> Result<()> {
    let mut site = Site::load(conn)?;
    conn.execute("DELETE FROM publication_files", [])?;
    build_files(conn, &site, origin, "")?;
    store::for_each(conn, "virtual_host", |_, value| {
        let host: crate::virtual_hosts::VirtualHost = model::decode(value, "virtual_host")?;
        site.settings.home = Some(host.home);
        let origin = crate::virtual_hosts::origin(origin, &host.hostname)?;
        build_files(conn, &site, &origin, &format!("{}/", host.hostname))
    })
}

fn build_files(conn: &Connection, site: &Site, origin: &str, prefix: &str) -> Result<()> {
    let default = &site.settings.default_language;
    let title = markdown_label(localized(site, &site.settings.name, default));
    let mut files = Files::new(conn, origin, prefix)?;
    files.write(
        "llms.txt",
        &format!("# {title}\n\n> Official municipal website.\n\n## Pages\n\n"),
    )?;
    files.write("llmsfull.txt", &format!("# {title}\n"))?;

    if let Some(message) = site.settings.active_emergency() {
        files.entry(
            site,
            "/emergency",
            &message.title,
            |lang| {
                format!(
                    "{}\n\n{}",
                    localized(site, &message.summary, lang),
                    model::html_text(localized(site, &message.html, lang))
                )
            },
            true,
            None,
        )?;
    }
    if site.settings.home.is_none() {
        files.entry(
            site,
            "/",
            &site.settings.name,
            |_| String::new(),
            true,
            None,
        )?;
    }
    for (id, page) in &site.pages {
        if let Some(path) = site.path(id) {
            files.entry(site, &path, &page.title, |_| String::new(), true, None)?;
        }
    }
    files.write(
        "llms.txt",
        &format!(
            "\n## Public data\n\n- [Public change history]({origin}/trust)\n- [Public downloads]({origin}/exports)\n- [Full site text]({origin}/llmsfull.txt)\n"
        ),
    )?;
    files.add_url("/trust")?;
    files.add_url("/exports")?;
    for widget in site.widgets() {
        if let WidgetBody::Notice { starts, ends, .. } = &widget.body
            && (!starts.is_empty() || !ends.is_empty())
        {
            // Scheduled notices can appear or disappear without a new publication.
            continue;
        }
        let mut title = widget.title.clone();
        if title.values().all(|title| title.trim().is_empty()) {
            title.insert(default.clone(), widget.body.kind().to_owned());
        }
        files.entry(
            site,
            &format!("/widgets/{}", widget.id),
            &title,
            |lang| match &widget.body {
                WidgetBody::Content { html, .. } => model::html_text(localized(site, html, lang)),
                WidgetBody::Banner { text, .. }
                | WidgetBody::Notice { text, .. }
                | WidgetBody::Contact { text, .. } => localized(site, text, lang).to_owned(),
                WidgetBody::ServiceGuide { guide } => guide
                    .texts()
                    .map(|text| localized(site, text, lang))
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            },
            false,
            None,
        )?;
        if let WidgetBody::Blog { posts } = &widget.body {
            for post in posts {
                files.entry(
                    site,
                    &crate::blog::post_path(&widget.id, &post.id),
                    &post.title,
                    |lang| model::html_text(localized(site, &post.html, lang)),
                    false,
                    None,
                )?;
            }
        }
    }
    store::for_each(conn, "document", |id, value| {
        let item: Document = model::decode(value, "document")?;
        if site.visible_doc(&item) {
            files.entry(
                site,
                &format!("/documents/{id}"),
                &item.title,
                |lang| {
                    [
                        localized(site, &item.accessibility.description, lang),
                        localized(site, &item.accessibility.transcription, lang),
                    ]
                    .join("\n\n")
                },
                false,
                item.language.as_deref(),
            )?;
        }
        Ok(())
    })?;
    store::for_each(conn, "record", |id, value| {
        let record: Record = model::decode(value, "record")?;
        let Some(widget) = site.widget(&record.widget) else {
            return Ok(());
        };
        let (WidgetBody::Records { fields } | WidgetBody::Calendar { fields }) = &widget.body
        else {
            return Ok(());
        };
        files.entry(
            site,
            &format!("/records/{id}"),
            &record.title,
            |lang| {
                let fields = fields
                    .iter()
                    .filter_map(|field| {
                        let value = record.fields.get(&field.name)?;
                        let value =
                            model::localized_field(value, lang, &site.settings.default_language)
                                .map_or_else(|| value.to_string(), |(text, _)| text.to_owned());
                        Some(format!("{} — {value}", localized(site, &field.label, lang)))
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                [record.occurrence().as_ref(), &fields]
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            },
            false,
            None,
        )
    })?;
    store::for_each(conn, "ordinance_item", |id, value| {
        let item: OrdinanceItem = model::decode(value, "ordinance_item")?;
        if site
            .widget(&item.widget)
            .is_some_and(|widget| matches!(widget.body, WidgetBody::Ordinances))
        {
            let title = if item.title.is_empty() {
                Text::from([(default.clone(), tr(default, "Ordinances").to_owned())])
            } else {
                item.title
            };
            files.entry(
                site,
                &format!("/ordinances/{id}"),
                &title,
                |lang| model::html_text(localized(site, &item.html, lang)),
                false,
                None,
            )?;
        }
        Ok(())
    })?;
    files.finish()
}

async fn sitemap(app: App) -> Web<Response> {
    serve(app.store, "sitemap.xml".into(), "application/xml").await
}

async fn sitemap_part(app: App, Path(name): Path<String>) -> Web<Response> {
    let valid = name
        .strip_prefix("sitemap-")
        .and_then(|s| s.strip_suffix(".xml"))
        .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    if !valid {
        return Err(Error::missing("Sitemap not found"));
    }
    serve(app.store, name, "application/xml").await
}

async fn llms(app: App) -> Web<Response> {
    serve(app.store, "llms.txt".into(), "text/plain; charset=utf-8").await
}

async fn llms_full(app: App) -> Web<Response> {
    serve(
        app.store,
        "llmsfull.txt".into(),
        "text/plain; charset=utf-8",
    )
    .await
}

async fn serve(store: Store, name: String, mime: &'static str) -> Web<Response> {
    let name = match &store.virtual_host {
        Some(host) => format!("{}/{name}", host.hostname),
        None => name,
    };
    let (ready, started) = oneshot::channel();
    // Queue at most one fragment ahead of the HTTP consumer. The read snapshot
    // keeps the response on one publication even if another commits mid-stream.
    let (sender, receiver) = mpsc::channel(1);
    tokio::task::spawn_blocking(move || {
        let send = || -> Result<()> {
            let mut conn = store.read()?;
            let tx = conn.transaction()?;
            let mut query = tx.prepare(
                "SELECT fragment FROM publication_files WHERE name=?1 ORDER BY position",
            )?;
            let mut rows = query.query([name])?;
            let mut row = rows.next()?;
            if ready.send(row.is_some()).is_err() {
                return Ok(());
            }
            while let Some(fragment) = row {
                let bytes: String = fragment.get(0)?;
                if sender
                    .blocking_send(Ok::<_, std::io::Error>(Bytes::from(bytes)))
                    .is_err()
                {
                    break;
                }
                row = rows.next()?;
            }
            Ok(())
        };
        if let Err(error) = send() {
            tracing::error!(%error, "Read pregenerated publication file");
            let _ = sender.blocking_send(Err(std::io::Error::other("Read publication file")));
        }
    });
    if !started
        .await
        .map_err(|_| Error::from(anyhow::anyhow!("Publication file could not be read")))?
    {
        return Err(Error::missing("Publication file not found"));
    }
    let stream = futures_util::stream::unfold(receiver, |mut rx| async {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(mime)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

#[derive(Deserialize)]
struct HistoryQuery {
    lang: Option<String>,
    before: Option<i64>,
}

async fn trust(app: App, Query(query): Query<HistoryQuery>) -> Web<Html<String>> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::load(&tx)?;
    let lang = site.lang(query.lang.as_deref());
    let title = tr(lang, "Public change history");
    let mut body = format!(
        "<h1>{title}</h1><p>{}</p>
        <p class=\"row\"><a href=\"/exports/site.json\">{}</a>
        <a href=\"/exports/site.xml\">{}</a></p>",
        tr(lang, "Review changes published on this municipal website."),
        tr(lang, "Download current site (JSON)"),
        tr(lang, "Download current site (XML)"),
    );
    if let Some((identity, _)) = crate::audit::identity(&tx)? {
        let fingerprint = hex::encode(identity.key);
        let _ = write!(
            body,
            "<section><h2>{}</h2>
            <p>{} <code>{fingerprint}</code></p><p>{} {}</p><p>{}</p>
            <p class=\"row\"><a href=\"/audit/head\">{}</a>
            <a href=\"/audit/genesis\">{}</a> <a href=\"/audit/export\">{}</a></p></section>",
            tr(lang, "Independent verification"),
            tr(lang, "Municipal key fingerprint"),
            tr(
                lang,
                "Confirm this fingerprint through a separate municipal channel before trusting it."
            ),
            tr(
                lang,
                "Witnesses retain and verify signed checkpoints from this site independently. A checkpoint authenticates the history it covers. It cannot establish whether every real-world event was recorded."
            ),
            tr(
                lang,
                "Witness collection is optional for this installation."
            ),
            tr(lang, "Signed audit head"),
            tr(lang, "Genesis record"),
            tr(lang, "Download signed history"),
        );
    }
    let mut stmt = tx
        .prepare(
            "SELECT sequence, kind, id, action, published_at, author, approver FROM public_history
         WHERE sequence IN (SELECT DISTINCT sequence FROM public_history
              WHERE (?1 IS NULL OR sequence < ?1) ORDER BY sequence DESC LIMIT 26)
         ORDER BY sequence DESC, kind, id",
        )
        .map_err(anyhow::Error::from)?;
    let mut rows = stmt.query([query.before]).map_err(anyhow::Error::from)?;
    let mut last = None;
    let mut count = 0;
    let mut older = false;
    body.push_str("<ol class=\"items\">");
    while let Some(row) = rows.next().map_err(anyhow::Error::from)? {
        let sequence: i64 = row.get(0).map_err(anyhow::Error::from)?;
        if last != Some(sequence) {
            if count == 25 {
                older = true;
                break;
            }
            if last.is_some() {
                body.push_str("</ul></li>");
            }
            last = Some(sequence);
            count += 1;
            let date: String = row.get(4).map_err(anyhow::Error::from)?;
            let author: String = row.get(5).map_err(anyhow::Error::from)?;
            let approver: String = row.get(6).map_err(anyhow::Error::from)?;
            let author = if author.is_empty() {
                tr(lang, "Municipal staff")
            } else {
                &author
            };
            let date = esc(&date);
            let _ = write!(
                body,
                "<li><h2><time datetime=\"{date}\">{date}</time></h2><p>{} {}",
                tr(lang, "Prepared by"),
                esc(author)
            );
            if !approver.is_empty() {
                let _ = write!(body, " · {} {}", tr(lang, "Approved by"), esc(&approver));
            }
            body.push_str("</p><ul>");
        }
        let kind: String = row.get(1).map_err(anyhow::Error::from)?;
        let id: String = row.get(2).map_err(anyhow::Error::from)?;
        let action: String = row.get(3).map_err(anyhow::Error::from)?;
        let resource_kind = kind;
        let kind = match resource_kind.as_str() {
            "settings" => "site settings",
            "virtual_host" => "virtual host",
            "emergency" => "the emergency message",
            "page" => "page",
            "document" => "document",
            "record" => "record",
            "ordinance_item" => "ordinance item",
            _ => continue,
        };
        let action = tr(lang, &action);
        let kind = tr(lang, kind);
        if matches!(lang.split('-').next(), Some("es" | "fr")) {
            let _ = write!(body, "<li>{kind} · {}", esc(action));
        } else {
            let _ = write!(body, "<li>{} {kind}", esc(action));
        }
        if model::identifier(&id) {
            let _ = write!(body, " <code>{id}</code>");
        }
        let href = local_url(&format!("/trust/{sequence}/{resource_kind}/{id}"), lang);
        let _ = write!(
            body,
            " · <a href=\"{}\">{}</a></li>",
            esc(&href),
            tr(lang, "View change")
        );
    }
    if last.is_some() {
        body.push_str("</ul></li>");
    }
    body.push_str("</ol>");
    if last.is_none() {
        let _ = write!(
            body,
            "<p>{}</p>",
            tr(lang, "No published changes on this page.")
        );
    }
    if let Some(last) = last.filter(|_| older) {
        let href = esc(&local_url(&format!("/trust?before={last}"), lang));
        let _ = write!(
            body,
            "<p><a href=\"{href}\">{}</a></p>",
            tr(lang, "Older changes")
        );
    }
    Ok(template(&site, lang, title, "/trust", body))
}
