pub(crate) mod month;

use std::io::{self, Write};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{Path, Query},
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, Utc};
use jiff::{civil, tz::TimeZone};
use rusqlite::Connection;

use crate::{
    App, Error, Web, exports,
    model::{self, Record, Widget, WidgetBody},
    public::{Search, Site, esc, local_url, tr},
};

pub(crate) const FORMAT: &str = "calendar.ics";
pub(crate) const COPY_SCRIPT: &str = "/assets/calendar-copy.js";

pub(crate) async fn copy_script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../assets/calendar-copy.js"),
    )
}

pub(crate) fn router() -> Router<App> {
    Router::new()
        .route("/calendar.ics", get(all))
        .route("/calendar/{file}", get(named))
}

async fn all(app: App, Query(query): Query<Search>) -> Web<Response> {
    respond(app, Selection::All, query).await
}

async fn named(app: App, Path(file): Path<String>, Query(query): Query<Search>) -> Web<Response> {
    let slug = file
        .strip_suffix(".ics")
        .filter(|slug| model::slug(slug))
        .ok_or_else(|| Error::missing("Calendar not found"))?
        .to_owned();
    respond(app, Selection::Slug(slug), query).await
}

enum Selection {
    All,
    Id(String),
    Slug(String),
}

pub(crate) fn subscription_link(site: &Site, id: Option<&str>, lang: &str) -> String {
    site.enable_calendar_copy();
    let path = id.map_or_else(
        || format!("/{FORMAT}"),
        |id| format!("/exports/{id}/{FORMAT}"),
    );
    format!(
        r#"<span class="row" data-calendar-subscription><a href="{}">{}</a><button type="button" class="screen-only" hidden>{}</button><span class="screen-only calendar-copy-status" role="status" data-copied="{}" data-copy-failed="{}"></span></span>"#,
        esc(&local_url(&path, lang)),
        tr(lang, "Calendar subscription (.ics)"),
        tr(lang, "Copy URL"),
        esc(tr(lang, "Calendar URL copied.")),
        esc(tr(
            lang,
            "Could not copy. Copy the subscription link manually."
        )),
    )
}

pub(crate) fn subscription(site: &Site, id: &str, lang: &str) -> String {
    format!(
        r#"<div class="stack screen-only">{}<details><summary>{}</summary><p>{}</p></details></div>"#,
        subscription_link(site, Some(id), lang),
        tr(lang, "How to subscribe"),
        tr(
            lang,
            "Copy the calendar subscription link and add it by URL in your calendar app. In Google Calendar on a computer, choose Other calendars, then From URL. Your calendar app decides when to check for updates."
        )
    )
}

pub(crate) async fn download(app: App, id: String, query: Search) -> Web<Response> {
    respond(app, Selection::Id(id), query).await
}

async fn respond(app: App, selection: Selection, query: Search) -> Web<Response> {
    let conn = app.store.read()?;
    // Resolve the public widget and all of its events from the same read snapshot.
    conn.execute_batch("BEGIN").map_err(anyhow::Error::from)?;
    let site = Site::for_store(&conn, &app.store)?;
    let calendars: Vec<_> = site
        .widgets()
        .filter(|widget| matches!(widget.body, WidgetBody::Calendar { .. }))
        .collect();
    let (all, selected) = match selection {
        Selection::All => (true, None),
        Selection::Id(id) => (
            false,
            calendars.iter().copied().find(|widget| widget.id == id),
        ),
        Selection::Slug(slug) => (
            false,
            calendars
                .iter()
                .copied()
                .find(|widget| widget.calendar_slug.as_deref() == Some(&slug))
                .or_else(|| {
                    let page = site.pages.values().find(|page| page.slug == slug)?;
                    let mut found = page
                        .rows
                        .iter()
                        .flatten()
                        .filter(|widget| matches!(widget.body, WidgetBody::Calendar { .. }));
                    let widget = found.next()?;
                    found.all(|other| other.id == widget.id).then_some(widget)
                }),
        ),
    };
    if !all && selected.is_none() {
        return Err(Error::missing("Calendar not found"));
    }
    let ids: std::collections::BTreeSet<_> = calendars
        .into_iter()
        .filter(|widget| selected.is_none_or(|view| view.id == widget.id))
        .flat_map(Widget::record_sources)
        .cloned()
        .collect();
    let lang = site.lang(query.lang.as_deref()).to_owned();
    let title = selected
        .map(|widget| model::localized(&widget.title, &lang, &site.settings.default_language).0)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| tr(&lang, if all { "Public meetings" } else { "Calendar" }))
        .to_owned();
    let origin = url::Url::parse(&app.public_origin).context("Invalid public calendar origin")?;
    let zone = site
        .settings
        .calendar_time_zone
        .as_deref()
        .map(TimeZone::get)
        .transpose()
        .context("Calendar time zone is unavailable")?;
    let body = exports::stream_bytes(move |output| {
        line(output, "BEGIN:VCALENDAR")?;
        line(output, "VERSION:2.0")?;
        line(output, "PRODID:-//Sovereignty//Municipal Calendar//EN")?;
        line(output, "CALSCALE:GREGORIAN")?;
        line(output, "REFRESH-INTERVAL;VALUE=DURATION:PT3H")?;
        text_line(output, "NAME", &title)?;
        text_line(output, "X-WR-CALNAME", &title)?;
        write_events(
            output,
            &conn,
            &serde_json::to_string(&ids)?,
            &site,
            &lang,
            &origin,
            zone.as_ref(),
        )?;
        line(output, "END:VCALENDAR")?;
        Ok(())
    })
    .await?;
    Ok((
        [(header::CONTENT_TYPE, "text/calendar; charset=utf-8")],
        body,
    )
        .into_response())
}

fn write_events(
    output: &mut dyn Write,
    conn: &Connection,
    sources: &str,
    site: &Site,
    lang: &str,
    origin: &url::Url,
    zone: Option<&TimeZone>,
) -> Result<()> {
    let default = &site.settings.default_language;

    let mut stmt = conn.prepare(
        "SELECT r.id, r.value, r.revision, json_extract(e.event,'$.time')
         FROM objects AS r JOIN events AS e ON e.seq=r.revision
         WHERE r.kind='record' AND json_extract(r.value,'$.widget') IN (SELECT value FROM json_each(?1))
         ORDER BY json_extract(r.value,'$.date'), json_extract(r.value,'$.occurred_time'), r.id",
    )?;
    let mut rows = stmt.query([sources])?;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let record: Record = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        if record.date.is_empty() {
            continue;
        }
        let stamp = row
            .get_ref(3)?
            .as_str()?
            .parse::<DateTime<Utc>>()?
            .format("%Y%m%dT%H%M%SZ");
        let revision = row.get::<_, i64>(2)?;
        let summary = model::localized(&record.title, lang, default).0;

        line(output, "BEGIN:VEVENT")?;
        line(output, &format!("UID:{id}"))?;
        line(output, &format!("DTSTAMP:{stamp}"))?;
        line(output, &format!("LAST-MODIFIED:{stamp}"))?;
        // RFC 5545 INTEGER is signed 32-bit. Revisions outside that range still
        // carry their current publication timestamp and the same event UID.
        if let Ok(sequence) = i32::try_from(revision) {
            line(output, &format!("SEQUENCE:{sequence}"))?;
        }
        line(output, &start(&record, zone)?)?;
        if record.cancelled {
            line(output, "STATUS:CANCELLED")?;
        }
        text_line(output, "SUMMARY", summary)?;
        let url = origin.join(&local_url(&format!("/records/{id}"), lang))?;
        line(output, &format!("URL:{url}"))?;

        let widget = site
            .record_viewer(&record.widget)
            .context("Missing calendar in read snapshot")?;
        let WidgetBody::Calendar { fields } = &widget.body else {
            anyhow::bail!("Expected a calendar");
        };
        if let Some(name) = site.settings.calendars.get(&record.widget) {
            text_line(
                output,
                "CATEGORIES",
                model::localized(name, lang, default).0,
            )?;
        }
        let mut location = None;
        let mut description = String::new();
        for field in fields {
            let Some(value) = record.fields.get(&field.name) else {
                continue;
            };
            let mut value = exports::cell(value, lang, default);
            if matches!(field.kind, model::FieldType::Link) {
                let Some(target) = site.target(&value) else {
                    continue;
                };
                value = origin.join(&local_url(&target, lang))?.to_string();
            }
            if value.trim().is_empty() {
                continue;
            }
            if matches!(field.name.as_str(), "location" | "place") && location.is_none() {
                location = Some(value);
            } else {
                if !description.is_empty() {
                    description.push('\n');
                }
                description.push_str(model::localized(&field.label, lang, default).0);
                description.push_str(": ");
                description.push_str(&value);
            }
        }
        if let Some(location) = location {
            text_line(output, "LOCATION", &location)?;
        }
        if !description.is_empty() {
            text_line(output, "DESCRIPTION", &description)?;
        }
        line(output, "END:VEVENT")?;
    }
    Ok(())
}

fn start(record: &Record, zone: Option<&TimeZone>) -> Result<String> {
    let Some(time) = &record.occurred_time else {
        let date: civil::Date = record.date.parse()?;
        return Ok(format!("DTSTART;VALUE=DATE:{}", date.strftime("%Y%m%d")));
    };
    let local: civil::DateTime = format!("{}T{time}", record.date).parse()?;
    Ok(match zone {
        Some(zone) => format!(
            "DTSTART:{}",
            local
                .to_zoned(zone.clone())?
                .timestamp()
                .strftime("%Y%m%dT%H%M%SZ")
        ),
        None => format!("DTSTART:{}", local.strftime("%Y%m%dT%H%M%S")),
    })
}

fn text_line(output: &mut dyn Write, name: &str, value: &str) -> io::Result<()> {
    let mut escaped = format!("{name}:");
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                chars.next_if_eq(&'\n');
                escaped.push_str("\\n");
            }
            '\n' => escaped.push_str("\\n"),
            '\\' | ',' | ';' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            ch if ch.is_control() && ch != '\t' => {}
            ch => escaped.push(ch),
        }
    }
    line(output, &escaped)
}

fn line(output: &mut dyn Write, mut value: &str) -> io::Result<()> {
    // RFC 5545 folds after at most 75 octets and uses one continuation space.
    let mut limit = 75;
    while value.len() > limit {
        let split = value.floor_char_boundary(limit);
        output.write_all(&value.as_bytes()[..split])?;
        output.write_all(b"\r\n ")?;
        value = &value[split..];
        limit = 74;
    }
    output.write_all(value.as_bytes())?;
    output.write_all(b"\r\n")
}
