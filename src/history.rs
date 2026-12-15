use std::fmt::Write as _;

use anyhow::Result;
use axum::{
    extract::{Path, Query, RawQuery, State},
    http::header,
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use similar::{Algorithm, ChangeTag, TextDiff};

use crate::{
    App, Error, Web,
    model::{self, Document, Link, OrdinanceItem, Page, Record, Settings, Text, WidgetBody},
    public::{Search, Site, esc, local_url, template, tr},
    store,
};

struct Version {
    sequence: i64,
    value: Option<Value>,
    checkpoint: Option<String>,
}

pub async fn original(
    State(app): State<App>,
    Path((sequence, id)): Path<(i64, String)>,
    RawQuery(query): RawQuery,
) -> Web<Response> {
    if !model::identifier(&id) {
        return Err(Error::missing("Document version unavailable"));
    }
    let (snapshot, document, info) = crate::block(move || {
        let snapshot = app.store.read()?;
        snapshot.execute_batch("BEGIN")?;
        let site = Site::load(&snapshot)?;
        if !history_visible(&snapshot, &site, "document", &id, sequence)? {
            return Ok(None);
        }
        let Some((_, version)) = versions(&snapshot, "document", &id, sequence)? else {
            return Ok(None);
        };
        let Some(value) = &version.value else {
            return Ok(None);
        };
        let document: Document = model::decode(value.clone(), "document")?;
        if version.sequence != sequence || !file_available(&snapshot, &id, &document, &version)? {
            return Ok(None);
        }
        let (_, info) = store::asset_info(&snapshot, &document.asset)?;
        Ok(Some((snapshot, document, info)))
    })
    .await?
    .ok_or_else(|| Error::missing("Document version unavailable"))?;
    crate::public::stream_asset(
        app.image_cache,
        snapshot,
        document.asset,
        info,
        Some(&document.filename),
        crate::image_delivery::bypass_insert(query.as_deref()),
    )
    .await
}

pub async fn compare(
    State(app): State<App>,
    Path((sequence, kind, id)): Path<(i64, String, String)>,
    Query(query): Query<Search>,
) -> Web<Response> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::load(&tx)?;
    let lang = site.lang(query.lang.as_deref());
    let resource = match (kind.as_str(), id.as_str()) {
        ("settings", "site") => "site settings",
        ("virtual_host", id) if model::identifier(id) => "virtual host",
        ("emergency", "site") => "the emergency message",
        ("page", id) if model::identifier(id) => "page",
        ("document", id) if model::identifier(id) => "document",
        ("record", id) if model::identifier(id) => "record",
        ("ordinance_item", id) if model::identifier(id) => "ordinance item",
        _ => return Err(Error::missing("Change not found")),
    };
    let published_at: String = tx
        .query_row(
            "SELECT published_at FROM public_history WHERE sequence=?1 AND kind=?2 AND id=?3",
            params![sequence, kind, id],
            |row| row.get(0),
        )
        .optional()
        .map_err(anyhow::Error::from)?
        .ok_or_else(|| Error::missing("Change not found"))?;
    let heading = tr(lang, "Published change");
    let mut body = format!(
        "<p><a href=\"{}\">{}</a></p><h1>{heading}</h1><p>{} · <time datetime=\"{}\">{}</time></p>",
        esc(&local_url("/trust", lang)),
        tr(lang, "Public change history"),
        tr(lang, resource),
        esc(&published_at),
        esc(&published_at),
    );
    if history_visible(&tx, &site, &kind, &id, sequence)? {
        let Some((before, after)) = versions(&tx, &kind, &id, sequence)? else {
            return Err(Error::missing("Change not found"));
        };
        let mut content =
            |version: &Version| -> Result<_> { content(&tx, &site, &kind, &id, version, lang) };
        let (old, old_file) = before
            .as_ref()
            .map(&mut content)
            .transpose()?
            .unwrap_or_default();
        let (new, new_file) = content(&after)?;
        let (removed, added) = compare_text(&old, &new, lang);
        if old == new {
            let _ = write!(
                body,
                "<p>{}</p>",
                tr(lang, "No text changed in this language.")
            );
        }
        body.push_str("<div class=\"history-versions\">");
        for (label, text, file) in [("Before", removed, old_file), ("After", added, new_file)] {
            let _ = write!(
                body,
                "<section class=\"panel\"><h2>{}</h2>",
                tr(lang, label)
            );
            if text.is_empty() {
                let _ = write!(body, "<p>{}</p>", tr(lang, "No published content."));
            } else {
                let _ = write!(
                    body,
                    "<div class=\"history-text\" dir=\"auto\">{text}</div>"
                );
            }
            if let Some(file) = file {
                let _ = write!(
                    body,
                    "<p><a href=\"{}\">{}</a></p>",
                    esc(&file),
                    tr(lang, "Download this version")
                );
            }
            body.push_str("</section>");
        }
        body.push_str("</div>");
    } else {
        let _ = write!(
            body,
            "<p>{}</p>",
            tr(
                lang,
                "The contents of this record are no longer publicly available."
            )
        );
    }
    let route = format!("/trust/{sequence}/{kind}/{id}");
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        template(&site, lang, heading, &route, body),
    )
        .into_response())
}

fn history_visible(
    conn: &Connection,
    site: &Site,
    kind: &str,
    id: &str,
    sequence: i64,
) -> Result<bool> {
    if !matches!(kind, "document" | "record" | "ordinance_item") {
        return Ok(true);
    }
    let Some(object) = store::object(conn, kind, id)? else {
        return Ok(false);
    };
    let visible = match kind {
        "document" => site.visible_doc(&object.decode("document")?),
        "record" => site
            .widget(&object.decode::<Record>("record")?.widget)
            .is_some_and(|widget| {
                matches!(
                    widget.body,
                    WidgetBody::Records { .. } | WidgetBody::Calendar { .. }
                )
            }),
        _ => site
            .widget(&object.decode::<OrdinanceItem>("ordinance_item")?.widget)
            .is_some_and(|widget| matches!(widget.body, WidgetBody::Ordinances)),
    };
    let withdrawn: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM public_history WHERE kind=?1 AND id=?2 AND sequence>=?3 AND action='Removed')",
        params![kind, id, sequence],
        |row| row.get(0),
    )?;
    Ok(visible && !withdrawn)
}

fn versions(
    conn: &Connection,
    kind: &str,
    id: &str,
    sequence: i64,
) -> Result<Option<(Option<Version>, Version)>> {
    let stored_kind = if kind == "emergency" {
        "settings"
    } else {
        kind
    };
    let mut statement = conn.prepare_cached(
        "SELECT h.sequence,json_extract(delta.value,'$.value'),json_extract(events.event,'$.audit.checkpoint.canonical')
         FROM public_history h JOIN events ON events.seq=h.sequence
         CROSS JOIN json_each(events.event,'$.changes') delta
         WHERE h.kind=?1 AND h.id=?2 AND h.sequence<=?3
           AND (json_extract(delta.value,'$.kind')=?4 OR (?1='emergency' AND json_extract(delta.value,'$.kind')='emergency'))
           AND json_extract(delta.value,'$.id')=?2
         ORDER BY h.sequence DESC LIMIT 2",
    )?;
    let mut rows = statement.query(params![kind, id, sequence, stored_kind])?;
    let read = |row: &rusqlite::Row<'_>| -> Result<Version> {
        Ok(Version {
            sequence: row.get(0)?,
            value: row
                .get::<_, Option<String>>(1)?
                .map(|text| serde_json::from_str(&text))
                .transpose()?,
            checkpoint: row.get(2)?,
        })
    };
    let Some(after) = rows.next()?.map(read).transpose()? else {
        return Ok(None);
    };
    let before = rows.next()?.map(read).transpose()?;
    Ok(Some((before, after)))
}

fn content(
    conn: &Connection,
    site: &Site,
    kind: &str,
    id: &str,
    version: &Version,
    lang: &str,
) -> Result<(String, Option<String>)> {
    let Some(value) = &version.value else {
        return Ok(Default::default());
    };
    let default = &site.settings.default_language;
    let localized = |text: &Text| model::localized(text, lang, default).0.to_owned();
    let mut lines = Vec::new();
    let mut file = None;
    match kind {
        "virtual_host" => {
            let host: crate::virtual_hosts::VirtualHost = model::decode(value.clone(), kind)?;
            lines.extend([host.hostname, host.home]);
        }
        "settings" => {
            let settings: Settings = model::decode(value.clone(), kind)?;
            lines.extend([
                localized(&settings.name),
                format!(
                    "{} · {}",
                    tr(lang, "Languages"),
                    settings.languages.join(", ")
                ),
            ]);
            if let Some(zone) = &settings.calendar_time_zone {
                lines.push(format!("{} · {zone}", tr(lang, "Calendar time zone")));
            }
            for pair in &settings.design_language.palette {
                lines.push(format!(
                    "{} · {} · {}",
                    pair.name, pair.foreground, pair.background
                ));
            }
        }
        "emergency" => {
            let message = if value.get("message").is_some() {
                Some(model::decode::<crate::emergency::Publication>(value.clone(), kind)?.message)
            } else {
                model::decode::<Settings>(value.clone(), "settings")?.emergency
            };
            if let Some(message) = message.filter(|message| message.active) {
                lines.extend([
                    localized(&message.title),
                    localized(&message.summary),
                    model::html_text(&localized(&message.html)),
                ]);
            }
        }
        "page" => {
            let page: Page = model::decode(value.clone(), kind)?;
            lines.extend([localized(&page.title), format!("/pages/{}", page.slug)]);
            if let Some(background) = &page.background {
                lines.push(format!("{} · {background}", tr(lang, "Page background")));
            }
            for widget in page.rows.iter().flatten() {
                let title = localized(&widget.title);
                if !title.is_empty() {
                    lines.push(title);
                }
                let mut links = Vec::new();
                match &widget.body {
                    WidgetBody::Content { html, .. } => {
                        lines.push(model::html_text(&localized(html)))
                    }
                    WidgetBody::Blog { posts } => {
                        for post in posts {
                            lines.extend([
                                localized(&post.title),
                                post.date.to_string(),
                                model::html_text(&localized(&post.html)),
                            ]);
                        }
                    }
                    WidgetBody::Contact { text, links: items } => {
                        lines.push(localized(text));
                        links.extend(items);
                    }
                    WidgetBody::ServiceGuide { guide } => {
                        lines.extend(guide.texts().map(localized));
                        links.extend(&guide.actions);
                    }
                    WidgetBody::Menu { links: items, .. } => {
                        for item in items {
                            match item {
                                model::MenuItem::Link(item) => links.push(item),
                                model::MenuItem::Html { html, .. } => {
                                    lines.push(model::html_text(&localized(html)))
                                }
                                model::MenuItem::Spacer { .. } => {
                                    lines.push(tr(lang, "Menu spacer").to_owned())
                                }
                            }
                        }
                    }
                    WidgetBody::Banner {
                        text, height_px, ..
                    } => {
                        lines.push(localized(text));
                        if let Some(height) = height_px {
                            lines.push(format!("{} · {height} px", tr(lang, "Banner height")));
                        }
                    }
                    WidgetBody::Notice { text, starts, ends } => {
                        lines.extend([localized(text), starts.clone(), ends.clone()])
                    }
                    WidgetBody::Records { fields }
                    | WidgetBody::Calendar { fields }
                    | WidgetBody::Form { fields } => {
                        if matches!(widget.body, WidgetBody::Calendar { .. }) {
                            lines.push(
                                tr(
                                    lang,
                                    if widget.calendar_month_view {
                                        "Month"
                                    } else {
                                        "List"
                                    },
                                )
                                .into(),
                            );
                        }
                        lines.extend(fields.iter().map(|field| localized(&field.label)));
                    }
                    WidgetBody::Weather { zip } => lines.push(zip.clone()),
                    _ => {}
                }
                add_links(links, &localized, &mut lines);
                for image in widget.body.images() {
                    lines.push(localized(&image.accessibility.description));
                }
            }
        }
        "ordinance_item" => {
            let item: OrdinanceItem = model::decode(value.clone(), kind)?;
            lines.extend([
                localized(&item.title),
                model::html_text(&localized(&item.html)),
            ]);
        }
        "record" => {
            let record: Record = model::decode(value.clone(), kind)?;
            lines.extend([localized(&record.title), record.occurrence().into_owned()]);
            let fields = site
                .widget(&record.widget)
                .and_then(|widget| match &widget.body {
                    WidgetBody::Records { fields } | WidgetBody::Calendar { fields } => {
                        Some(fields)
                    }
                    _ => None,
                });
            for (name, value) in &record.fields {
                let label = fields
                    .and_then(|fields| fields.iter().find(|field| &field.name == name))
                    .map_or_else(|| name.clone(), |field| localized(&field.label));
                if let Some((text, _)) = model::localized_field(value, lang, default) {
                    lines.push(format!("{label} · {text}"));
                } else if let Some(value) = value.as_bool() {
                    lines.push(format!(
                        "{label} · {}",
                        tr(lang, if value { "Yes" } else { "No" })
                    ));
                } else if value.is_number() {
                    lines.push(format!("{label} · {value}"));
                }
            }
        }
        "document" => {
            let document: Document = model::decode(value.clone(), kind)?;
            lines.extend([
                localized(&document.title),
                document.date.clone(),
                document.filename.clone(),
                localized(&document.accessibility.description),
                localized(&document.accessibility.transcription),
            ]);
            if file_available(conn, id, &document, version)? {
                file = Some(format!(
                    "/trust/{}/document/{id}/original",
                    version.sequence
                ));
            }
        }
        _ => {}
    }
    lines.retain(|text| !text.trim().is_empty());
    Ok((
        lines
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join("\n\n"),
        file,
    ))
}

fn add_links(mut links: Vec<&Link>, localized: &impl Fn(&Text) -> String, lines: &mut Vec<String>) {
    links.reverse();
    while let Some(link) = links.pop() {
        lines.push(format!("{} → {}", localized(&link.label), link.target));
        links.extend(link.children.iter().rev());
    }
}

fn file_available(
    conn: &Connection,
    id: &str,
    document: &Document,
    version: &Version,
) -> Result<bool> {
    if !model::asset_digest(&document.asset) || store::asset_mime(conn, &document.asset)?.is_none()
    {
        return Ok(false);
    }
    if let Some(current) = store::object(conn, "document", id)?
        && current.decode::<Document>("document")?.asset == document.asset
    {
        return Ok(true);
    }
    let Some(checkpoint) = &version.checkpoint else {
        return Ok(true);
    };
    let sequence =
        muni_audit_protocol::Checkpoint::parse(&URL_SAFE_NO_PAD.decode(checkpoint)?)?.sequence;
    let available: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM audit_payloads p JOIN audit_payload_asset_refs r USING(sequence)
                       WHERE p.sequence=?1 AND p.withdrawn=0 AND r.digest=?2)",
        params![sequence.to_be_bytes(), document.asset],
        |row| row.get(0),
    )?;
    Ok(available)
}

fn compare_text(before: &str, after: &str, lang: &str) -> (String, String) {
    let mut left = String::new();
    let mut right = String::new();
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Patience)
        .diff_words(before, after);
    let mut changes = diff.iter_all_changes().peekable();
    while let Some(change) = changes.next() {
        let tag = change.tag();
        let mut text = esc(change.value());
        while changes.peek().is_some_and(|next| next.tag() == tag) {
            text.push_str(&esc(changes.next().expect("peeked text change").value()));
        }
        match tag {
            ChangeTag::Equal => {
                left.push_str(&text);
                right.push_str(&text);
            }
            ChangeTag::Delete => {
                let _ = write!(
                    left,
                    "<del><span class=\"visually-hidden\">{} </span>{text}</del>",
                    tr(lang, "Removed text")
                );
            }
            ChangeTag::Insert => {
                let _ = write!(
                    right,
                    "<ins><span class=\"visually-hidden\">{} </span>{text}</ins>",
                    tr(lang, "Added text")
                );
            }
        }
    }
    (left, right)
}
