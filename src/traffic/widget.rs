use super::distribution::{daily, load};
use super::documents::{EXAMPLE, Period, View, example_start};
use crate::{
    App, Web,
    public::{esc, tr},
};
use anyhow::{Context, Result};
use axum::{
    extract::Query,
    http::header,
    response::{IntoResponse, Response},
};
use chrono::{Datelike, Months, NaiveDate};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write;
use uuid::Uuid;

pub(super) fn date(day: i64) -> Result<NaiveDate> {
    NaiveDate::from_epoch_days(day.try_into()?).context("Invalid reporting date")
}

fn summary(row: &rusqlite::Row<'_>) -> Result<(NaiveDate, [u64; 3], Option<u64>)> {
    let totals = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
    let witness = row.get::<_, Option<[u8; 8]>>(2)?.map(u64::from_be_bytes);
    Ok((date(row.get(0)?)?, totals, witness))
}

pub(crate) fn rows(
    db: &Connection,
    host: super::Host,
    mut visitor: impl FnMut(Value, Option<i64>) -> Result<()>,
) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT day,t.totals,witness FROM traffic_totals t JOIN traffic_days USING(day) WHERE t.host=? ORDER BY day",
    )?;
    let mut rows = stmt.query([host.bytes()])?;
    while let Some(row) = rows.next()? {
        let (date, [pages, documents, originals], seq) = summary(row)?;
        visitor(
            json!({"date":date,"pages":pages,"documents":documents,"originals":originals,"witness":seq.map(|n|n.to_string())}),
            None,
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct Download {
    date: Option<NaiveDate>,
}

// Public exports contain completed days only. Reuse the packed hourly
// archive so maintaining the public breakdown costs no extra table.
pub(crate) async fn download(app: App, Query(query): Query<Download>) -> Web<Response> {
    let body = crate::exports::stream_bytes(move |output| {
        let mut conn = app.store.read()?;
        let tx = conn.transaction()?;
        let mut csv = csv::Writer::from_writer(output);
        csv.write_record(["date_utc", "uuid", "action", "count"])?;
        let mut resources =
            tx.prepare("SELECT id-1,uuid,action FROM traffic_resource WHERE host=? ORDER BY id")?;
        let keys = resources
            .query_map([app.traffic.host.bytes()], |r| {
                Ok((
                    r.get::<_, usize>(0)?,
                    Uuid::from_bytes(r.get(1)?),
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = tx.prepare(
            "SELECT day FROM traffic_totals WHERE host=?2 AND (?1 IS NULL OR day=?1) ORDER BY day",
        )?;
        let mut days = stmt.query(params![
            query.date.map(|d| d.to_epoch_days()),
            app.traffic.host.bytes()
        ])?;
        while let Some(row) = days.next()? {
            let day: i64 = row.get(0)?;
            let date = date(day)?;
            let counts = daily(&load(&tx, day)?.context("Missing traffic")?)?;
            for (idx, id, action) in &keys {
                let Some(&count) = counts.get(*idx) else {
                    break;
                };
                if count > 0 {
                    csv.serialize((date, id, action, count))?;
                }
            }
        }
        csv.flush()?;
        Ok(())
    })
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=traffic.csv",
            ),
        ],
        body,
    )
        .into_response())
}

pub(crate) async fn today(app: App) -> axum::Json<Value> {
    let super::Today { date, totals } = app.traffic.today();
    // Decimal strings preserve the full counter range in JavaScript.
    let [pages, documents, originals] = totals.map(|n| n.to_string());
    axum::Json(
        json!({ "date": date, "pages": pages, "documents": documents, "originals": originals }),
    )
}

pub(crate) async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../../assets/traffic.js"),
    )
}

pub(crate) fn render(
    db: &Connection,
    site: &crate::public::Site,
    lang: &str,
    id: &str,
    params: &std::collections::BTreeMap<String, String>,
    sample: bool,
) -> Result<String> {
    let t = |key| tr(lang, key);
    let counters = site.traffic.as_ref().context("Missing traffic counters")?;
    let (today, live) = counters.snapshot()?;
    let view = View {
        host: counters.host,
        lang,
        id,
        params,
        today,
        live,
        example: sample,
    };
    let mut out = String::from(
        r#"<div class="traffic-report"><script type="module" src="/assets/traffic.js"></script>"#,
    );
    write!(
        out,
        r#"<div class="traffic-live"><div class="row space"><h3>{}</h3><span><time data-counter="date">{}</time> UTC · {}</span></div>"#,
        t("Today so far"),
        today.date,
        t("Provisional")
    )?;
    let today_link = view.url(Period::day(today.date, false), None);
    cards(
        &mut out,
        lang,
        today.totals.map(u128::from),
        true,
        Some(&today_link),
    )?;
    write!(
        out,
        "</div><p>{}</p>",
        t("Includes automated traffic. Rapid PDF ranges on one connection count as one read.")
    )?;
    view.render(db, site, &mut out)?;
    history(db, &view, &mut out)?;
    if sample {
        // A fictional week from the hit-counter era. Never insert sample
        // resources, dates, checkpoints, witness events or export rows.
        let monday = example_start();
        let days = EXAMPLE
            .into_iter()
            .enumerate()
            .rev()
            .map(|(i, counts)| (monday + chrono::Days::new(i as u64), counts, None))
            .collect::<Vec<_>>();
        write!(
            out,
            r#"<details class="traffic-example" open><summary>{}</summary><p>{}</p>"#,
            t("Example week · Fictional counts"),
            t(
                "These numbers illustrate a town’s traffic and are excluded from site totals and downloads."
            )
        )?;
        table(&mut out, &view, &days, true)?;
        out.push_str("</details>");
    }
    out.push_str("</div>");
    Ok(out)
}

fn history(db: &Connection, view: &View<'_>, out: &mut String) -> Result<()> {
    let lang = view.lang;
    let selected = view.params.get("traffic");
    let t = |key| tr(lang, key);
    let latest: Option<i64> = db.query_row(
        "SELECT max(day) FROM traffic_totals WHERE host=?",
        [view.host.bytes()],
        |r| r.get(0),
    )?;
    let Some(latest) = latest else {
        write!(
            out,
            "<p class=\"muted\">{}</p>",
            t("Daily reports appear after midnight UTC.")
        )?;
        return Ok(());
    };
    let latest = date(latest)?.with_day(1).unwrap();
    let start = selected
        .and_then(|m| NaiveDate::parse_from_str(&format!("{m}-01"), "%Y-%m-%d").ok())
        .filter(|d| d.year() > 0 && *d <= latest)
        .unwrap_or(latest);
    let end = start
        .checked_add_months(Months::new(1))
        .context("Invalid traffic month")?;
    let mut stmt = db.prepare(
        "SELECT day,t.totals,witness FROM traffic_totals t JOIN traffic_days USING(day) WHERE t.host=? AND day>=? AND day<? ORDER BY day DESC",
    )?;
    let mut rows = stmt.query(params![
        view.host.bytes(),
        start.to_epoch_days(),
        end.to_epoch_days()
    ])?;
    let mut data = Vec::new();
    while let Some(row) = rows.next()? {
        data.push(summary(row)?);
    }
    write!(
        out,
        r#"<div id="archive-{}" class="row space"><h3>{}</h3>"#,
        view.id,
        t("Completed days")
    )?;
    for (sql, day, label) in [
        (
            "SELECT max(day) FROM traffic_totals WHERE host=? AND day<?",
            start,
            "Earlier month",
        ),
        (
            "SELECT min(day) FROM traffic_totals WHERE host=? AND day>=?",
            end,
            "Later month",
        ),
    ] {
        let adjacent: Option<i64> =
            db.query_row(sql, params![view.host.bytes(), day.to_epoch_days()], |r| {
                r.get(0)
            })?;
        if let Some(n) = adjacent {
            write!(
                out,
                r#"<a href="?lang={}&amp;traffic={}#archive-{}">{}</a>"#,
                esc(lang),
                date(n)?.format("%Y-%m"),
                view.id,
                t(label)
            )?;
        }
        if day == start {
            write!(out, "<strong>{} · UTC</strong>", start.format("%Y-%m"))?;
        }
    }
    out.push_str("</div>");
    table(out, view, &data, false)?;
    write!(
        out,
        r#"<p><a href="/exports/traffic.csv">{}</a></p>"#,
        t("Daily totals by resource (CSV)")
    )?;
    Ok(())
}

const LABELS: [&str; 3] = ["Page views", "Document views", "File reads"];

fn cards(
    out: &mut String,
    lang: &str,
    totals: [u128; 3],
    live: bool,
    documents: Option<&str>,
) -> Result<()> {
    out.push_str("<dl>");
    for ((label, key), n) in LABELS
        .into_iter()
        .zip(["pages", "documents", "originals"])
        .zip(totals)
    {
        let attr = if live {
            format!(r#" data-counter="{key}""#)
        } else {
            String::new()
        };
        let label = tr(lang, label);
        out.push_str("<div><dt>");
        if let Some(url) = documents.filter(|_| key != "pages") {
            write!(out, r#"<a href="{url}">{label}</a>"#)?;
        } else {
            out.push_str(label);
        }
        write!(out, "</dt><dd{attr}>{n}</dd></div>")?;
    }
    out.push_str("</dl>");
    Ok(())
}

type Day = (NaiveDate, [u64; 3], Option<u64>);

fn table(out: &mut String, view: &View<'_>, data: &[Day], sample: bool) -> Result<()> {
    let lang = view.lang;
    let mut totals = [0u128; 3];
    let mut peak = 1;
    for (_, counts, _) in data {
        for (sum, &n) in totals.iter_mut().zip(counts) {
            *sum += u128::from(n);
        }
        peak = peak.max(counts.iter().copied().map(u128::from).sum::<u128>());
    }
    let link = data.first().zip(data.last()).map(|(last, first)| {
        view.url(
            Period {
                start: first.0,
                end: last.0,
                sample,
            },
            None,
        )
    });
    cards(out, lang, totals, false, link.as_deref())?;
    out.push_str(r#"<div class="table-wrap"><table class="traffic-days"><thead><tr>"#);
    for label in ["Date"]
        .into_iter()
        .chain(LABELS)
        .chain(["Total"])
        .chain((!sample).then_some("Witness"))
    {
        write!(out, "<th scope=\"col\">{}</th>", tr(lang, label))?;
    }
    out.push_str("</tr></thead><tbody>");
    for &(day, [p, d, f], witness) in data {
        let total = [p, d, f].into_iter().map(u128::from).sum::<u128>();
        let url = view.url(Period::day(day, sample), None);
        let mut date = format!(r#"<a href="{url}">{day}</a>"#);
        if !sample {
            write!(
                date,
                r#" · <a href="/exports/traffic.csv?date={day}">CSV</a>"#
            )?;
        }
        write!(out, r#"<tr><th scope="row">{date}</th>"#)?;
        for (key, n) in LABELS.into_iter().zip([p, d, f]) {
            write!(out, r#"<td data-label="{}">"#, tr(lang, key))?;
            if key == "Page views" {
                write!(out, "{n}")?;
            } else {
                write!(out, r#"<a href="{url}">{n}</a>"#)?;
            }
            out.push_str("</td>");
        }
        write!(
            out,
            r#"<td data-label="{}"><span class="traffic-bar" style="--share:{}%"></span>{total}</td>"#,
            tr(lang, "Total"),
            100 * total / peak
        )?;
        if !sample {
            let proof = witness
                .map(|seq| format!(r#"<a href="/audit/events/{seq}">#{seq}</a>"#))
                .unwrap_or_else(|| "—".into());
            write!(
                out,
                r#"<td data-label="{}">{proof}</td>"#,
                tr(lang, "Witness")
            )?;
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    Ok(())
}
