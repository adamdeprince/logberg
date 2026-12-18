mod markdown;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Seek, SeekFrom, Write},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path, Query},
    http::{HeaderValue, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::STANDARD, write::EncoderWriter};
use futures_util::StreamExt;
use lopdf::{Dictionary, Document as Pdf, Object, Stream, dictionary};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::{
    App, Error, HttpChunks, Web, block, file_body,
    model::{self, Document, FieldType, Page, Record, Widget, WidgetBody},
    ordinance::Outline,
    public::{Search, Site, esc, local_url, template, tr},
    store::{self, Store},
};

pub fn router() -> Router<App> {
    Router::new()
        .route("/exports", get(index))
        .route("/exports/traffic.csv", get(crate::traffic::download))
        .route("/exports/schema.json", get(schema))
        .route("/exports/site.json", get(site_json))
        .route("/exports/site.xml", get(site_xml))
        .route("/exports/{widget}/{format}", get(dataset))
}

fn public_collection(widget: &Widget) -> bool {
    matches!(
        widget.body,
        WidgetBody::Documents
            | WidgetBody::Records { .. }
            | WidgetBody::Calendar { .. }
            | WidgetBody::Ordinances
    )
}

async fn index(app: App, Query(query): Query<Search>) -> Web<Html<String>> {
    let conn = app.store.read()?;
    let site = Site::for_store(&conn, &app.store)?;
    let lang = site.lang(query.lang.as_deref());
    let title = tr(lang, "Public downloads");
    let mut items = format!(
        r#"<li><a href="/exports/traffic.csv">{}</a></li>"#,
        tr(lang, "Daily totals by resource (CSV)")
    );
    for widget in site.widgets() {
        // Layouts are included in the site exports, not individual datasets.
        if matches!(widget.body, WidgetBody::Layout { .. }) {
            continue;
        }
        let name = model::localized(&widget.title, lang, &site.settings.default_language).0;
        items.push_str(&format!("<li><h2>{}</h2><p class=\"row\">", esc(name)));
        if matches!(widget.body, WidgetBody::Blog { .. }) {
            items.push_str(&crate::blog::feed_links(&widget.id, lang));
            items.push_str("</p></li>");
            continue;
        }
        for format in ["csv", "xml", "json", "pdf"] {
            items.push_str(&format!(
                r#"<a href="{}">{}<span class="visually-hidden"> — {}</span></a>"#,
                esc(&local_url(
                    &format!("/exports/{}/{format}", widget.id),
                    lang
                )),
                format.to_uppercase(),
                esc(name)
            ));
        }
        if matches!(widget.body, WidgetBody::Calendar { .. }) {
            items.push_str(&crate::calendar::subscription_link(
                &site,
                Some(&widget.id),
                lang,
            ));
        }
        items.push_str("</p></li>");
    }
    let body = format!(
        "<h1>{title}</h1><p class=\"row\"><a href=\"/exports/site.json\">{}</a><a href=\"/exports/site.xml\">{}</a><a href=\"/exports/schema.json\">{}</a></p><ul class=\"items\">{items}</ul>",
        tr(lang, "Entire site JSON"),
        tr(lang, "Entire site XML"),
        tr(lang, "Schema and field definitions")
    );
    Ok(template(&site, lang, title, "/exports", body))
}

async fn schema(app: App) -> Web<axum::Json<Value>> {
    let conn = app.store.read()?;
    let site = Site::load(&conn)?;
    let mut definitions = BTreeMap::new();
    let mut widget_schemas = BTreeMap::new();
    for widget in site.widgets() {
        let item = match &widget.body {
            WidgetBody::Traffic { .. } => {
                json!({"type":"object","required":["date","pages","documents","originals","witness"],"properties":{"date":{"type":"string","format":"date"},"pages":{"type":"integer"},"documents":{"type":"integer"},"originals":{"type":"integer"},"witness":{"type":["string","null"]}}})
            }
            WidgetBody::Weather { .. } => {
                widget_schemas.insert(&widget.id, json!({
                    "type":"object",
                    "description":"Weather widget configuration. Live forecasts are retrieved independently.",
                    "required":["id","title","type","zip"],
                    "properties":{
                        "id":{"type":"string"}, "title":{"type":"object"},
                        "type":{"const":"weather"}, "zip":{"type":"string","pattern":"^[0-9]{5}$"}
                    }
                }));
                continue;
            }
            WidgetBody::Documents => json!({
                "type":"object","required":["original","sha3_512"], "properties":{
                    "id":{"type":"string"}, "title":{"type":"object","additionalProperties":{"type":"string"}},
                    "date":{"type":"string"}, "original":{"type":"string","format":"uri-reference"}, "asset":{"type":"string"},
                    "sha3_512":{"type":"string","pattern":"^[0-9a-f]{128}$"},
                    "filename":{"type":"string"}, "viewers":{"type":"array","items":{"type":"string"}},
                    "language":{"type":"string"},
                    "translations":{"type":"object","additionalProperties":{"type":"string"}},
                    "verification":{"type":"object","description":"Public key, SHA3-512 fingerprint, canonical signed manifest, audit event and covering checkpoint."},
                    "accessibility":{"type":"object", "properties":{"mode":{"type":"string"},"description":{"type":"object"},"transcription":{"type":"object"}}}
                }
            }),
            WidgetBody::Ordinances => json!({
                "type":"object",
                "required":["id","widget","parent","position","section","title","html"],
                "properties":{
                    "id":{"type":"string"},
                    "widget":{"type":"string","description":"ID of the ordinances widget"},
                    "parent":{"type":["string","null"],"description":"Parent item ID, or null for a top-level section"},
                    "position":{"type":"integer","minimum":1,"description":"Sort order among items with the same parent. Ties sort by item ID."},
                    "section":{"type":"string","description":"Current section number derived from the outline, such as 1.2"},
                    "title":{"type":"object","additionalProperties":{"type":"string"}},
                    "html":{"type":"object","additionalProperties":{"type":"string"}}
                }
            }),
            WidgetBody::Records { fields } | WidgetBody::Calendar { fields } => {
                let mut properties = BTreeMap::new();
                let mut required = Vec::new();
                for field in fields {
                    let kind = match field.kind {
                        FieldType::Number => "number",
                        FieldType::Boolean => "boolean",
                        _ => "string",
                    };
                    let format = match field.kind {
                        FieldType::Date => Some("date"),
                        FieldType::Email => Some("email"),
                        _ => None,
                    };
                    let label = model::localized(
                        &field.label,
                        &site.settings.default_language,
                        &site.settings.default_language,
                    )
                    .0;
                    let mut property = if matches!(
                        field.kind,
                        FieldType::Text | FieldType::LongText
                    ) {
                        json!({"title":label,"oneOf":[{"type":"string"},{"type":"object","additionalProperties":{"type":"string"}}]})
                    } else {
                        json!({"type":kind,"title":label})
                    };
                    if let Some(format) = format {
                        property["format"] = json!(format);
                    }
                    properties.insert(&field.name, property);
                    if field.required {
                        required.push(&field.name);
                    }
                }
                json!({
                    "type":"object","properties":{
                        "id":{"type":"string"}, "title":{"type":"object","additionalProperties":{"type":"string"}},
                        "date":{"type":"string"},
                        "occurred_time":{"type":"string","pattern":"^(?:[01][0-9]|2[0-3]):[0-5][0-9](?::[0-5][0-9])?$","description":"Local civil time of the event on the record date, when known."},
                        "fields":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
                    }
                })
            }
            _ => {
                let value = serde_json::to_value(widget).map_err(anyhow::Error::from)?;
                let mut properties = BTreeMap::new();
                for (key, value) in value.as_object().into_iter().flatten() {
                    let kind = match value {
                        Value::String(_) => "string",
                        Value::Array(_) => "array",
                        Value::Object(_) => "object",
                        Value::Bool(_) => "boolean",
                        Value::Number(_) => "number",
                        Value::Null => "null",
                    };
                    properties.insert(key, json!({"type":kind}));
                }
                widget_schemas.insert(&widget.id, json!({
                    "title": model::localized(&widget.title, &site.settings.default_language, &site.settings.default_language).0,
                    "type":"object", "properties":properties,
                    "description": format!("Published {} widget. Public downloads are at /exports/{}/{{format}}.", widget.body.kind(), widget.id)
                }));
                continue;
            }
        };
        definitions.insert(&widget.id, json!({
            "title": model::localized(&widget.title, &site.settings.default_language, &site.settings.default_language).0,
            "type":"array", "items":item,
            "description": format!("Published {} widget. Its public downloads are at /exports/{}/{{format}}.", widget.body.kind(), widget.id)
        }));
    }
    let mut settings = json!({"type":"object"});
    if site.settings.active_emergency().is_some() {
        settings["properties"] = json!({
            "emergency": {
                "type":"object","required":["active","title","summary","html","images"],
                "properties":{
                    "active":{"const":true},"title":{"type":"object"},"summary":{"type":"object"},
                    "html":{"type":"object"},"images":{"type":"array"}
                }
            },
            "emergency_revision":{"type":"string"}
        });
    }
    let favicon = json!({"type":"object","required":["asset"],"properties":{"asset":{"type":"string","pattern":"^([0-9a-f]{64}|[0-9a-f]{128})$"}}});
    settings["properties"]["favicon"] = favicon.clone();
    Ok(axum::Json(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "title": "Sovereignty public site export",
        "type":"object",
        "properties":{
            "settings":settings,
            "virtual_hosts":{"type":"array","items":{"type":"object","required":["id","hostname","home"],
                "properties":{"id":{"type":"string","format":"uuid"},"hostname":{"type":"string","format":"hostname"},"home":{"type":"string","format":"uuid"},"favicon":favicon}}},
            "pages":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"title":{"type":"object"},"slug":{"type":"string"},"rows":{"type":"array"}}}},
            "collections":{"type":"object","properties":definitions,"additionalProperties":false},
            "assets":{"type":"object","additionalProperties":{
                "type":"object","required":["mime","sha3_512","url"],
                "properties":{"mime":{"type":"string"},"sha3_512":{"type":"string","pattern":"^[0-9a-f]{128}$"},"url":{"type":"string","format":"uri-reference"}}
            }}
        },
        "required":["settings","pages","collections","assets"],
        "$defs":widget_schemas,
        "description":"JSON contains localized maps keyed by language. XML uses objects with named entries, arrays with items, and value elements with their scalar type. Resolve download URLs against the export URL and verify the original bytes using sha3_512. Asset IDs remain storage identifiers."
    })))
}

async fn site_json(app: App) -> Web<Response> {
    whole(app, false).await
}
async fn site_xml(app: App) -> Web<Response> {
    whole(app, true).await
}

async fn whole(app: App, as_xml: bool) -> Web<Response> {
    let body = stream_bytes(move |mut output| {
        let mut conn = app.store.read()?;
        let tx = conn.transaction()?;
        write_site(
            &tx,
            &mut output,
            SiteExport::Public {
                store: &app.store,
                host: app.traffic.host,
                as_xml,
            },
        )
    })
    .await?;
    let (mime, filename) = if as_xml {
        ("application/xml", "site.xml")
    } else {
        ("application/json", "site.json")
    };
    attachment(body, mime, filename)
}

pub(crate) async fn stream_bytes(
    write: impl FnOnce(&mut dyn Write) -> Result<()> + Send + 'static,
) -> Web<Body> {
    // A single queued chunk lets the client pace both SQLite reads and encoding.
    let (sender, mut receiver) = mpsc::channel(1);
    tokio::task::spawn_blocking(move || {
        let export = || -> Result<()> {
            let mut output = io::BufWriter::new(HttpChunks(&sender));
            if let Err(error) = write(&mut output) {
                // Report a failed stream without flushing the unfinished suffix.
                drop(output.into_parts());
                return Err(error);
            }
            output.flush()?;
            Ok(())
        };
        if let Err(error) = export() {
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::BrokenPipe)
            {
                return;
            }
            tracing::error!(%error, "Stream public export");
            let _ = sender.blocking_send(Err(io::Error::other("Read public export")));
        }
    });
    // Open the read snapshot and confirm output before committing the HTTP response.
    let first = receiver
        .recv()
        .await
        .context("Export ended without output")?
        .map_err(anyhow::Error::from)?;
    let remaining = futures_util::stream::unfold(receiver, |mut receiver| async {
        receiver.recv().await.map(|chunk| (chunk, receiver))
    });
    let stream = futures_util::stream::once(async move { Ok(first) }).chain(remaining);
    Ok(Body::from_stream(stream))
}

pub(crate) enum SiteExport<'a> {
    Public {
        store: &'a Store,
        as_xml: bool,
        host: crate::traffic::Host,
    },
    Witness(&'a [u8; 8]),
}

pub(crate) fn write_site(
    conn: &Connection,
    output: &mut impl Write,
    mode: SiteExport<'_>,
) -> Result<()> {
    let (public, as_xml, snapshot, host) = match mode {
        SiteExport::Public {
            store,
            as_xml,
            host,
        } => (Some(store), as_xml, None, host),
        SiteExport::Witness(sequence) => (None, false, Some(sequence), Default::default()),
    };
    let site_settings = crate::workflow::settings(conn)?;
    let mut assets = BTreeMap::<String, Option<String>>::new();
    let mut fingerprints = BTreeMap::<String, String>::new();
    let mut settings = serde_json::to_value(&site_settings)?;
    if let Some(icon) = &site_settings.favicon {
        assets.insert(icon.asset.clone(), None);
    }
    if let Some(fields) = settings.as_object_mut() {
        fields.remove("save_metadata");
        if let Some(emergency) = site_settings.active_emergency() {
            assets.extend(
                emergency
                    .images
                    .iter()
                    .map(|image| (image.asset.clone(), None)),
            );
        } else {
            fields.remove("emergency");
            fields.remove("emergency_revision");
        }
        if snapshot.is_some() {
            fields.remove("independent_approval");
        }
    }
    if as_xml {
        output.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><muni><settings>")?;
        xml(&mut *output, &settings)?;
        output.write_all(b"</settings>")?;
    } else {
        output.write_all(if public.is_some() {
            b"{\"settings\":"
        } else {
            b"{\"format_version\":1,\"settings\":"
        })?;
        serde_json::to_writer(&mut *output, &settings)?;
    }
    // Preserve the signed v1 bytes when replaying pre-virtual-host publications.
    let mut started = false;
    store::for_each(conn, "virtual_host", |id, mut host| {
        if let Some(asset) = host.pointer("/favicon/asset").and_then(Value::as_str) {
            assets.insert(asset.to_owned(), None);
        }
        host["id"] = json!(id);
        if as_xml {
            if !started {
                output.write_all(b"<virtual_hosts>")?;
            }
            output.write_all(b"<virtual_host>")?;
            xml(&mut *output, &host)?;
            output.write_all(b"</virtual_host>")?;
        } else {
            output.write_all(if started {
                b","
            } else {
                b",\"virtual_hosts\":["
            })?;
            serde_json::to_writer(&mut *output, &host)?;
        }
        started = true;
        Ok(())
    })?;
    if started {
        output.write_all(if as_xml { b"</virtual_hosts>" } else { b"]" })?;
    }
    output.write_all(if as_xml { b"<pages>" } else { b",\"pages\":[" })?;
    let mut first_page = true;
    store::for_each(conn, "page", |id, value| {
        let page: Page = model::decode(value, "page")?;
        let mut page_value = serde_json::to_value(&page)?;
        page_value["id"] = json!(id);
        if as_xml {
            output.write_all(b"<page>")?;
            xml(&mut *output, &page_value)?;
            output.write_all(b"</page>")?;
        } else {
            if !first_page {
                output.write_all(b",")?;
            }
            serde_json::to_writer(&mut *output, &page_value)?;
        }
        for widget in page.rows.iter().flatten() {
            assets.extend(
                widget
                    .body
                    .image_assets()
                    .map(|asset| (asset.to_owned(), None)),
            );
        }
        if snapshot.is_some() {
            output.flush()?;
        }
        first_page = false;
        Ok(())
    })?;
    output.write_all(if as_xml {
        b"</pages><collections>"
    } else {
        b"],\"collections\":{"
    })?;
    // A second ordered scan keeps the export independent of total page metadata size.
    let mut first_collection = true;
    let mut collections = BTreeSet::new();
    store::for_each(conn, "page", |_, value| {
        let mut page: Page = model::decode(value, "page")?;
        for widget in page.rows.iter_mut().flatten() {
            widget.resolve_calendar(&site_settings);
        }
        for widget in page.rows.iter().flatten().filter(|widget| {
            (public_collection(widget)
                || (snapshot.is_none() && matches!(widget.body, WidgetBody::Traffic { .. })))
                && collections.insert(widget.id.clone())
        }) {
            if as_xml {
                write!(output, "<collection id=\"{}\">", widget.id)?;
            } else {
                if !first_collection {
                    output.write_all(b",")?;
                }
                write!(output, "\"{}\":[", widget.id)?;
            }
            let mut first = true;
            rows(conn, widget, host, |mut value, document_revision| {
                if let Some(sequence) = snapshot {
                    let kind = match widget.body {
                        WidgetBody::Documents => "document",
                        WidgetBody::Ordinances => "ordinance_item",
                        _ => "record",
                    };
                    let id = value["id"]
                        .as_str()
                        .context("Published collection item has no ID")?;
                    crate::payload::reference(conn, sequence, kind, id)?;
                }
                if let Some(asset) = value.get("asset").and_then(Value::as_str) {
                    if let (Some(store), Some(revision)) = (public, document_revision) {
                        let id = value["id"]
                            .as_str()
                            .context("Published document has no ID")?;
                        let nocache = store::asset_mime(conn, asset)?
                            .is_some_and(|mime| mime.starts_with("image/"));
                        let suffix = if nocache { "?nocache" } else { "" };
                        let original = format!("/trust/{revision}/document/{id}/original{suffix}");
                        if !fingerprints.contains_key(asset) {
                            fingerprints
                                .insert(asset.to_owned(), store.asset_fingerprint(conn, asset)?);
                        }
                        let fingerprint = json!(fingerprints[asset]);
                        assets
                            .entry(asset.to_owned())
                            .or_insert_with(|| Some(original.clone()));
                        value["original"] = json!(original);
                        value["sha3_512"] = fingerprint;
                    } else {
                        assets.entry(asset.to_owned()).or_insert(None);
                    }
                }
                if as_xml {
                    output.write_all(b"<item>")?;
                    xml(&mut *output, &value)?;
                    output.write_all(b"</item>")?;
                } else {
                    if !first {
                        output.write_all(b",")?;
                    }
                    serde_json::to_writer(&mut *output, &value)?;
                }
                first = false;
                Ok(())
            })?;
            output.write_all(if as_xml { b"</collection>" } else { b"]" })?;
            if snapshot.is_some() {
                output.flush()?;
            }
            first_collection = false;
        }
        Ok(())
    })?;
    output.write_all(if as_xml {
        b"</collections><assets>"
    } else {
        b"},\"assets\":{"
    })?;
    for (index, (digest, original)) in assets.iter().enumerate() {
        let mime = store::asset_mime(conn, digest)?.context("Published asset is missing")?;
        if let Some(sequence) = snapshot {
            if index != 0 {
                output.write_all(b",")?;
            }
            let descriptor = crate::payload::reference_asset(conn, sequence, digest, mime)?;
            serde_json::to_writer(&mut *output, digest)?;
            output.write_all(b":")?;
            serde_json::to_writer(&mut *output, &descriptor)?;
            continue;
        }
        let store = public.context("Public export is missing its asset store")?;
        let fingerprint = match fingerprints.get(digest) {
            Some(fingerprint) => fingerprint.clone(),
            None => store.asset_fingerprint(conn, digest)?,
        };
        let url = original.clone().unwrap_or_else(|| {
            let suffix = if mime.starts_with("image/") {
                "?nocache"
            } else {
                ""
            };
            format!("/media/{digest}{suffix}")
        });
        if as_xml {
            write!(
                output,
                "<asset id=\"{digest}\" sha3-512=\"{fingerprint}\" mime=\"{}\"><url>{}</url></asset>",
                esc(&mime),
                esc(&url)
            )?;
        } else {
            if index != 0 {
                output.write_all(b",")?;
            }
            serde_json::to_writer(&mut *output, digest)?;
            output.write_all(b":")?;
            serde_json::to_writer(
                &mut *output,
                &json!({"mime":mime,"sha3_512":fingerprint,"url":url}),
            )?;
        }
    }
    output.write_all(if as_xml { b"</assets></muni>" } else { b"}}" })?;
    Ok(())
}

async fn dataset(
    app: App,
    Path((id, format)): Path<(String, String)>,
    Query(query): Query<Search>,
) -> Web<Response> {
    if format == crate::calendar::FORMAT {
        return crate::calendar::download(app, id, query).await;
    }
    let (mime, extension) = match format.as_str() {
        "csv" => ("text/csv; charset=utf-8", "csv"),
        "json" => ("application/json", "json"),
        "xml" => ("application/xml", "xml"),
        "pdf" => ("application/pdf", "pdf"),
        _ => return Err(Error::missing("Export format not found")),
    };
    {
        let conn = app.store.read()?;
        let site = Site::load(&conn)?;
        if site.widget(&id).is_none() {
            return Err(Error::missing("Collection not found"));
        }
    }
    let (file, name) = block(move || {
        let mut conn = app.store.read()?;
        let tx = conn.transaction()?;
        let site = Site::load(&tx)?;
        let widget = site.widget(&id).context("Widget is no longer available")?;
        let mut file = tempfile::tempfile()?;
        let default = &site.settings.default_language;
        let lang = site.lang(query.lang.as_deref());
        let name = collection_filename(model::localized(&widget.title, lang, default).0);
        let localized_document = |value: &Value| {
            value["language"]
                .as_str()
                .is_none_or(|language| language == lang)
        };
        match format.as_str() {
            "csv" => {
                let mut writer = csv::Writer::from_writer(&mut file);
                let mut columns = vec!["id".to_owned(), "title".to_owned()];
                if matches!(
                    widget.body,
                    WidgetBody::Documents
                        | WidgetBody::Records { .. }
                        | WidgetBody::Calendar { .. }
                ) {
                    columns.push("date".into());
                }
                match &widget.body {
                    WidgetBody::Traffic { .. } => {
                        columns = ["date", "pages", "documents", "originals", "witness"]
                            .map(str::to_owned)
                            .to_vec()
                    }
                    WidgetBody::Records { fields } | WidgetBody::Calendar { fields } => {
                        columns.push("occurred_time".into());
                        for field in fields {
                            let column = if columns.contains(&field.name) {
                                format!("fields.{}", field.name)
                            } else {
                                field.name.clone()
                            };
                            columns.push(column);
                        }
                    }
                    WidgetBody::Documents => columns.extend(
                        ["filename", "original", "description", "transcription"]
                            .into_iter()
                            .map(str::to_owned),
                    ),
                    WidgetBody::Ordinances => columns.extend(
                        ["section", "parent", "position", "widget", "html"]
                            .into_iter()
                            .map(str::to_owned),
                    ),
                    _ => {
                        let config = serde_json::to_value(widget)?;
                        if let Some(values) = config.as_object() {
                            columns.extend(
                                values
                                    .keys()
                                    .filter(|key| !matches!(key.as_str(), "id" | "title"))
                                    .cloned(),
                            );
                        }
                    }
                }
                writer.write_record(&columns)?;
                rows(&tx, widget, app.traffic.host, |value, _| {
                    if !localized_document(&value) {
                        return Ok(());
                    }
                    let values = columns.iter().map(|column| {
                        let field =
                            |name: &str| value.get("fields").and_then(|fields| fields.get(name));
                        let value = match column.strip_prefix("fields.") {
                            Some(name) => field(name),
                            None => value
                                .get(column)
                                .or_else(|| field(column))
                                .or_else(|| value.get("accessibility")?.get(column)),
                        };
                        let output = value
                            .map(|value| cell(value, lang, default))
                            .unwrap_or_default();
                        if value.is_some_and(|value| value.is_string() || value.is_object())
                            && dangerous_csv(&output)
                        {
                            format!("'{output}")
                        } else {
                            output
                        }
                    });
                    writer.write_record(values)?;
                    Ok(())
                })?;
                writer.flush()?;
            }
            "json" => {
                file.write_all(b"[")?;
                let mut first = true;
                rows(&tx, widget, app.traffic.host, |value, _| {
                    if !first {
                        file.write_all(b",")?;
                    }
                    serde_json::to_writer(&mut file, &value)?;
                    first = false;
                    Ok(())
                })?;
                file.write_all(b"]")?;
            }
            "xml" => {
                file.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><collection>")?;
                rows(&tx, widget, app.traffic.host, |value, _| {
                    file.write_all(b"<item>")?;
                    xml(&mut file, &value)?;
                    file.write_all(b"</item>")?;
                    Ok(())
                })?;
                file.write_all(b"</collection>")?;
            }
            "pdf" => {
                let title = model::localized(&widget.title, lang, default).0;
                let mut pdf = PdfReport::new(title, lang)?;
                rows(&tx, widget, app.traffic.host, |value, _| {
                    if !localized_document(&value) {
                        return Ok(());
                    }
                    let heading = value
                        .get("title")
                        .map(|value| cell(value, lang, default))
                        .unwrap_or_default();
                    let date = value
                        .get("date")
                        .map(|value| cell(value, lang, default))
                        .unwrap_or_default();
                    if matches!(widget.body, WidgetBody::Documents)
                        && pdf.guide(&value, lang, default, &heading, &date, &app.public_origin)?
                    {
                        return Ok(());
                    }
                    if let Some(section) = value.get("section").and_then(Value::as_str) {
                        let section_label = tr(lang, "Section");
                        let caption = if heading.is_empty() {
                            format!("{section_label} {section}")
                        } else {
                            format!("{section_label} {section}. {heading}")
                        };
                        pdf.line(&caption)?;
                        pdf.line(&readable_html(&cell(&value["html"], lang, default)))?;
                    } else {
                        let time = value["occurred_time"].as_str().unwrap_or_default();
                        pdf.line(format!("{heading} {date} {time}").trim_end())?;
                    }
                    if let Some(fields) = value.get("fields").and_then(Value::as_object) {
                        for (key, value) in fields {
                            let label = match &widget.body {
                                WidgetBody::Records { fields }
                                | WidgetBody::Calendar { fields } => fields
                                    .iter()
                                    .find(|field| field.name == *key)
                                    .map_or(key.as_str(), |field| {
                                        model::localized(&field.label, lang, default).0
                                    }),
                                _ => key,
                            };
                            pdf.line(&format!("  {label}: {}", cell(value, lang, default)))?;
                        }
                    }
                    if let Some(original) = value.get("original").and_then(Value::as_str) {
                        pdf.line(&format!("  {}{original}", app.public_origin))?;
                    }
                    if let Some(text) = value
                        .pointer("/accessibility/transcription")
                        .filter(|value| value.is_object())
                    {
                        pdf.line(&cell(text, lang, default))?;
                    }
                    if !public_collection(widget) {
                        for (key, entry) in value.as_object().into_iter().flatten() {
                            if matches!(key.as_str(), "id" | "title" | "type") {
                                continue;
                            }
                            let contents = cell(entry, lang, default);
                            let contents = if key == "html" {
                                readable_html(&contents)
                            } else {
                                contents
                            };
                            pdf.line(&format!("  {key}: {contents}"))?;
                        }
                    }
                    pdf.line("")?;
                    Ok(())
                })?;
                pdf.finish(&mut file)?;
            }
            _ => unreachable!(),
        }
        Ok((file, name))
    })
    .await?;
    downloadable(file, mime, &format!("{name}.{extension}"))
}

fn collection_filename(title: &str) -> String {
    let mut name = String::new();
    let mut separator = false;
    for ch in title.nfkd().filter(|&ch| !is_combining_mark(ch)) {
        if ch.is_ascii_alphanumeric() {
            if separator && !name.is_empty() {
                name.push('-');
            }
            name.push(ch.to_ascii_lowercase());
            separator = false;
        } else {
            separator = true;
        }
    }
    if name.is_empty() {
        "collection".into()
    } else {
        name
    }
}

fn downloadable(file: std::fs::File, mime: &'static str, filename: &str) -> Web<Response> {
    let length = file.metadata().map_err(anyhow::Error::from)?.len();
    let mut response = attachment(file_body(file)?, mime, filename)?;
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    Ok(response)
}

fn attachment(body: Body, mime: &'static str, filename: &str) -> Web<Response> {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .map_err(anyhow::Error::from)?,
    );
    Ok(response)
}

fn rows(
    conn: &Connection,
    widget: &Widget,
    host: crate::traffic::Host,
    mut visitor: impl FnMut(Value, Option<i64>) -> Result<()>,
) -> Result<()> {
    if matches!(widget.body, WidgetBody::Traffic { .. }) {
        return crate::traffic::rows(conn, host, visitor);
    }
    if !public_collection(widget) {
        return visitor(serde_json::to_value(widget)?, None);
    }
    if matches!(widget.body, WidgetBody::Ordinances) {
        let outline = Outline::load(conn, &widget.id)?;
        let mut pending: Vec<_> = outline.children(None).iter().rev().collect();
        while let Some(id) = pending.pop() {
            let mut value = serde_json::to_value(&outline.items[id])?;
            value["id"] = json!(id);
            value["section"] = json!(outline.number(id));
            visitor(value, None)?;
            pending.extend(outline.children(Some(id)).iter().rev());
        }
        return Ok(());
    }
    let (kind, sql) = match widget.body {
        WidgetBody::Documents => (
            "document",
            "SELECT id,value,revision FROM objects WHERE kind='document' AND EXISTS (SELECT 1 FROM json_each(json_extract(objects.value,'$.viewers')) WHERE value=?1) ORDER BY id",
        ),
        _ => (
            "record",
            "SELECT id,value FROM objects WHERE kind='record' AND json_extract(value,'$.widget') IN (SELECT value FROM json_each(?1)) ORDER BY id",
        ),
    };
    let mut stmt = conn.prepare(sql)?;
    let key = if kind == "record" {
        serde_json::to_string(widget.record_sources())?
    } else {
        widget.id.clone()
    };
    let mut rows = stmt.query([key])?;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let value = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        let mut document_revision = None;
        let mut output = match kind {
            "document" => {
                let doc: Document = model::decode(value, "document")?;
                let mut value = serde_json::to_value(doc)?;
                value["original"] = json!(format!("/documents/{id}/original"));
                let revision = row.get(2)?;
                document_revision = Some(revision);
                if let Some(proof) = crate::audit::proof(conn, id, revision)? {
                    value["verification"] = proof;
                }
                value
            }
            _ => {
                let mut record: Record = model::decode(value, "record")?;
                let (WidgetBody::Calendar { fields } | WidgetBody::Records { fields }) =
                    &widget.body
                else {
                    continue;
                };
                record
                    .fields
                    .retain(|name, _| fields.iter().any(|field| &field.name == name));
                serde_json::to_value(record)?
            }
        };
        output["id"] = json!(id);
        visitor(output, document_revision)?;
    }
    Ok(())
}

fn dangerous_csv(value: &str) -> bool {
    value.starts_with(['\t', '\r', '\n']) || value.trim_start().starts_with(['=', '+', '-', '@'])
}

pub(crate) fn cell(value: &Value, lang: &str, default: &str) -> String {
    match value {
        Value::String(_) | Value::Object(_) => model::localized_field(value, lang, default)
            .map_or_else(String::new, |(text, _)| text.to_owned()),
        Value::Null => String::new(),
        value => value.to_string(),
    }
}

fn xml(output: &mut dyn Write, value: &Value) -> Result<()> {
    fn xml_text(value: &str) -> bool {
        value.chars().all(|ch| {
            matches!(ch, '\t' | '\n' | '\r')
                || (ch >= '\u{20}' && ch != '\u{fffe}' && ch != '\u{ffff}')
        })
    }
    match value {
        Value::Object(values) => {
            output.write_all(b"<object>")?;
            for (key, value) in values {
                if xml_text(key) {
                    write!(output, "<entry name=\"{}\">", esc(key))?;
                } else {
                    write!(
                        output,
                        "<entry name=\"{}\" name-encoding=\"base64\">",
                        STANDARD.encode(key)
                    )?;
                }
                xml(output, value)?;
                output.write_all(b"</entry>")?;
            }
            output.write_all(b"</object>")?;
        }
        Value::Array(values) => {
            output.write_all(b"<array>")?;
            for item in values {
                output.write_all(b"<item>")?;
                xml(output, item)?;
                output.write_all(b"</item>")?;
            }
            output.write_all(b"</array>")?;
        }
        Value::String(value) if xml_text(value) => {
            output.write_all(b"<value type=\"string\">")?;
            write_xml_text(output, value)?;
            output.write_all(b"</value>")?;
        }
        Value::String(value) => {
            output.write_all(b"<value type=\"string\" encoding=\"base64\">")?;
            let mut encoder = EncoderWriter::new(&mut *output, &STANDARD);
            encoder.write_all(value.as_bytes())?;
            encoder.finish()?;
            drop(encoder);
            output.write_all(b"</value>")?;
        }
        Value::Bool(value) => write!(output, "<value type=\"boolean\">{value}</value>")?,
        Value::Number(value) => write!(output, "<value type=\"number\">{value}</value>")?,
        Value::Null => output.write_all(b"<value type=\"null\"/>")?,
    }
    Ok(())
}

fn write_xml_text(output: &mut dyn Write, value: &str) -> std::io::Result<()> {
    let value = value.as_bytes();
    let mut start = 0;
    for (index, &byte) in value.iter().enumerate() {
        let entity: &[u8] = match byte {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' => b"&quot;",
            b'\'' => b"&#39;",
            _ => continue,
        };
        output.write_all(&value[start..index])?;
        output.write_all(entity)?;
        start = index + 1;
    }
    output.write_all(&value[start..])
}

fn readable_html(value: &str) -> String {
    let with_breaks = value
        .replace("</p>", "</p>\n")
        .replace("</li>", "</li>\n")
        .replace("</tr>", "</tr>\n")
        .replace("</td>", "</td> ")
        .replace("</th>", "</th> ");
    ammonia::Builder::empty()
        .clean(&with_breaks)
        .to_string()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn unicode(value: &str) -> Object {
    let mut bytes = vec![0xfe, 0xff];
    bytes.extend(value.encode_utf16().flat_map(u16::to_be_bytes));
    Object::String(bytes, lopdf::StringFormat::Hexadecimal)
}

pub(crate) fn text_pdf(
    output: &mut (impl Write + Seek),
    title: &str,
    lang: &str,
    body: &str,
) -> Result<()> {
    // Demo handouts embed a font in every file. Use the Latin subset only
    // when it covers the entire document, including punctuation.
    let subset = include_bytes!("../demos/NotoSans-Latin.ttf").as_slice();
    let face = ttf_parser::Face::parse(subset, 0).context("Cannot open demo font")?;
    let mut pdf = if title
        .chars()
        .chain(body.chars())
        .all(|ch| ch == '\n' || face.glyph_index(ch).is_some())
    {
        PdfReport::with_font(title, lang, subset)?
    } else {
        PdfReport::new(title, lang)?
    };
    pdf.line(body)?;
    pdf.finish(output)
}

struct PdfReport {
    pdf: Pdf,
    face: ttf_parser::Face<'static>,
    font_bytes: &'static [u8],
    pages: Vec<lopdf::ObjectId>,
    parents: Vec<Object>,
    sections: Vec<Object>,
    tree: lopdf::ObjectId,
    page_tree: lopdf::ObjectId,
    font: lopdf::ObjectId,
    glyphs: BTreeMap<u16, char>,
    lines: Vec<String>,
    title: String,
    lang: String,
}

impl PdfReport {
    fn new(title: &str, lang: &str) -> Result<Self> {
        Self::with_font(title, lang, include_bytes!("../assets/NotoSans.ttf"))
    }

    fn with_font(title: &str, lang: &str, font_bytes: &'static [u8]) -> Result<Self> {
        let face = ttf_parser::Face::parse(font_bytes, 0).context("Cannot open export font")?;
        let mut pdf = Pdf::with_version("1.7");
        let tree = pdf.new_object_id();
        let page_tree = pdf.new_object_id();
        let font = pdf.new_object_id();
        Ok(Self {
            pdf,
            face,
            font_bytes,
            pages: Vec::new(),
            parents: Vec::new(),
            sections: Vec::new(),
            tree,
            page_tree,
            font,
            glyphs: BTreeMap::new(),
            lines: Vec::new(),
            title: title.into(),
            lang: lang.into(),
        })
    }

    fn line(&mut self, value: &str) -> Result<()> {
        if self.pages.is_empty() && self.lines.is_empty() {
            self.write_line(&self.title.clone())?;
            self.write_line("")?;
        }
        self.write_line(value)
    }

    fn write_line(&mut self, value: &str) -> Result<()> {
        // Physical page width and font metrics determine wrapping, including unbroken strings.
        let mut line = String::new();
        let mut width = 0.;
        let max_width = 510.;
        for char in value.chars() {
            if char == '\n' {
                self.push(std::mem::take(&mut line))?;
                width = 0.;
                continue;
            }
            if char == '\r' {
                continue;
            }
            let glyph = self
                .face
                .glyph_index(char)
                .unwrap_or(ttf_parser::GlyphId(0));
            let advance = self.face.glyph_hor_advance(glyph).unwrap_or(0) as f32 * 10.
                / self.face.units_per_em() as f32;
            if width + advance > max_width && !line.is_empty() {
                self.push(std::mem::take(&mut line))?;
                width = 0.;
            }
            line.push(char);
            width += advance;
        }
        self.push(line)?;
        Ok(())
    }

    fn push(&mut self, line: String) -> Result<()> {
        self.lines.push(line);
        // Fifty lines fit the 14-point baseline between this page's margins.
        if self.lines.len() == 50 {
            self.flush_page()?;
        }
        Ok(())
    }

    fn flush_page(&mut self) -> Result<()> {
        if self.lines.is_empty() {
            return Ok(());
        }
        let page = self.pdf.new_object_id();
        let section = self.pdf.new_object_id();
        let first = self.pages.is_empty();
        self.sections.push(section.into());
        let mut parents = Vec::new();
        let mut content = Vec::new();
        for (index, line) in self.lines.drain(..).enumerate() {
            let tags = self.pdf.add_object(dictionary! {
                "Type"=>"StructElem","S"=> if first && index == 0 { "H1" } else { "P" },
                "P"=>section,"Pg"=>page,"K"=>i64::try_from(index)?,
            });
            parents.push(Object::Reference(tags));
            let mut glyph_string = String::new();
            for character in line.chars() {
                let glyph = self
                    .face
                    .glyph_index(character)
                    .unwrap_or(ttf_parser::GlyphId(0))
                    .0;
                self.glyphs.entry(glyph).or_insert(character);
                use std::fmt::Write as _;
                write!(glyph_string, "{glyph:04X}")?;
            }
            let Object::String(actual, _) = unicode(&line) else {
                unreachable!()
            };
            writeln!(
                content,
                "/P <</MCID {index} /ActualText <{}>>> BDC BT /F1 10 Tf 1 0 0 1 43 {} Tm <{glyph_string}> Tj ET EMC",
                hex::encode(actual),
                790 - index * 14
            )?;
        }
        self.pdf.objects.insert(section, dictionary! { "Type"=>"StructElem","S"=>"Sect","P"=>self.tree,"Pg"=>page,"K"=>parents.clone() }.into());
        self.add_page(page, content, parents, Vec::new())
    }

    fn add_page(
        &mut self,
        page: lopdf::ObjectId,
        content: Vec<u8>,
        parents: Vec<Object>,
        links: Vec<Object>,
    ) -> Result<()> {
        let parent_index = i64::try_from(self.parents.len() / 2)?;
        self.pages.push(page);
        self.parents.push(parent_index.into());
        self.parents.push(Object::Array(parents));
        let stream = self.pdf.add_object(Stream::new(Dictionary::new(), content));
        self.pdf.objects.insert(page, dictionary! {
            "Type"=>"Page", "Parent"=>self.page_tree, "Resources"=>dictionary!{ "Font"=>dictionary!{ "F1"=>self.font }},
            "MediaBox"=>vec![0.into(),0.into(),595.into(),842.into()], "Contents"=>stream,"StructParents"=>parent_index,"Tabs"=>"S"
        }.into());
        if !links.is_empty() {
            self.pdf.get_dictionary_mut(page)?.set("Annots", links);
        }
        Ok(())
    }

    fn finish(mut self, output: &mut (impl Write + Seek)) -> Result<()> {
        if self.pages.is_empty() && self.lines.is_empty() {
            self.line("")?;
        }
        self.flush_page()?;
        ensure!(!self.pages.is_empty(), "PDF export has no pages");
        let font_file = self.pdf.add_object(Stream::new(
            dictionary! { "Length1"=>i64::try_from(self.font_bytes.len())? },
            self.font_bytes.to_vec(),
        ));
        let bounds = self.face.global_bounding_box();
        let scale = |value: i16| f64::from(value) * 1000. / f64::from(self.face.units_per_em());
        let descriptor = self.pdf.add_object(dictionary! {
            "Type"=>"FontDescriptor","FontName"=>"NotoSans","Flags"=>32,
            "FontBBox"=>vec![scale(bounds.x_min).into(),scale(bounds.y_min).into(),scale(bounds.x_max).into(),scale(bounds.y_max).into()],
            "Ascent"=>scale(self.face.ascender()),"Descent"=>scale(self.face.descender()),"CapHeight"=>scale(self.face.capital_height().unwrap_or(self.face.ascender())),
            "ItalicAngle"=>0,"StemV"=>80,"FontFile2"=>font_file
        });
        let mut widths = Vec::new();
        for glyph in self.glyphs.keys() {
            let width = self
                .face
                .glyph_hor_advance(ttf_parser::GlyphId(*glyph))
                .unwrap_or(0);
            widths.push(i64::from(*glyph).into());
            widths.push(Object::Array(vec![
                (f64::from(width) * 1000. / f64::from(self.face.units_per_em())).into(),
            ]));
        }
        let descendant = self.pdf.add_object(dictionary! {
            "Type"=>"Font","Subtype"=>"CIDFontType2","BaseFont"=>"NotoSans","CIDToGIDMap"=>"Identity",
            "CIDSystemInfo"=>dictionary!{ "Registry"=>Object::string_literal("Adobe"),"Ordering"=>Object::string_literal("Identity"),"Supplement"=>0 },
            "FontDescriptor"=>descriptor,"W"=>widths
        });
        let mut cmap = Vec::new();
        cmap.write_all(b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Muni def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n")?;
        let mappings: Vec<_> = self.glyphs.iter().collect();
        // PDF CMaps use groups of at most 100 bfchar entries.
        for part in mappings.chunks(100) {
            writeln!(cmap, "{} beginbfchar", part.len())?;
            for (glyph, character) in part {
                let mut buffer = String::new();
                buffer.push(**character);
                let Object::String(bytes, _) = unicode(&buffer) else {
                    unreachable!()
                };
                writeln!(cmap, "<{glyph:04X}> <{}>", hex::encode(&bytes[2..]))?;
            }
            cmap.write_all(b"endbfchar\n")?;
        }
        cmap.write_all(b"endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n")?;
        let cmap = self.pdf.add_object(Stream::new(Dictionary::new(), cmap));
        self.pdf.objects.insert(
            self.font,
            dictionary! {
                "Type"=>"Font","Subtype"=>"Type0","Encoding"=>"Identity-H","BaseFont"=>"NotoSans",
                "DescendantFonts"=>vec![Object::Reference(descendant)],"ToUnicode"=>cmap
            }
            .into(),
        );
        let parent_tree = self.pdf.add_object(dictionary! { "Nums"=>self.parents });
        self.pdf.objects.insert(
            self.tree,
            dictionary! {"Type"=>"StructTreeRoot","K"=>self.sections,"ParentTree"=>parent_tree}
                .into(),
        );
        self.pdf.objects.insert(self.page_tree, dictionary!{
            "Type"=>"Pages", "Kids"=>self.pages.iter().copied().map(Object::Reference).collect::<Vec<_>>(),"Count"=>i64::try_from(self.pages.len())?
        }.into());
        let root = self.pdf.add_object(dictionary!{
            "Type"=>"Catalog","Pages"=>self.page_tree,"StructTreeRoot"=>self.tree,"Lang"=>Object::string_literal(self.lang),
            "MarkInfo"=>dictionary!{"Marked"=>true},"ViewerPreferences"=>dictionary!{"DisplayDocTitle"=>true}
        });
        let info = self
            .pdf
            .add_object(dictionary! {"Title"=>unicode(&self.title)});
        self.pdf.trailer.set("Root", root);
        self.pdf.trailer.set("Info", info);
        self.pdf.compress();
        self.pdf.save_to(output)?;
        output.seek(SeekFrom::Start(0))?;
        Ok(())
    }
}
