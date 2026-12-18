mod comparison;
mod integrity;
use std::{collections::HashMap, fmt::Write as _};

use anyhow::Result;
use axum::{
    extract::{Path, Query, RawQuery, State},
    http::header,
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use comparison::Lines;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    App, Error, Web,
    model::{self, Document, Link, OrdinanceItem, Page, Record, Settings, Text, WidgetBody},
    public::{Site, esc, local_url, template, tr},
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

#[derive(Deserialize)]
pub struct HistoryQuery {
    lang: Option<String>,
    before: Option<i64>,
    full: Option<bool>,
    verify: Option<bool>,
}

pub(crate) fn time(utc: &str, zone: Option<&str>, lang: &str) -> String {
    let Ok(stamp) = utc.parse::<jiff::Timestamp>() else {
        return esc(utc);
    };
    let tz = zone
        .and_then(|z| jiff::tz::TimeZone::get(z).ok())
        .unwrap_or(jiff::tz::TimeZone::UTC);
    let t = stamp.to_zoned(tz);
    let months = match lang.split('-').next() {
        Some("es") => {
            "enero febrero marzo abril mayo junio julio agosto septiembre octubre noviembre diciembre"
        }
        Some("fr") => {
            "janvier février mars avril mai juin juillet août septembre octobre novembre décembre"
        }
        _ => {
            "January February March April May June July August September October November December"
        }
    };
    let m = months
        .split_whitespace()
        .nth(t.month() as usize - 1)
        .unwrap();
    let d = t.day();
    let y = t.year();
    let display = match lang.split('-').next() {
        Some("es") => format!("{d} de {m} de {y}, {}", t.strftime("%H:%M %Z")),
        Some("fr") => format!("{d} {m} {y} à {}", t.strftime("%H h %M %Z")),
        _ => format!("{m} {d}, {y}, {}", t.strftime("%-I:%M %p %Z")),
    };
    format!(r#"<time datetime="{}">{}</time>"#, esc(utc), esc(&display))
}

fn resource(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "settings" => "site settings",
        "virtual_host" => "virtual host",
        "emergency" => "the emergency message",
        "page" => "page",
        "document" => "document",
        "record" => "record",
        "ordinance_item" => "ordinance item",
        _ => return None,
    })
}

fn title(value: &Value, kind: &str, site: &Site, lang: &str) -> String {
    if kind == "virtual_host" {
        return value["hostname"].as_str().unwrap_or_default().into();
    }
    let map = match kind {
        "settings" => &value["name"],
        "emergency" => {
            let msg = value.get("message").unwrap_or(&value["emergency"]);
            if msg["active"] != true {
                return String::new();
            }
            &msg["title"]
        }
        _ => &value["title"],
    };
    let text = |v: &Value| {
        v.as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    map.get(lang)
        .and_then(text)
        .or_else(|| map.get(&site.settings.default_language).and_then(text))
        .or_else(|| map.as_object()?.values().find_map(text))
        .unwrap_or_default()
}

// Read an event once even when a single approval published thousands of
// records. Retain only titles and public metadata, never the draft or logins.
#[derive(Default)]
struct Publication {
    titles: HashMap<(String, String), String>,
    same_actor: bool,
    checkpoint: Option<String>,
}

impl Publication {
    fn read(db: &Connection, seq: i64, site: &Site, lang: &str) -> Result<Self> {
        let mut stmt = db.prepare_cached("SELECT event FROM events WHERE seq=?1")?;
        let event: Value =
            serde_json::from_str(&stmt.query_row([seq], |r| r.get::<_, String>(0))?)?;
        let mut info = Self::default();
        for change in event["changes"].as_array().into_iter().flatten() {
            let (Some(k), Some(id)) = (change["kind"].as_str(), change["id"].as_str()) else {
                continue;
            };
            let v = &change["value"];
            if k == "draft" && v["status"] == "approved" {
                info.same_actor = v["author"].is_string() && v["author"] == v["approved_by"];
            }
            if resource(k).is_some() && !v.is_null() {
                info.titles
                    .insert((k.into(), id.into()), title(v, k, site, lang));
                if k == "settings" && v.get("emergency").is_some() {
                    info.titles.insert(
                        ("emergency".into(), id.into()),
                        title(v, "emergency", site, lang),
                    );
                }
            }
        }
        info.checkpoint = event["audit"]["checkpoint"]["canonical"]
            .as_str()
            .map(str::to_owned);
        Ok(info)
    }

    fn attribution(&self, author: &str, approver: &str, lang: &str) -> String {
        let mut out = format!(
            "<p>{} {}",
            tr(lang, "Prepared by"),
            if author.is_empty() {
                tr(lang, "Municipal staff").into()
            } else {
                esc(author)
            }
        );
        if !approver.is_empty() {
            let _ = write!(out, " · {} {}", tr(lang, "Approved by"), esc(approver));
            if self.same_actor && !author.is_empty() {
                let _ = write!(out, " ({})", tr(lang, "same account"));
            }
        }
        out.push_str("</p>");
        out
    }
}

fn heading(old: &str, new: &str, kind: &str, lang: &str) -> String {
    if !old.is_empty() && !new.is_empty() && old != new {
        format!("{old} → {new}")
    } else if !new.is_empty() {
        new.into()
    } else if !old.is_empty() {
        old.into()
    } else {
        tr(lang, resource(kind).unwrap_or("Published change")).into()
    }
}

fn operation(kind: &str, action: &str, updated: bool, lang: &str) -> String {
    let action = tr(
        lang,
        if updated && action == "Published" {
            if kind == "ordinance_item" {
                "Amended"
            } else {
                "Updated"
            }
        } else {
            action
        },
    );
    let noun = tr(lang, resource(kind).unwrap_or("Published change"));
    if matches!(lang.split('-').next(), Some("es" | "fr")) {
        format!("{noun} · {action}")
    } else {
        format!("{action} {noun}")
    }
}

fn current(site: &Site, kind: &str, id: &str, lang: &str, name: &str) -> String {
    let url = match kind {
        "page" => match site.pages.get(id) {
            Some(p) => crate::layout::path(site, p, lang),
            None => return String::new(),
        },
        "document" => local_url(&format!("/documents/{id}"), lang),
        "record" => local_url(&format!("/records/{id}"), lang),
        "ordinance_item" => local_url(&format!("/ordinances/{id}"), lang),
        "emergency" if site.settings.active_emergency().is_some() => local_url("/emergency", lang),
        _ => return String::new(),
    };
    format!(
        r#"<a href="{}">{}<span class="visually-hidden"> — {name}</span></a>"#,
        esc(&url),
        tr(
            lang,
            if kind == "page" {
                "View current page"
            } else {
                "View current version"
            }
        )
    )
}

fn details(seq: i64, prior: Option<i64>, kind: &str, id: &str, date: &str, lang: &str) -> String {
    let revision = prior.map_or_else(|| seq.to_string(), |p| format!("{p} → {seq}"));
    format!(
        r#"<details class="technical"><summary>{}</summary><dl><dt>{}</dt><dd><code>{seq}</code></dd><dt>{}</dt><dd><code>{revision}</code></dd><dt>{}</dt><dd><code>{kind}</code></dd><dt>{}</dt><dd><code>{id}</code></dd><dt>UTC</dt><dd><code>{}</code></dd></dl></details>"#,
        tr(lang, "Technical details"),
        tr(lang, "Publication"),
        tr(lang, "Revision"),
        tr(lang, "Object type"),
        tr(lang, "Object identifier"),
        esc(date)
    )
}

pub async fn trust(app: App, Query(q): Query<HistoryQuery>) -> Web<Response> {
    Ok(crate::block(move || listing(app, q)).await?)
}

fn listing(app: App, q: HistoryQuery) -> Result<Response> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction()?;
    let site = Site::for_store(&tx, &app.store)?;
    let lang = site.lang(q.lang.as_deref());
    let title = tr(lang, "Public change history");
    let mut body = format!(
        r#"<h1>{title}</h1><p class="history-actions"><a href="/exports/site.json">{}</a><a href="/exports/site.xml">{}</a></p>"#,
        tr(lang, "Download current site (JSON)"),
        tr(lang, "Download current site (XML)")
    );
    body.push_str(&integrity::summary(
        &tx,
        &site,
        lang,
        q.verify.unwrap_or(false),
    ));
    let mut stmt=tx.prepare("SELECT sequence,kind,id,action,published_at,author,approver,
           (SELECT max(p.sequence) FROM public_history p WHERE p.kind=h.kind AND p.id=h.id AND p.sequence<h.sequence)
           FROM public_history h WHERE sequence IN (SELECT DISTINCT sequence FROM public_history
            WHERE (?1 IS NULL OR sequence < ?1) ORDER BY sequence DESC LIMIT 26) ORDER BY sequence DESC,kind,id")?;
    let mut rows = stmt.query([q.before])?;
    let mut cache = HashMap::new();
    let mut last = None;
    let mut count = 0;
    let mut older = false;
    body.push_str(r#"<ol class="items publications">"#);
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let kind: String = row.get(1)?;
        let id: String = row.get(2)?;
        let action: String = row.get(3)?;
        let date: String = row.get(4)?;
        let prior: Option<i64> = row.get(7)?;
        if resource(&kind).is_none() || !(model::identifier(&id) || id == "site") {
            continue;
        }
        if last != Some(seq) {
            if count == 25 {
                older = true;
                break;
            }
            if last.is_some() {
                body.push_str("</ul></li>")
            }
            last = Some(seq);
            count += 1;
            let info = match cache.entry(seq) {
                std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(Publication::read(&tx, seq, &site, lang)?)
                }
            };
            let _ = write!(
                body,
                r#"<li id="publication-{seq}"><h2>{}</h2>{}{}<ul>"#,
                time(&date, site.settings.calendar_time_zone.as_deref(), lang),
                info.attribution(&row.get::<_, String>(5)?, &row.get::<_, String>(6)?, lang),
                integrity::reference(&tx, seq, info.checkpoint.as_deref(), lang)?
            );
        }
        let visible = history_visible(&tx, &site, &kind, &id, seq)?;
        let key = (kind.clone(), id.clone());
        if let Some(n) = prior
            && visible
            && let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(n)
        {
            slot.insert(Publication::read(&tx, n, &site, lang)?);
        }
        let previous = prior
            .and_then(|n| cache.get(&n))
            .and_then(|p| p.titles.get(&key));
        let label = if visible {
            heading(
                previous.map_or("", String::as_str),
                cache[&seq].titles.get(&key).map_or("", String::as_str),
                &kind,
                lang,
            )
        } else {
            tr(lang, "Withdrawn resource").into()
        };
        let label = esc(&label);
        let href = esc(&local_url(&format!("/trust/{seq}/{kind}/{id}"), lang));
        let _ = write!(
            body,
            r#"<li><h3>{label}</h3><p>{}</p>"#,
            operation(&kind, &action, previous.is_some(), lang)
        );
        if visible {
            let _ = write!(
                body,
                r#"<div class="history-actions"><a href="{href}">{}<span class="visually-hidden"> — {label}</span></a>{}</div>"#,
                tr(lang, "View changes"),
                current(&site, &kind, &id, lang, &label)
            );
        }
        body.push_str(&details(seq, prior, &kind, &id, &date, lang));
        body.push_str("</li>");
    }
    if last.is_some() {
        body.push_str("</ul></li>")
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
        let _ = write!(
            body,
            r#"<p><a href="{}">{}</a></p>"#,
            esc(&local_url(&format!("/trust?before={last}"), lang)),
            tr(lang, "Older changes")
        );
    }
    let mut route = q
        .before
        .map_or_else(|| "/trust".into(), |n| format!("/trust?before={n}"));
    if q.verify == Some(true) {
        route.push_str(if q.before.is_some() {
            "&verify=true"
        } else {
            "?verify=true"
        });
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        template(&site, lang, title, &route, body),
    )
        .into_response())
}

pub async fn compare(
    State(app): State<App>,
    Path((seq, kind, id)): Path<(i64, String, String)>,
    Query(q): Query<HistoryQuery>,
) -> Web<Response> {
    crate::block(move || comparison_page(app, seq, kind, id, q))
        .await?
        .ok_or_else(|| Error::missing("Change not found"))
}

fn comparison_page(
    app: App,
    seq: i64,
    kind: String,
    id: String,
    q: HistoryQuery,
) -> Result<Option<Response>> {
    if resource(&kind).is_none() || !(model::identifier(&id) || id == "site") {
        return Ok(None);
    }
    let mut conn = app.store.read()?;
    let tx = conn.transaction()?;
    let site = Site::for_store(&tx, &app.store)?;
    let lang = site.lang(q.lang.as_deref());
    let Some((date, author, approver, action)) = tx
        .query_row(
            "SELECT published_at, author, approver, action FROM public_history
         WHERE sequence=?1 AND kind=?2 AND id=?3",
            params![seq, kind, id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let info = Publication::read(&tx, seq, &site, lang)?;
    let mut route = format!("/trust/{seq}/{kind}/{id}");
    let mut body = format!(
        r#"<p><a href="{}">{}</a></p>"#,
        esc(&local_url(
            &format!("/trust?before={}#publication-{seq}", seq.saturating_add(1)),
            lang
        )),
        tr(lang, "Public change history")
    );
    let mut name = tr(lang, "Withdrawn resource").to_owned();
    if history_visible(&tx, &site, &kind, &id, seq)? {
        let Some((before, after)) = versions(&tx, &kind, &id, seq)? else {
            return Ok(None);
        };
        if after.sequence != seq {
            return Ok(None);
        }
        let old = before.as_ref().and_then(|v| v.value.as_ref());
        let new = after.value.as_ref();
        let label =
            |v: Option<&Value>| v.map_or_else(String::new, |v| title(v, &kind, &site, lang));
        name = heading(&label(old), &label(new), &kind, lang);
        let escaped = esc(&name);
        let _ = write!(
            body,
            r#"<h1>{escaped}</h1><p>{} · {}</p>{}<div class="history-actions">{}"#,
            operation(&kind, &action, old.is_some(), lang),
            time(&date, site.settings.calendar_time_zone.as_deref(), lang),
            info.attribution(&author, &approver, lang),
            current(&site, &kind, &id, lang, &escaped)
        );
        let render = |v: &Version| content(&tx, &site, &kind, &id, v, lang);
        let (left, old_file) = before.as_ref().map(render).transpose()?.unwrap_or_default();
        let (right, new_file) = render(&after)?;
        for (label, url) in [("Before", old_file), ("After", new_file)] {
            if let Some(url) = url {
                let _ = write!(
                    body,
                    r#"<a href="{url}">{} · {}</a>"#,
                    tr(lang, label),
                    tr(lang, "Download this version")
                );
            }
        }
        if kind == "document"
            && let Some(doc) = store::object(&tx, &kind, &id)?
            && crate::audit::proof(&tx, &id, doc.revision)?.is_some()
        {
            let _ = write!(
                body,
                r#"<a href="/documents/{id}/verification">{}</a>"#,
                tr(lang, "Verify current document")
            );
        }
        body.push_str("</div>");
        body.push_str(&integrity::reference(
            &tx,
            seq,
            info.checkpoint.as_deref(),
            lang,
        )?);
        body.push_str(&details(
            seq,
            before.as_ref().map(|v| v.sequence),
            &kind,
            &id,
            &date,
            lang,
        ));
        let full = q.full.unwrap_or(false);
        comparison::render(&mut body, &left, &right, lang, &route, full, old != new);
        comparison::technical(&mut body, &kind, old, new, lang)?;
        if full {
            route.push_str("?full=true");
        }
    } else {
        let _ = write!(
            body,
            "<h1>{name}</h1><p>{}</p>",
            tr(
                lang,
                "The contents of this record are no longer publicly available."
            )
        );
    }
    Ok(Some(
        (
            [(header::CACHE_CONTROL, "no-store")],
            template(&site, lang, &name, &route, body),
        )
            .into_response(),
    ))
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
            .record_viewer(&object.decode::<Record>("record")?.widget)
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
) -> Result<(Lines, Option<String>)> {
    let Some(value) = &version.value else {
        return Ok(Default::default());
    };
    let default = &site.settings.default_language;
    let localized = |text: &Text| model::localized(text, lang, default).0.to_owned();
    let mut lines = Lines::default();
    let mut file = None;
    match kind {
        "virtual_host" => {
            let host: crate::virtual_hosts::VirtualHost = model::decode(value.clone(), kind)?;
            lines.push(host.hostname);
            lines.reference("Homepage", &host.home);
            if let Some(icon) = host.favicon {
                lines.reference("Favicon", &icon.asset);
            }
        }
        "settings" => {
            let settings: Settings = model::decode(value.clone(), kind)?;
            if let Some(icon) = &settings.favicon {
                lines.reference("Favicon", &icon.asset);
            }
            lines.extend([
                localized(&settings.name),
                format!(
                    "{} · {}",
                    tr(lang, "Languages"),
                    settings.languages.join(", ")
                ),
            ]);
            lines.extend(settings.calendars.values().map(&localized));
            lines.extend(
                settings
                    .calendar_fields
                    .iter()
                    .map(|field| localized(&field.label)),
            );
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
                lines.extend([localized(&message.title), localized(&message.summary)]);
                lines.rich(&localized(&message.html));
            }
        }
        "page" => {
            let page: Page = model::decode(value.clone(), kind)?;
            lines.field("Title", localized(&page.title));
            lines.field("Page address", format!("/pages/{}", page.slug));
            if let Some(meta) = &page.presentation {
                lines.field("Description", localized(&meta.description));
                if let Some(path) = meta.paths.get(lang) {
                    lines.field("Page address", path.clone())
                }
            }
            if let Some(background) = &page.background {
                lines.push(format!("{} · {background}", tr(lang, "Page background")));
            }
            for widget in page.rows.iter().flatten() {
                let title = localized(&widget.title);
                if !matches!(widget.body, WidgetBody::Layout { .. }) {
                    lines.component(widget.placement_id(), title);
                }
                let mut links = Vec::new();
                match &widget.body {
                    WidgetBody::Layout { block } => lines.layout(block, &localized),
                    WidgetBody::Content { html, .. } => lines.rich(&localized(html)),
                    WidgetBody::Blog { posts } => {
                        for post in posts {
                            lines.extend([localized(&post.title), post.date.to_string()]);
                            lines.rich(&localized(&post.html));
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
                                model::MenuItem::Html { html, .. } => lines.rich(&localized(html)),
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
                            lines.extend(
                                widget
                                    .calendar_sources
                                    .iter()
                                    .filter_map(|id| site.settings.calendars.get(id))
                                    .map(&localized),
                            );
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
                    WidgetBody::Traffic { text, .. } => lines.push(localized(text)),
                    WidgetBody::Embed { url } => lines.destination(url),
                    _ => {}
                }
                add_links(links, &localized, &mut lines);
                for image in widget.body.images() {
                    lines.reference("Image", &image.asset);
                    lines.field(
                        "Alternative text",
                        localized(&image.accessibility.description),
                    );
                    lines.field(
                        "Transcription",
                        localized(&image.accessibility.transcription),
                    );
                }
            }
        }
        "ordinance_item" => {
            let item: OrdinanceItem = model::decode(value.clone(), kind)?;
            lines.field("Title", localized(&item.title));
            lines.field("Position", item.position.to_string());
            lines.rich(&localized(&item.html));
        }
        "record" => {
            let record: Record = model::decode(value.clone(), kind)?;
            lines.field("Title", localized(&record.title));
            lines.field("Date", record.occurrence().into_owned());
            if record.cancelled {
                lines.push(tr(lang, "Cancelled").into())
            }
            let fields = site
                .record_viewer(&record.widget)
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
                    lines.field("Record field", format!("{label} · {text}"));
                } else if let Some(value) = value.as_bool() {
                    lines.field(
                        "Record field",
                        format!("{label} · {}", tr(lang, if value { "Yes" } else { "No" })),
                    );
                } else if value.is_number() {
                    lines.field("Record field", format!("{label} · {value}"));
                }
            }
        }
        "document" => {
            let document: Document = model::decode(value.clone(), kind)?;
            lines.field("Title", localized(&document.title));
            lines.field("Date", document.date.clone());
            lines.field("File", document.filename.clone());
            lines.reference("Document file", &document.asset);
            lines.field(
                "Description",
                localized(&document.accessibility.description),
            );
            lines.field(
                "Transcription",
                localized(&document.accessibility.transcription),
            );
            if file_available(conn, id, &document, version)? {
                file = Some(format!(
                    "/trust/{}/document/{id}/original",
                    version.sequence
                ));
            }
        }
        _ => {}
    }
    lines.resolve_pages(site, lang);
    Ok((lines, file))
}

fn add_links(mut links: Vec<&Link>, localized: &impl Fn(&Text) -> String, lines: &mut Lines) {
    links.reverse();
    while let Some(link) = links.pop() {
        lines.field("Link text", localized(&link.label));
        lines.destination(&link.target);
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

#[test]
fn historical_time_uses_event_offset_and_localized_calendar() {
    let zone = Some("America/New_York");
    assert!(time("2026-03-08T06:59:00Z", zone, "en").contains("March 8, 2026, 1:59 AM EST"));
    assert!(time("2026-03-08T07:00:00Z", zone, "en").contains("3:00 AM EDT"));
    assert!(time("2026-11-01T05:30:00Z", zone, "es").contains("1 de noviembre de 2026, 01:30 EDT"));
    assert!(time("2026-11-01T06:30:00Z", zone, "fr-CA").contains("1 novembre 2026 à 01 h 30 EST"));
    assert!(time("2026-11-01T06:30:00Z", None, "en").contains("6:30 AM UTC"));
}
