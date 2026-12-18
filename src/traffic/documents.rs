//! Inclusive UTC document reports. Only the selected document needs a daily
//! series. Other documents accumulate two totals as each day is decoded.
use super::{Today, distribution::load, storage::HOURS};
use crate::{
    model::{Text, WidgetBody},
    public::{Site, esc, label, tr},
};
use anyhow::{Context, Result};
use chrono::{Days, NaiveDate};
use rusqlite::{Connection, params};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
};
use uuid::Uuid;

pub(super) const EXAMPLE: [[u64; 3]; 7] = [
    [985, 212, 78],
    [1240, 326, 142],
    [3721, 983, 541],
    [1560, 440, 214],
    [1328, 357, 181],
    [642, 141, 53],
    [511, 93, 41],
];
pub(super) fn example_start() -> NaiveDate {
    NaiveDate::from_ymd_opt(1997, 3, 3).unwrap()
}

// Dictionary IDs are one-based. The two columns are description and file.
pub(super) fn keys(db: &Connection, host: super::Host) -> Result<Vec<(usize, Uuid, usize)>> {
    let mut stmt = db.prepare(
        "SELECT id-1,uuid,action='original' FROM traffic_resource
         WHERE host=? AND action IN ('document','original') ORDER BY id",
    )?;
    let mut rows = stmt.query([host.bytes()])?;
    let mut keys = Vec::new();
    while let Some(row) = rows.next()? {
        keys.try_reserve(1)?;
        keys.push((row.get(0)?, Uuid::from_bytes(row.get(1)?), row.get(2)?));
    }
    Ok(keys)
}

#[derive(Clone, Copy)]
pub(super) struct Period {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub sample: bool,
}

impl Period {
    pub fn day(day: NaiveDate, sample: bool) -> Self {
        Self {
            start: day,
            end: day,
            sample,
        }
    }
    pub fn example() -> Self {
        Self {
            start: example_start(),
            end: example_start() + Days::new(EXAMPLE.len() as u64 - 1),
            sample: true,
        }
    }
    fn parse(params: &BTreeMap<String, String>, today: NaiveDate, example: bool) -> Option<Self> {
        let sample = example && params.get("sample").is_some_and(|v| v == "1");
        let date = |key: &str| match params.get(key) {
            Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d").ok(),
            None => Some(today),
        };
        let start = date("from")?;
        let end = date("to")?;
        (start <= end
            && end <= today
            && (!sample || (start >= example_start() && end <= Self::example().end)))
            .then_some(Self { start, end, sample })
    }
}

pub(super) struct View<'a> {
    pub host: super::Host,
    pub lang: &'a str,
    pub id: &'a str,
    pub params: &'a BTreeMap<String, String>,
    pub today: Today,
    pub live: HashMap<Uuid, [u64; 2]>,
    pub example: bool,
}

struct Document {
    title: String,
    links: String,
    counts: [u128; 2],
}

fn published(db: &Connection, site: &Site, lang: &str) -> Result<BTreeMap<Uuid, Document>> {
    // Select metadata only. Avoid loading transcriptions or original bytes.
    let viewers: HashSet<_> = site
        .widgets()
        .filter(|w| matches!(w.body, WidgetBody::Documents))
        .map(|w| w.id.as_str())
        .collect();
    let mut stmt = db.prepare(
        "SELECT id,json_extract(value,'$.viewers'),json_extract(value,'$.title'),
                json_extract(value,'$.language') FROM objects WHERE kind='document'",
    )?;
    let mut rows = stmt.query([])?;
    let mut docs = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let owners: Vec<String> = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        if !owners.iter().any(|id| viewers.contains(id.as_str())) {
            continue;
        }
        let id = Uuid::parse_str(row.get_ref(0)?.as_str()?)?;
        let title: Text = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
        // A language-specific document must not redirect to its translation.
        let language: Option<String> = row.get(3)?;
        let links = format!(
            r#"<a href="/documents/{id}?lang={}">{}</a> · <a href="/documents/{id}/original">{}</a>"#,
            esc(language.as_deref().unwrap_or(lang)),
            tr(lang, "Document details"),
            tr(lang, "Original file")
        );
        docs.insert(
            id,
            Document {
                title: label(site, &title, lang),
                links,
                counts: [0; 2],
            },
        );
    }
    Ok(docs)
}

impl View<'_> {
    pub fn url(&self, period: Period, doc: Option<Uuid>) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("lang", self.lang)
            .append_pair("from", &period.start.to_string())
            .append_pair("to", &period.end.to_string());
        if period.sample {
            query.append_pair("sample", "1");
        }
        if let Some(id) = doc {
            query.append_pair("doc", &id.to_string());
        }
        if let Some(month) = self.params.get("traffic") {
            query.append_pair("traffic", month);
        }
        format!("?{}#documents-{}", esc(&query.finish()), self.id)
    }

    fn controls(&self, out: &mut String, range: Period, doc: Option<Uuid>) -> Result<()> {
        let t = |s| tr(self.lang, s);
        let today = self.today.date;
        write!(
            out,
            r#"<nav class="row" aria-label="{}">"#,
            t("Document traffic")
        )?;
        for (days, name) in [(1, "Today"), (7, "Last 7 days"), (30, "Last 30 days")] {
            let period = Period {
                start: today - Days::new(days - 1),
                end: today,
                sample: false,
            };
            let selected =
                if !range.sample && period.start == range.start && period.end == range.end {
                    r#" aria-current="true""#
                } else {
                    ""
                };
            write!(
                out,
                r#"<a href="{}"{selected}>{}</a>"#,
                self.url(period, doc),
                t(name)
            )?;
        }
        if self.example {
            write!(
                out,
                r#"<a href="{}">{}</a>"#,
                self.url(Period::example(), doc),
                t("Example week · Fictional counts")
            )?;
        }
        write!(
            out,
            r##"</nav><form class="row" method="get" action="#documents-{}"><input type="hidden" name="lang" value="{}">"##,
            self.id,
            esc(self.lang)
        )?;
        if let Some(id) = doc {
            write!(out, r#"<input type="hidden" name="doc" value="{id}">"#)?;
        }
        let (min, max) = if range.sample {
            write!(out, r#"<input type="hidden" name="sample" value="1">"#)?;
            (
                format!(r#" min="{}""#, example_start()),
                Period::example().end,
            )
        } else {
            (String::new(), today)
        };
        for (name, key, value) in [("From", "from", range.start), ("Through", "to", range.end)] {
            write!(
                out,
                r#"<label>{}<input required type="date" name="{key}" value="{value}"{min} max="{max}"></label>"#,
                t(name)
            )?;
        }
        write!(
            out,
            r#"<button type="submit">{}</button></form>"#,
            t("Show counts")
        )?;
        Ok(())
    }

    pub fn render(&self, db: &Connection, site: &Site, out: &mut String) -> Result<()> {
        let t = |s| tr(self.lang, s);
        let today = self.today.date;
        let range = Period::parse(self.params, today, self.example);
        let selected = self.params.get("doc").and_then(|s| Uuid::parse_str(s).ok());
        write!(
            out,
            r#"<section class="document-traffic" id="documents-{}" tabindex="-1"><h3>{} · UTC</h3>"#,
            self.id,
            t("Document traffic")
        )?;
        self.controls(out, range.unwrap_or(Period::day(today, false)), selected)?;
        let Some(range) = range else {
            write!(
                out,
                "<p>{}</p></section>",
                t("Choose a valid UTC date range.")
            )?;
            return Ok(());
        };
        let mut docs = published(db, site, self.lang)?;
        if range.sample {
            write!(
                out,
                r#"<p class="traffic-fiction"><strong>{}</strong></p>"#,
                t("Fictional counts for published documents")
            )?;
        } else if range.end == today {
            write!(
                out,
                r#"<p>{} · <a href="{}">{}</a></p>"#,
                t("Provisional"),
                self.url(range, selected),
                t("Refresh counts")
            )?;
        }
        if self.params.contains_key("doc") {
            write!(
                out,
                r#"<p><a href="{}">← {}</a></p>"#,
                self.url(range, None),
                t("All documents")
            )?;
            if !selected.is_some_and(|id| docs.contains_key(&id)) {
                write!(out, "<p>{}</p></section>", t("Document unavailable."))?;
                return Ok(());
            }
        }
        if docs.is_empty() {
            write!(out, "<p>{}</p></section>", t("No published documents."))?;
            return Ok(());
        }
        let mut timeline = BTreeMap::<NaiveDate, [u128; 2]>::new();
        if range.sample {
            // Distribute the example's exact daily totals among the visible
            // documents. Rotate the busiest title over the example week.
            let n = docs.len();
            for (i, [_, views, reads]) in EXAMPLE.into_iter().enumerate() {
                let day = example_start() + Days::new(i as u64);
                if !(range.start..=range.end).contains(&day) {
                    continue;
                }
                for (j, (&id, doc)) in docs.iter_mut().enumerate() {
                    let counts = [views, reads].map(|total| {
                        let total = u128::from(total);
                        let each = total / 2 / n as u128;
                        if j == i % n {
                            total - each * (n - 1) as u128
                        } else {
                            each
                        }
                    });
                    for (sum, value) in doc.counts.iter_mut().zip(counts) {
                        *sum += value;
                    }
                    if selected == Some(id) {
                        timeline.insert(day, counts);
                    }
                }
            }
        } else {
            if range.start < today {
                let mut keys = keys(db, self.host)?;
                if let Some(id) = selected {
                    keys.retain(|&(_, key, _)| key == id);
                }
                let mut stmt = db.prepare(
                    "SELECT day FROM traffic_totals WHERE day BETWEEN ? AND ?
                     AND host=? ORDER BY day",
                )?;
                let mut days = stmt.query(params![
                    range.start.to_epoch_days(),
                    range.end.to_epoch_days(),
                    self.host.bytes()
                ])?;
                while let Some(row) = days.next()? {
                    let day: i64 = row.get(0)?;
                    let counts = load(db, day)?.context("Missing daily traffic")?;
                    let mut detail = [0u128; 2];
                    let (by_key, _) = counts.as_chunks::<HOURS>();
                    for &(index, id, col) in &keys {
                        let Some(hours) = by_key.get(index) else {
                            break;
                        };
                        let Some(doc) = docs.get_mut(&id) else {
                            continue;
                        };
                        let total = hours.iter().copied().map(u128::from).sum::<u128>();
                        doc.counts[col] += total;
                        if selected == Some(id) {
                            detail[col] = total;
                        }
                    }
                    if selected.is_some() {
                        timeline.insert(super::widget::date(day)?, detail);
                    }
                }
            }
            if range.end == today {
                for (&id, counts) in &self.live {
                    if let Some(doc) = docs.get_mut(&id) {
                        for (sum, n) in doc.counts.iter_mut().zip(counts) {
                            *sum += u128::from(*n);
                        }
                    }
                }
                if let Some(id) = selected {
                    timeline.insert(
                        today,
                        self.live
                            .get(&id)
                            .copied()
                            .unwrap_or_default()
                            .map(u128::from),
                    );
                }
            }
        }
        let headers = format!(
            "<th scope=\"col\">{}</th><th scope=\"col\">{}</th>",
            t("Document views"),
            t("File reads")
        );
        if let Some(id) = selected {
            let doc = &docs[&id];
            write!(
                out,
                r#"<h4>{}</h4><p>{}</p><div class="table-wrap"><table><caption>{}</caption><thead><tr><th scope="col">{}</th>{headers}</tr></thead><tbody>"#,
                doc.title,
                doc.links,
                t("Daily breakdown"),
                t("Date")
            )?;
            for (day, [v, f]) in timeline.iter().rev() {
                write!(
                    out,
                    r#"<tr><th scope="row"><a href="{}">{day}</a></th><td>{v}</td><td>{f}</td></tr>"#,
                    self.url(Period::day(*day, range.sample), None)
                )?;
            }
            write!(
                out,
                r#"</tbody><tfoot><tr><th scope="row">{}</th><td>{}</td><td>{}</td></tr></tfoot></table></div>"#,
                t("Total"),
                doc.counts[0],
                doc.counts[1]
            )?;
            if timeline.is_empty() {
                write!(out, "<p>{}</p>", t("No reported days in this period."))?;
            }
        } else {
            let mut docs = docs.into_iter().collect::<Vec<_>>();
            docs.sort_unstable_by_key(|(id, d)| {
                (std::cmp::Reverse(d.counts[0] + d.counts[1]), *id)
            });
            write!(
                out,
                r#"<p>{}</p><div class="table-wrap"><table><thead><tr><th scope="col">{}</th>{headers}</tr></thead><tbody>"#,
                t("Select a document title to see its daily counts."),
                t("Documents")
            )?;
            for (id, doc) in docs {
                write!(
                    out,
                    r#"<tr><th scope="row"><a href="{}">{}</a><small>{}</small></th><td>{}</td><td>{}</td></tr>"#,
                    self.url(range, Some(id)),
                    doc.title,
                    doc.links,
                    doc.counts[0],
                    doc.counts[1]
                )?;
            }
            out.push_str("</tbody></table></div>");
        }
        out.push_str("</section>");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        store::Store,
        traffic::{Batch, Resource, Writer, distribution, storage},
    };
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn range_combines_completed_days_resumed_counts_and_live_reads() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("traffic.sqlite3");
        crate::sovereignty::create(&path, "admin", None, None)?;
        let store = Store::open(path, "primary")?;
        let id = Uuid::parse_str(&crate::store::list(&store.read()?, "document")?[0].id)?;
        let doc = Resource {
            host: Default::default(),
            id,
            action: "document",
        };
        let file = Resource {
            host: Default::default(),
            id,
            action: "original",
        };
        let today = chrono::Utc::now().date_naive();
        let yesterday = today - Days::new(1);
        let start = i64::from(today.to_epoch_days()) * 24;
        storage::save(
            &mut *store.lock()?,
            &Batch::from([
                ((start - 25, doc), 1000),
                ((start - 24, doc), 4),
                ((start - 1, doc), 3),
                ((start - 1, file), 2),
                ((start, doc), 5),
                ((start, file), 6),
                (
                    (
                        start,
                        Resource {
                            host: super::super::Host::Primary,
                            ..file
                        },
                    ),
                    1111,
                ),
                (
                    (
                        start - 1,
                        Resource {
                            host: super::super::Host::Primary,
                            ..doc
                        },
                    ),
                    1234,
                ),
            ]),
        )?;
        distribution::rollover(&store, start, false)?;
        let app = crate::tests::app(store.clone())?;
        let writer = Writer::start(store.clone(), app.traffic.clone())?;
        let mut scoped = app.traffic.clone();
        scoped.host = super::super::Host::Primary;
        assert_eq!(scoped.snapshot()?.1[&id], [0, 1111]);
        assert_eq!(app.traffic.snapshot()?.1[&id], [5, 6]);
        let public = crate::public_router(app);
        let get = async |url: &str| -> Result<String> {
            let response = public
                .clone()
                .oneshot(Request::builder().uri(url).body(Body::empty())?)
                .await?;
            assert!(response.status().is_success(), "{url}");
            Ok(String::from_utf8(
                to_bytes(response.into_body(), usize::MAX).await?.to_vec(),
            )?)
        };
        get(&format!("/documents/{id}")).await?;
        let html = get(&format!(
            "/traffic.html?from={yesterday}&to={today}&doc={id}"
        ))
        .await?;
        assert!(html.contains(&format!(r#"href="/documents/{id}?lang=en""#)));
        assert!(html.contains(&format!(r#"href="/documents/{id}/original""#)));
        assert!(html.contains(&format!("{yesterday}</a></th><td>7</td><td>2</td>")));
        assert!(html.contains(&format!("{today}</a></th><td>6</td><td>6</td>")));
        assert!(html.contains("Total</th><td>13</td><td>8</td>"));
        let sample = get(&format!(
            "/traffic.html?from=1997-03-03&to=1997-03-09&sample=1&doc={id}"
        ))
        .await?;
        let detail = sample
            .split("class=\"document-traffic\"")
            .nth(1)
            .unwrap()
            .split("</section>")
            .next()
            .unwrap();
        assert!(detail.contains("Fictional counts"));
        assert_eq!(detail.matches(">1997-03-0").count(), 7);
        assert!(
            get(&format!("/traffic.html?from={today}&to={yesterday}"))
                .await?
                .contains("Choose a valid UTC date range.")
        );
        assert!(
            get(&format!("/traffic.html?doc={}", Uuid::new_v4()))
                .await?
                .contains("Document unavailable.")
        );
        let csv = get("/exports/traffic.csv").await?;
        assert!(!csv.contains("1997-03-") && !csv.contains(",1234"));
        use crate::workflow;
        let draft = workflow::new_draft(&store, "admin", "Add library".into())?;
        let home = workflow::settings(&store.read()?)?.home.unwrap();
        workflow::save(
            &store,
            "admin",
            &draft,
            vec![workflow::Proposed {
                kind: "virtual_host".into(),
                target: crate::model::id(),
                value: Some(serde_json::json!({"hostname":"library.test","home":home})),
                observed_revision: None,
            }],
            workflow::draft(&store.read()?, &draft)?.revision,
        )?;
        workflow::action(&store, "admin", &draft, "submit")?;
        workflow::action(&store, "admin", &draft, "approve")?;
        let hosted = async |name: &str, path: &str| -> Result<String> {
            let request = Request::get(path)
                .header("host", name)
                .body(Body::empty())?;
            let response = public.clone().oneshot(request).await?;
            assert!(response.status().is_success(), "{name} {path}");
            Ok(String::from_utf8(
                to_bytes(response.into_body(), usize::MAX).await?.to_vec(),
            )?)
        };
        let url = format!("/traffic.html?from={yesterday}&to={today}&doc={id}");
        let main = hosted("example.test", &url).await?;
        assert!(main.contains("Traffic on example.test"));
        assert!(main.contains("Total</th><td>1234</td><td>1111</td>"));
        let library = hosted("library.test", &url).await?;
        assert!(library.contains("Traffic on library.test"));
        assert!(!library.contains("<td>1111</td>") && !library.contains("<td>1234</td>"));
        assert_eq!(
            hosted("library.test", "/exports/traffic.csv").await?,
            "date_utc,uuid,action,count\n"
        );
        assert_eq!(
            hosted("example.test", "/exports/traffic.csv").await?,
            format!("date_utc,uuid,action,count\n{yesterday},{id},document,1234\n")
        );
        for name in ["example.test", "library.test"] {
            let data: serde_json::Value =
                serde_json::from_str(&hosted(name, "/exports/site.json").await?)?;
            let found = data["collections"]
                .as_object()
                .unwrap()
                .values()
                .any(|rows| rows[0]["documents"] == 1234);
            assert_eq!(found, name == "example.test");
        }
        writer.stop().await?;
        Ok(())
    }
}
