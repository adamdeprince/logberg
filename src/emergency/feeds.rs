use std::{collections::BTreeSet, fmt::Write as _};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{Path, Query},
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::websub::element;
use crate::{
    App, Error, Web, block, exports,
    model::{self, Emergency, Settings},
    public::{Search, esc, local_url, tr},
    websub, workflow,
};

use super::Publication;

pub(crate) const FEED: &str = "/alerts.atom";
const CAP: &str = "application/cap+xml";
const ATOM: &str = "application/atom+xml";
const CAP_NS: &str = "urn:oasis:names:tc:emergency:cap:1.2";
const XML_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";
const HISTORY: &str = "
    SELECT h.sequence, h.action, h.published_at, json_extract(change.value,'$.kind'),
           json_extract(change.value,'$.value')
    FROM public_history AS h JOIN events AS e ON e.seq=h.sequence
    CROSS JOIN json_each(e.event,'$.changes') AS change
    WHERE h.kind='emergency' AND h.id='site'
      AND h.action IN ('Activated','Updated','Ended')
      AND json_extract(change.value,'$.op')='put'
      AND json_extract(change.value,'$.id')='site'
      AND (
        json_extract(change.value,'$.kind')='emergency'
        OR (
          json_extract(change.value,'$.kind')='settings'
          AND NOT EXISTS (
            SELECT 1 FROM json_each(e.event,'$.changes') AS direct
            WHERE json_extract(direct.value,'$.kind')='emergency'
              AND json_extract(direct.value,'$.id')='site'
          )
        )
      )
      AND (
        h.action='Ended' OR COALESCE(
          json_extract(change.value,'$.value.message.active'),
          json_extract(change.value,'$.value.emergency.active')
        )=1
      )";

pub(super) fn router() -> Router<App> {
    Router::new()
        .route(FEED, get(atom))
        .route("/emergency/alerts.atom", get(atom))
        .route("/alerts/{file}", get(cap_file))
        .route("/emergency/alerts/{sequence}/cap.xml", get(cap))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Alert,
    Update,
    Cancel,
}

impl Action {
    fn cap(self) -> &'static str {
        match self {
            Self::Alert => "Alert",
            Self::Update => "Update",
            Self::Cancel => "Cancel",
        }
    }
}

struct Change {
    sequence: i64,
    action: Action,
    sent: DateTime<Utc>,
    message: Option<Emergency>,
    identity: Option<String>,
    expired: bool,
}

impl Change {
    fn read(row: &rusqlite::Row<'_>) -> Result<Self> {
        let history_action = row.get_ref(1)?.as_str()?;
        let action = match history_action {
            "Activated" => Action::Alert,
            "Updated" => Action::Update,
            "Ended" => Action::Cancel,
            _ => anyhow::bail!("Unknown emergency publication action"),
        };
        let value = row.get_ref(4)?.as_str()?;
        let (message, identity, expired) = if row.get_ref(3)?.as_str()? == "emergency" {
            let publication: Publication = serde_json::from_str(value)?;
            (
                Some(publication.message),
                Some(publication.revision),
                publication.expired,
            )
        } else {
            let settings: Settings = serde_json::from_str(value)?;
            (settings.emergency, None, false)
        };
        Ok(Self {
            sequence: row.get(0)?,
            action,
            sent: row.get_ref(2)?.as_str()?.parse()?,
            message,
            identity: identity.filter(|value| model::identifier(value)),
            expired,
        })
    }

    fn title(&self, lang: &str, default: &str) -> String {
        let title = self.message.as_ref().map_or("", |message| {
            model::localized(&message.title, lang, default).0
        });
        let prefix = match self.action {
            Action::Alert => return title.to_owned(),
            Action::Update => tr(lang, "Emergency update"),
            Action::Cancel if self.expired => tr(lang, "Emergency alert expired"),
            Action::Cancel => tr(lang, "All clear"),
        };
        if title.is_empty() {
            prefix.into()
        } else {
            format!("{prefix} · {title}")
        }
    }

    fn summary(&self, lang: &str, default: &str) -> &str {
        if self.action == Action::Cancel {
            if self.expired {
                return tr(
                    lang,
                    "This emergency alert reached its scheduled expiration. Check with the municipality for current instructions.",
                );
            }
            return tr(lang, "The municipality has ended this emergency alert.");
        }
        self.message.as_ref().map_or("", |message| {
            model::localized(&message.summary, lang, default).0
        })
    }

    fn cap_time(&self) -> String {
        self.sent.format("%Y-%m-%dT%H:%M:%S-00:00").to_string()
    }
}

fn publisher(conn: &Connection, origin: &str) -> Result<String> {
    let first = conn
        .query_row(
            &format!("{HISTORY} ORDER BY h.sequence LIMIT 1"),
            [],
            |row| Ok((row.get::<_, String>(3)?, row.get::<_, String>(4)?)),
        )
        .optional()?;
    let Some((kind, value)) = first else {
        return Ok(origin.to_owned());
    };
    let identity = if kind == "emergency" {
        Some(serde_json::from_str::<Publication>(&value)?.revision)
    } else {
        serde_json::from_str::<Settings>(&value)?.home
    };
    match identity.filter(|value| model::identifier(value)) {
        Some(id) => Ok(format!("urn:uuid:{id}")),
        None => Ok(origin.to_owned()),
    }
}

fn cap_url(origin: &str, sequence: i64) -> String {
    format!("{origin}/alerts/{sequence}.xml")
}

fn detail_url(origin: &str, sequence: i64, lang: &str) -> String {
    format!(
        "{origin}{}",
        local_url(&format!("/trust/{sequence}/emergency/site"), lang)
    )
}

fn identifier(change: &Change) -> String {
    change
        .identity
        .clone()
        .unwrap_or_else(|| format!("emergency-{}", change.sequence))
}

fn atom_entry(change: &Change, sender: &str, origin: &str, lang: &str, default: &str) -> String {
    let mut entry = String::from("<entry>\n");
    let sent = change.sent.to_rfc3339_opts(SecondsFormat::Secs, true);
    element(
        &mut entry,
        "id",
        &format!("{sender}#emergency-{}", change.sequence),
    );
    element(&mut entry, "title", &change.title(lang, default));
    element(&mut entry, "updated", &sent);
    element(&mut entry, "published", &sent);
    element(&mut entry, "summary", change.summary(lang, default));
    element(&mut entry, "cap:identifier", &identifier(change));
    element(&mut entry, "cap:sender", sender);
    element(&mut entry, "cap:sent", &change.cap_time());
    element(&mut entry, "cap:status", "Actual");
    element(&mut entry, "cap:msgType", change.action.cap());
    let _ = writeln!(
        entry,
        r#"<link rel="alternate" type="text/html" href="{}"/>"#,
        esc(&detail_url(origin, change.sequence, lang))
    );
    let _ = writeln!(
        entry,
        r#"<link rel="related" type="{CAP}" href="{}"/>"#,
        esc(&cap_url(origin, change.sequence))
    );
    entry.push_str("</entry>\n");
    entry
}

async fn atom(app: App, Query(query): Query<Search>) -> Web<Response> {
    let conn = app.store.read()?;
    conn.execute_batch("BEGIN").map_err(anyhow::Error::from)?;
    let settings = workflow::settings(&conn)?;
    let lang = query
        .lang
        .filter(|lang| settings.languages.contains(lang))
        .unwrap_or_else(|| settings.default_language.clone());
    let origin = app.public_origin.trim_end_matches('/').to_owned();
    let sender = publisher(&conn, &origin)?;
    let (latest, updated): (i64, String) = conn
        .query_row(
            &format!(
                "SELECT sequence,published_at FROM ({HISTORY}) ORDER BY sequence DESC LIMIT 1"
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(anyhow::Error::from)?
        .unwrap_or((0, "1970-01-01T00:00:00Z".into()));
    let title = model::localized(&settings.name, &lang, &settings.default_language).0;
    let mut head = format!(
        r#"{XML_HEADER}<feed xmlns="http://www.w3.org/2005/Atom" xmlns:cap="{CAP_NS}" xml:lang="{lang}">
"#
    );
    let feed_url = format!("{origin}{}", local_url(FEED, &lang));
    element(&mut head, "id", &feed_url);
    element(
        &mut head,
        "title",
        &format!("{title} · {}", tr(&lang, "Emergency alerts")),
    );
    element(&mut head, "updated", &updated);
    head.push_str("<author>\n");
    element(&mut head, "name", title);
    head.push_str("</author>\n");
    let _ = writeln!(
        head,
        r#"<link rel="self" type="{ATOM}" href="{}"/>"#,
        esc(&feed_url)
    );
    let _ = writeln!(
        head,
        r#"<link rel="alternate" type="text/html" href="{}"/>"#,
        esc(&format!("{origin}{}", local_url("/trust", &lang)))
    );
    head.push_str(&websub::hub_link(app.websub_hub.as_ref()));
    // Include author, origin and language in the validator as well as the newest sequence.
    let tag = HeaderValue::from_str(&format!(
        "W/\"emergency-atom-v1-{latest}-{}\"",
        hex::encode(Sha256::digest(format!(
            "{head}\n{}\n{sender}",
            settings.default_language
        )))
    ))
    .map_err(anyhow::Error::from)?;
    let body = exports::stream_bytes(move |out| {
        let mut stmt = conn.prepare(&format!("{HISTORY} ORDER BY h.sequence DESC"))?;
        let mut rows = stmt.query([])?;
        out.write_all(head.as_bytes())?;
        while let Some(row) = rows.next()? {
            let entry = atom_entry(
                &Change::read(row)?,
                &sender,
                &origin,
                &lang,
                &settings.default_language,
            );
            out.write_all(entry.as_bytes())?;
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
    response.headers_mut().insert(header::ETAG, tag);
    websub::advertise(response.headers_mut(), &feed_url, app.websub_hub.as_ref());
    Ok(response)
}

fn references(conn: &Connection, sender: &str, change: &Change) -> Result<String> {
    if change.action == Action::Alert {
        return Ok(String::new());
    }
    let mut stmt = conn.prepare(&format!(
        "{HISTORY} AND h.sequence < ?1
           AND h.sequence >= COALESCE((
                SELECT MAX(sequence) FROM public_history
                WHERE kind='emergency' AND id='site' AND action='Activated' AND sequence < ?1
           ),0)
         ORDER BY h.sequence"
    ))?;
    let mut rows = stmt.query([change.sequence])?;
    let mut list = String::new();
    while let Some(row) = rows.next()? {
        let previous = Change::read(row)?;
        if previous.action == Action::Cancel {
            list.clear();
            continue;
        }
        if !list.is_empty() {
            list.push(' ');
        }
        let _ = write!(
            list,
            "{sender},{},{}",
            identifier(&previous),
            previous.cap_time()
        );
    }
    Ok(list)
}

async fn cap(app: App, Path(sequence): Path<i64>) -> Web<Response> {
    cap_response(app, sequence).await
}

async fn cap_file(app: App, Path(file): Path<String>) -> Web<Response> {
    let sequence = file
        .strip_suffix(".xml")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|seq| format!("{seq}.xml") == file)
        .ok_or_else(|| Error::missing("Emergency alert not found"))?;
    cap_response(app, sequence).await
}

async fn cap_response(app: App, sequence: i64) -> Web<Response> {
    let document = block(move || {
        let mut conn = app.store.read()?;
        let tx = conn.transaction()?;
        let change = {
            let mut stmt = tx.prepare(&format!("{HISTORY} AND h.sequence=?1"))?;
            let mut rows = stmt.query(params![sequence])?;
            rows.next()?.map(Change::read).transpose()?
        };
        let Some(change) = change else {
            return Ok(None);
        };
        let settings = settings_at(&tx, sequence)?;
        let origin = app.public_origin.trim_end_matches('/');
        Ok(Some(cap_document(&tx, &change, &settings, origin)?))
    })
    .await?
    .ok_or_else(|| Error::missing("Emergency alert not found"))?;
    let digest = hex::encode(Sha256::digest(document.as_bytes()));
    let mut response = (
        [(header::CONTENT_TYPE, "application/cap+xml; charset=utf-8")],
        document,
    )
        .into_response();
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{digest}\"")).map_err(anyhow::Error::from)?,
    );
    Ok(response)
}

fn settings_at(conn: &Connection, sequence: i64) -> Result<Settings> {
    let settings: Option<String> = conn
        .query_row(
            "SELECT json_extract(change.value,'$.value')
             FROM public_history h JOIN events e ON e.seq=h.sequence
             CROSS JOIN json_each(e.event,'$.changes') change
             WHERE h.kind='settings' AND h.id='site' AND h.sequence<=?1
             AND json_extract(change.value,'$.kind')='settings'
             AND json_extract(change.value,'$.id')='site'
             AND json_extract(change.value,'$.op')='put'
             ORDER BY h.sequence DESC LIMIT 1",
            [sequence],
            |row| row.get(0),
        )
        .optional()?;
    Ok(settings
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default())
}

fn cap_document(
    conn: &Connection,
    change: &Change,
    settings: &Settings,
    origin: &str,
) -> Result<String> {
    let sender = publisher(conn, origin)?;
    let default = &settings.default_language;
    let mut document = format!(
        r#"{XML_HEADER}<alert xmlns="{CAP_NS}">
"#
    );
    element(&mut document, "identifier", &identifier(change));
    element(&mut document, "sender", &sender);
    element(&mut document, "sent", &change.cap_time());
    element(&mut document, "status", "Actual");
    element(&mut document, "msgType", change.action.cap());
    element(&mut document, "scope", "Public");
    let references = references(conn, &sender, change)?;
    if !references.is_empty() {
        element(&mut document, "references", &references);
    }
    let mut languages = BTreeSet::new();
    if let Some(message) = &change.message {
        languages.extend(
            message
                .title
                .keys()
                .filter(|lang| model::language(lang))
                .map(String::as_str),
        );
    }
    if languages.is_empty() {
        languages.insert(default);
    }
    for lang in languages {
        let summary = change.summary(lang, default);
        let sender_name = model::localized(&settings.name, lang, default).0;
        let event = change.message.as_ref().map_or("", |message| {
            model::localized(&message.title, lang, default).0
        });
        let headline = change.title(lang, default);
        let mut description = summary.to_owned();
        if change.action != Action::Cancel {
            let message = change
                .message
                .as_ref()
                .context("Missing active emergency message")?;
            let html = model::localized(&message.html, lang, default).0;
            let details = model::html_text(html);
            if !details.is_empty() && details != summary {
                description.push_str("\n\n");
                description.push_str(&details);
            }
            for image in &message.images {
                let text = model::localized(&image.accessibility.transcription, lang, default).0;
                if !text.trim().is_empty() {
                    description.push_str("\n\n");
                    description.push_str(text);
                }
            }
        }
        document.push_str("<info>\n");
        element(&mut document, "language", lang);
        element(&mut document, "category", "Other");
        element(
            &mut document,
            "event",
            if event.is_empty() { &headline } else { event },
        );
        let details = change.message.as_ref().map(|message| &message.cap);
        let urgency = if change.action == Action::Cancel {
            "Past"
        } else {
            details
                .and_then(|details| details.urgency.as_deref())
                .unwrap_or("Unknown")
        };
        element(&mut document, "urgency", urgency);
        element(
            &mut document,
            "severity",
            details
                .and_then(|details| details.severity.as_deref())
                .unwrap_or("Unknown"),
        );
        element(
            &mut document,
            "certainty",
            details
                .and_then(|details| details.certainty.as_deref())
                .unwrap_or("Unknown"),
        );
        if change.action != Action::Cancel
            && let Some(expires) = change.message.as_ref().and_then(|message| message.expires)
        {
            element(
                &mut document,
                "expires",
                &expires.format("%Y-%m-%dT%H:%M:%S-00:00").to_string(),
            );
        }
        element(&mut document, "senderName", sender_name);
        element(&mut document, "headline", &headline);
        element(&mut document, "description", &description);
        element(
            &mut document,
            "web",
            &detail_url(origin, change.sequence, lang),
        );
        if let Some(details) = details.filter(|details| !details.area.is_empty()) {
            document.push_str("<area>\n");
            element(
                &mut document,
                "areaDesc",
                model::localized(&details.area, lang, default).0,
            );
            if let Some(polygon) = &details.polygon {
                element(&mut document, "polygon", polygon);
            }
            document.push_str("</area>\n");
        }
        document.push_str("</info>\n");
    }
    document.push_str("</alert>\n");
    Ok(document)
}
